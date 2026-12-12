use crate::{RequestInput, content_guard};
use keryx_consensus_core::collateral::AI_REQUEST_MAX_TOKENS_CAP;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use zeroize::Zeroizing;

use super::{
    ApiError, prompt,
    tools::{FunctionSpec, ToolPlan, ToolSpec},
    web,
};

#[derive(Deserialize)]
pub(super) struct ChatRequest {
    model: String,
    messages: Vec<Message>,
    max_tokens: Option<u32>,
    max_completion_tokens: Option<u32>,
    stream: Option<bool>,
    n: Option<u32>,
    web_search_options: Option<Value>,
    tools: Option<Vec<ToolSpec>>,
    tool_choice: Option<Value>,
    parallel_tool_calls: Option<bool>,
    functions: Option<Vec<FunctionSpec>>,
    function_call: Option<Value>,
    #[serde(flatten)]
    options: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
    Function,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    role: Role,
    #[serde(default)]
    content: Option<Content>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCallIn>>,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    function_call: Option<FunctionCallIn>,
    // Echoed back by OpenAI clients with earlier assistant messages.
    #[serde(default, rename = "refusal")]
    _refusal: Option<Value>,
    #[serde(default, rename = "annotations")]
    _annotations: Option<Value>,
    #[serde(default, rename = "audio")]
    _audio: Option<Value>,
}

#[derive(Deserialize)]
struct ToolCallIn {
    #[serde(default)]
    id: Option<String>,
    function: FunctionCallIn,
}

#[derive(Deserialize)]
struct FunctionCallIn {
    name: String,
    #[serde(default)]
    arguments: String,
}

#[derive(Serialize)]
struct TranscriptCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    arguments: Value,
}

impl From<FunctionCallIn> for TranscriptCall {
    fn from(call: FunctionCallIn) -> Self {
        let arguments =
            serde_json::from_str(&call.arguments).unwrap_or(Value::String(call.arguments));
        Self {
            id: None,
            name: call.name,
            arguments,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Parts(Vec<TextPart>),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum TextPart {
    Text { text: String },
}

#[derive(Serialize)]
struct TranscriptMessage {
    role: Role,
    content: Zeroizing<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<TranscriptCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

/// What `into_input` hands to the gateway.
pub(super) struct ChatInput {
    pub(super) model: String,
    pub(super) input: RequestInput,
    pub(super) stream: bool,
    pub(super) tools: Option<ToolPlan>,
}

impl TranscriptMessage {
    /// What the message says, for the content guard: the values of a tool result in JSON.
    fn said(&self) -> Zeroizing<String> {
        if matches!(self.role, Role::Tool | Role::Function)
            && let Ok(result) = serde_json::from_str::<Value>(&self.content)
            && !result.is_string()
        {
            let mut out = Zeroizing::new(String::new());
            collect_text(&result, &mut out);
            return out;
        }
        self.content.clone()
    }
}

fn push_line(out: &mut String, text: &str) {
    out.push_str(text);
    out.push('\n');
}

/// Every value of `value`, one per line. The name of a field is left out when it is only a name:
/// `sex` and `children` side by side are the fields of a booking.
fn collect_text(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => push_line(out, text),
        Value::Number(number) => push_line(out, &number.to_string()),
        Value::Array(items) => items.iter().for_each(|item| collect_text(item, out)),
        Value::Object(map) => {
            for (key, value) in map {
                let name = key.len() <= 40 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.$".contains(&b));
                let number = value.is_number() || value.as_str().is_some_and(|text| text.trim().parse::<f64>().is_ok());
                if !name || number {
                    push_line(out, key);
                }
                collect_text(value, out);
            }
        }
        Value::Null | Value::Bool(_) => {}
    }
}

/// Every string and object key of `value`.
fn collect_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, out)),
        Value::Object(map) => {
            for (key, value) in map {
                out.push(key.clone());
                collect_strings(value, out);
            }
        }
        _ => {}
    }
}

