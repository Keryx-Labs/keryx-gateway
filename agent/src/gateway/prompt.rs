use axum::http::StatusCode;
use reqwest::Client;
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

use super::{ApiError, language, web};
use crate::{RequestInput, budget};
use keryx_consensus_core::config::params::Lineup;

/// Room kept in the prompt budget for the date line.
pub(super) const DATE_RESERVE: usize = 256;
const GUIDANCE: &str = "Reply in the language of the user's message below, whatever the language of the material above. \n\n";

/// What the gateway adds to a chat prompt before sealing it.
pub(crate) struct Augment {
    pub(super) web_query: Option<String>,
    /// The client asked for the web: no results means no request.
    pub(super) web_required: bool,
    pub(super) question: Zeroizing<String>,
}

/// Most tokens the date line and the web results add to a chat prompt.
pub(super) fn added_tokens(input: &RequestInput) -> usize {
    let web = input.augment.as_ref().is_some_and(|augment| augment.web_query.is_some());
    DATE_RESERVE + if web { web::BUDGET_BYTES + DATE_RESERVE } else { 0 }
}

/// Whether a chat prompt is sure to fit its model with all that is added to it, since a token is at
/// least one byte. Asked of clients who pay per request: a prompt made to be dropped by the miners
/// would cost the operator its price.
pub(super) fn surely_fits(input: &RequestInput, lineup: Lineup) -> bool {
    input.decision.is_some() || input.prompt.len() + added_tokens(input) <= budget::prompt_tokens(input.tier, input.max_tokens, lineup)
}