impl ChatRequest {
    pub(super) fn into_input(
        self,
        max_cost: u64,
        web_mode: web::Mode,
    ) -> Result<ChatInput, ApiError> {
        if self.n.is_some_and(|count| count != 1) {
            return Err(ApiError::invalid("Only one response is supported."));
        }
        for (name, value) in self.options {
            if !compatible_option(&name, &value) {
                return Err(ApiError::unsupported(name));
            }
        }
        let tier = self
            .model
            .strip_prefix("keryx-t")
            .and_then(|suffix| match suffix.as_bytes() {
                [byte @ b'2'..=b'7'] => Some(byte - b'0'),
                _ => None,
            })
            .ok_or_else(ApiError::model_not_found)?;
        let tokens = match (self.max_tokens, self.max_completion_tokens) {
            (Some(old), Some(new)) if old != new => {
                return Err(ApiError::invalid(
                    "Use one value for the completion token limit.",
                ));
            }
            (old, new) => new.or(old).unwrap_or(256),
        };
        if !(1..=AI_REQUEST_MAX_TOKENS_CAP).contains(&tokens) {
            return Err(ApiError::invalid(
                "The completion token limit must be between 1 and 4096.",
            ));
        }
        let tools = ToolPlan::new(
            self.tools,
            self.tool_choice,
            self.parallel_tool_calls,
            self.functions,
            self.function_call,
        )?;
        let mut messages = Vec::with_capacity(self.messages.len());
        for message in self.messages {
            let content = match message.content {
                Some(Content::Text(text)) => text,
                Some(Content::Parts(parts)) => {
                    let mut joined = String::new();
                    for TextPart::Text { text } in parts {
                        joined.push_str(&text);
                    }
                    joined
                }
                None if matches!(message.role, Role::Assistant) => String::new(),
                None => {
                    return Err(ApiError::invalid(
                        "Only assistant messages may omit content.",
                    ));
                }
            };
            let mut tool_calls: Vec<TranscriptCall> = message
                .tool_calls
                .unwrap_or_default()
                .into_iter()
                .map(|call| TranscriptCall {
                    id: call.id.clone(),
                    ..call.function.into()
                })
                .collect();
            tool_calls.extend(message.function_call.map(TranscriptCall::from));
            if !tool_calls.is_empty() && !matches!(message.role, Role::Assistant) {
                return Err(ApiError::invalid(
                    "Only assistant messages carry tool calls.",
                ));
            }
            messages.push(TranscriptMessage {
                role: message.role,
                content: Zeroizing::new(content),
                name: message.name,
                tool_calls,
                tool_call_id: message.tool_call_id,
            });
        }
        if !messages
            .iter()
            .any(|message| matches!(message.role, Role::User) && !message.content.trim().is_empty())
        {
            return Err(ApiError::invalid(
                "Provide at least one non-empty user message.",
            ));
        }
        let (turns, setup): (Vec<_>, Vec<_>) = messages
            .iter()
            .partition(|message| !matches!(message.role, Role::System | Role::Developer));
        let last_user = turns
            .iter()
            .rposition(|message| matches!(message.role, Role::User))
            .unwrap_or_default();
        let context: Vec<Zeroizing<String>> = setup
            .iter()
            .chain(&turns[last_user.saturating_sub(6)..last_user])
            .map(|message| message.said())
            .collect();
        let context: Vec<&str> = context.iter().map(|text| text.as_str()).collect();
        let question = &turns[last_user].content;
        let previous = turns[..last_user]
            .iter()
            .rfind(|message| matches!(message.role, Role::User))
            .map(|message| message.content.as_str());
        let asked_now = messages
            .last()
            .is_some_and(|message| matches!(message.role, Role::User));
        let web_required = asked_now
            && self
                .web_search_options
                .as_ref()
                .is_some_and(|v| !v.is_null());
        let searched = asked_now
            && (web_required
                || match web_mode {
                    web::Mode::Off => false,
                    web::Mode::On => true,
                    web::Mode::Auto => web::wants_web(question),
                });
        let augment = prompt::Augment {
            web_query: searched.then(|| web::search_query(question, previous)),
            web_required,
            question: question.clone(),
        };
        let prompt = if let [message] = messages.as_slice()
            && matches!(message.role, Role::User)
            && message.name.is_none()
            && tools.is_none()
        {
            message.content.clone()
        } else {
            let transcript =
                Zeroizing::new(serde_json::to_string(&messages).map_err(|_| ApiError::internal())?);
            let instructions = match &tools {
                Some(plan) => plan.instructions()?,
                None => String::new(),
            };
            Zeroizing::new(format!(
                "{instructions}Continue this conversation as the assistant. Return only the next assistant message.\n{}",
                transcript.as_str()
            ))
        };
        if !crate::chat_prompt_fits(&prompt, tier, tokens, prompt::DATE_RESERVE) {
            return Err(ApiError::invalid(
                "The formatted conversation exceeds the model context.",
            ));
        }
        // Read once the size is known to be bounded: the question with its context, then all that
        // is sent.
        let mut all = Zeroizing::new(String::new());
        for message in &messages {
            push_line(&mut all, &message.said());
            for text in [&message.name, &message.tool_call_id].into_iter().flatten() {
                push_line(&mut all, text);
            }
            for call in &message.tool_calls {
                push_line(&mut all, &call.name);
                collect_text(&call.arguments, &mut all);
            }
        }
        // A schema lists unrelated fields: each text in it is read alone.
        let mut described = Vec::new();
        if let Some(plan) = &tools {
            let functions = serde_json::to_value(&plan.functions).map_err(|_| ApiError::internal())?;
            collect_strings(&functions, &mut described);
        }
        if content_guard::is_blocked(question, &context)
            || content_guard::is_blocked_within(&all)
            || described.iter().any(|text| content_guard::is_blocked_within(text))
        {
            return Err(ApiError::content_policy());
        }
        Ok(ChatInput {
            model: self.model,
            input: RequestInput {
                tier,
                prompt,
                max_tokens: tokens,
                max_cost,
                decision: None,
                augment: Some(augment),
            },
            stream: self.stream == Some(true),
            tools,
        })
    }
}

fn compatible_option(name: &str, value: &Value) -> bool {
    if value.is_null() {
        return true;
    }
    match name {
        // The miner selects the sampling settings. Accept the hints sent by OpenAI clients.
        "temperature" | "top_p" | "frequency_penalty" | "presence_penalty" | "seed" => {
            value.is_number()
        }
        "user" | "safety_identifier" => value.is_string(),
        "store" | "logprobs" => value.as_bool() == Some(false),
        "response_format" => value.get("type").and_then(Value::as_str) == Some("text"),
        // Other options (stop, stream_options, metadata…) are hints the miner
        // does not take; they are ignored so standard clients keep working.
        _ => true,
    }
}