const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = i64::from((month + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn label(days: i64) -> String {
    let (year, month, day) = civil(days);
    format!(
        "{}, {day:02} {} {year}",
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[month as usize - 1]
    )
}

/// "Fri, 04 Dec 2026" for "2026-12-04".
pub(super) fn utc_day_label(iso_day: &str) -> Option<String> {
    let mut parts = iso_day.splitn(3, '-');
    let year = parts.next()?.parse().ok()?;
    let month = parts
        .next()?
        .parse()
        .ok()
        .filter(|m| (1..=12).contains(m))?;
    let day = parts
        .next()?
        .parse()
        .ok()
        .filter(|d| (1..=31).contains(d))?;
    Some(label(days_from_civil(year, month, day)))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

pub(super) fn iso_now() -> String {
    let secs = now_secs();
    let (year, month, day) = civil(secs.div_euclid(86_400));
    let time = secs.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3_600,
        time / 60 % 60,
        time % 60
    )
}

fn date_line(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let (year, month, day) = civil(days);
    let time = secs.rem_euclid(86_400);
    format!(
        "Current date and time: {} {:02}:{:02} UTC ({year:04}-{month:02}-{day:02}). Mention it only when the question is about the date, the day or the time.\n\n",
        label(days),
        time / 3_600,
        time / 60 % 60
    )
}

/// Adds the date line and, when asked, web results to a chat prompt. Returns the attached
/// sources, or `None` when no search was made.
pub(super) async fn finish(
    input: &mut RequestInput,
    client: &Client,
    endpoint: &str,
    lineup: Lineup,
) -> Result<Option<Vec<web::Source>>, ApiError> {
    let Some(augment) = input.augment.take() else {
        return Ok(None);
    };
    let limit = budget::chat_prompt_limit(input.tier, input.max_tokens, lineup);
    let tokens = budget::prompt_tokens(input.tier, input.max_tokens, lineup);
    let date = date_line(now_secs());
    let mut head = date.clone();
    let mut tail = String::new();
    let mut sources = None;
    if let Some(query) = &augment.web_query {
        let reply = language::reply_line(&augment.question);
        let fixed = input.prompt.len() + date.len() + GUIDANCE.len() + reply.len() + 2;
        // Web text is counted as if each byte were a token.
        let left = tokens.saturating_sub(budget::token_estimate(&input.prompt, lineup) + fixed - input.prompt.len() + DATE_RESERVE);
        let cap = web::BUDGET_BYTES.min(limit.saturating_sub(fixed + DATE_RESERVE)).min(left);
        if cap < web::MIN_BYTES && augment.web_required {
            return Err(ApiError::invalid("The conversation leaves no room for web results."));
        }
        let found = if cap >= web::MIN_BYTES {
            web::search(client, endpoint, query, cap).await
        } else {
            None
        };
        if found.is_none() && augment.web_required {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "web_search_unavailable",
                "Web search returned no results, so nothing was sent or charged. Retry later, or without web_search_options.",
            ));
        }
        sources = Some(Vec::new());
        if let Some((block, found)) = found {
            head.push_str(&block);
            head.push_str(GUIDANCE);
            if !reply.is_empty() {
                tail = format!("\n\n{reply}");
            }
            sources = Some(found);
        }
    }
    input.prompt = Zeroizing::new(format!("{head}{}{tail}", input.prompt.as_str()));
    Ok(sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_dates_like_the_site() {
        assert_eq!(
            date_line(1_796_381_250),
            "Current date and time: Fri, 04 Dec 2026 10:47 UTC (2026-12-04). Mention it only when the question is about the date, the day or the time.\n\n"
        );
        assert_eq!(
            utc_day_label("2024-02-29").as_deref(),
            Some("Thu, 29 Feb 2024")
        );
        assert_eq!(
            utc_day_label("1970-01-01").as_deref(),
            Some("Thu, 01 Jan 1970")
        );
    }

    fn chat(text: &str, web_query: Option<&str>, web_required: bool) -> RequestInput {
        RequestInput {
            tier: 2,
            prompt: Zeroizing::new(text.to_owned()),
            max_tokens: 256,
            max_cost: 1,
            decision: None,
            augment: Some(Augment {
                web_query: web_query.map(str::to_owned),
                web_required,
                question: Zeroizing::new(text.to_owned()),
            }),
        }
    }

    async fn fake_relay(body: serde_json::Value) -> String {
        let app = axum::Router::new().route(
            "/web/search",
            axum::routing::get(move || async move { axum::Json(body) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/web/search", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn adds_the_date_and_web_results() {
        let client = crate::relay_client().unwrap();
        let mut plain = chat("Bonjour, quelle heure est-il ?", None, false);
        assert_eq!(
            finish(&mut plain, &client, "http://127.0.0.1:1", Lineup::H18)
                .await
                .unwrap(),
            None
        );
        assert!(plain.prompt.starts_with("Current date and time: "));
        assert!(plain.prompt.ends_with("\n\nBonjour, quelle heure est-il ?"));

        let mut failed = chat(
            "Quel est le cours de l'or aujourd'hui ?",
            Some("cours de l'or"),
            false,
        );
        assert_eq!(
            finish(&mut failed, &client, "http://127.0.0.1:1", Lineup::H18)
                .await
                .unwrap(),
            Some(Vec::new())
        );
        assert!(!failed.prompt.contains("WEB SEARCH RESULTS"));

        let mut required = chat(
            "Quel est le cours de l'or aujourd'hui ?",
            Some("cours de l'or"),
            true,
        );
        let refused = finish(&mut required, &client, "http://127.0.0.1:1", Lineup::H18)
            .await
            .err()
            .unwrap();
        assert_eq!(refused.code, "web_search_unavailable");
        let empty = fake_relay(serde_json::json!({"engine": "test", "results": []})).await;
        let mut required = chat(
            "Quel est le cours de l'or aujourd'hui ?",
            Some("cours de l'or"),
            true,
        );
        assert!(finish(&mut required, &client, &empty, Lineup::H18).await.is_err());

        let url = fake_relay(serde_json::json!({
            "engine": "test", "fetchedAt": "2026-12-04T10:47:30.218Z", "query": "cours de l'or",
            "results": [{ "title": "Or", "url": "https://example.com/or", "snippet": "L'once vaut 1 USD." }],
        }))
        .await;
        let mut found = chat(
            "Quel est le cours de l'or aujourd'hui ?",
            Some("cours de l'or"),
            true,
        );
        let sources = finish(&mut found, &client, &url, Lineup::H19).await.unwrap().unwrap();
        assert_eq!(sources[0].url, "https://example.com/or");
        assert!(found.prompt.contains(
            "WEB SEARCH RESULTS — today is Fri, 04 Dec 2026 (2026-12-04). Fetched at 2026-12-04T10:47:30Z for the query \"cours de l'or\"."
        ));
        assert!(
            found
                .prompt
                .contains("[1] Or\nhttps://example.com/or\nL'once vaut 1 USD.\n\n\n")
        );
        assert!(
            found
                .prompt
                .ends_with("aujourd'hui ?\n\nRéponds en français.")
        );
        assert!(found.augment.is_none());
    }
}
