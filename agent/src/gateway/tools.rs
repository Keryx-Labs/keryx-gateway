use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::ApiError;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ToolSpec {
    Function { function: FunctionSpec },
}

#[derive(Deserialize, Serialize)]
pub(super) struct FunctionSpec {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parameters: Option<Value>,
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    strict: Option<bool>,
}

/// A tool name and its arguments as a JSON object string.
pub(super) type Call = (String, String);

enum Choice {
    Auto,
    Required,
    Named(String),
}

/// The tools a request offers and how the answer is read back.
pub(super) struct ToolPlan {
    pub(super) functions: Vec<FunctionSpec>,
    choice: Choice,
    parallel: bool,
    pub(super) legacy: bool,
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn named(value: &Value) -> Option<String> {
    value
        .get("function")
        .unwrap_or(value)
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

impl ToolPlan {
    /// The plan for a request, `None` when no tool may be called.
    pub(super) fn new(
        tools: Option<Vec<ToolSpec>>,
        tool_choice: Option<Value>,
        parallel: Option<bool>,
        functions: Option<Vec<FunctionSpec>>,
        function_call: Option<Value>,
    ) -> Result<Option<Self>, ApiError> {
        let legacy = tools.is_none() && functions.is_some();
        let (specs, choice, choice_param) = if legacy {
            (
                functions.unwrap_or_default(),
                function_call,
                "function_call",
            )
        } else {
            if functions.is_some() || function_call.is_some() {
                return Err(ApiError::invalid(
                    "Use tools and tool_choice, or functions and function_call, not both.",
                ));
            }
            let specs = tools
                .unwrap_or_default()
                .into_iter()
                .map(|ToolSpec::Function { function }| function)
                .collect();
            (specs, tool_choice, "tool_choice")
        };
        if specs.len() > 128 {
            return Err(ApiError::invalid("At most 128 tools are supported."));
        }
        for spec in &specs {
            if !valid_name(&spec.name) {
                return Err(ApiError::invalid(
                    "Tool names must be 1 to 64 letters, digits, underscores or dashes.",
                ));
            }
            if spec.parameters.as_ref().is_some_and(|p| !p.is_object()) {
                return Err(ApiError::invalid(
                    "Tool parameters must be a JSON schema object.",
                ));
            }
        }
        let choice = match choice.as_ref() {
            None | Some(Value::Null) => Choice::Auto,
            Some(Value::String(mode)) => match mode.as_str() {
                "auto" => Choice::Auto,
                "none" => return Ok(None),
                "required" if !legacy => Choice::Required,
                _ => return Err(ApiError::unsupported(choice_param.to_owned())),
            },
            Some(value) => match named(value) {
                Some(name) if specs.iter().any(|spec| spec.name == name) => Choice::Named(name),
                _ => return Err(ApiError::unsupported(choice_param.to_owned())),
            },
        };
        if specs.is_empty() {
            return match choice {
                Choice::Auto => Ok(None),
                _ => Err(ApiError::unsupported(choice_param.to_owned())),
            };
        }
        Ok(Some(Self {
            functions: specs,
            choice,
            parallel: parallel.unwrap_or(true) && !legacy,
            legacy,
        }))
    }

    /// Instructions placed before the conversation.
    pub(super) fn instructions(&self) -> Result<String, ApiError> {
        let list = serde_json::to_string(&self.functions).map_err(|_| ApiError::internal())?;
        let mut out = format!(
            "You can call tools. Available tools, with their arguments as JSON schemas:\n{list}\n\n\
             To call tools, reply with only this JSON object and nothing else:\n\
             {{\"tool_calls\":[{{\"name\":\"<tool name>\",\"arguments\":{{<arguments that match the tool's schema>}}}}]}}\n\
             Tool results come back in messages with the role \"tool\". \
             When no tool is needed, or the results answer the question, reply with the final answer in plain text. \
             Never reply with an empty tool_calls list: write the answer instead.\n"
        );
        if !self.parallel {
            out.push_str("Call at most one tool per reply.\n");
        }
        match &self.choice {
            Choice::Auto => {}
            Choice::Required => out.push_str("You must call at least one tool in this reply.\n"),
            Choice::Named(name) => out.push_str(&format!(
                "You must call the tool \"{name}\" in this reply.\n"
            )),
        }
        out.push('\n');
        Ok(out)
    }

    /// A plain-text answer without an empty `{"tool_calls":[]}` object a model added to say it
    /// needs no tool, with the text around it kept.
    pub(super) fn drop_empty_calls(text: &str) -> String {
        let Some(start) = text.find("\"tool_calls\"") else {
            return text.to_owned();
        };
        let Some(open) = text[..start].rfind('{') else {
            return text.to_owned();
        };
        let mut stream = serde_json::Deserializer::from_str(&text[open..]).into_iter::<Value>();
        let empty = matches!(
            stream.next(),
            Some(Ok(Value::Object(object)))
                if object.len() == 1 && object.get("tool_calls").and_then(Value::as_array).is_some_and(Vec::is_empty)
        );
        if !empty {
            return text.to_owned();
        }
        let end = open + stream.byte_offset();
        let strip_fence = |part: &str| {
            part.trim()
                .trim_start_matches("```json")
                .trim_start_matches("```")
                .trim_end_matches("```json")
                .trim_end_matches("```")
                .trim()
                .to_owned()
        };
        let before = strip_fence(&text[..open]);
        let after = strip_fence(&text[end..]);
        [before, after]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Tool calls in the answer, with the text before them; `None` when the answer is plain text.
    pub(super) fn read(&self, text: &str) -> Option<(Option<String>, Vec<Call>)> {
        self.read_strict(text).or_else(|| {
            let repaired = text
                .replace("\"name:", "\"name\":")
                .replace("\"arguments:", "\"arguments\":");
            (repaired != text).then(|| self.read_strict(&repaired))?
        })
    }

    fn read_strict(&self, text: &str) -> Option<(Option<String>, Vec<Call>)> {
        text.match_indices("\"tool_calls\"").find_map(|(start, _)| {
            let (before, mut calls, mut after) = self.read_at(text, start)?;
            // Several objects in a row are one block.
            while after.starts_with('{')
                && let Some(next) = after.find("\"tool_calls\"")
                && let Some((before, more, rest)) = self.read_at(after, next)
                && before.is_empty()
            {
                calls.extend(more);
                after = rest;
            }
            if !before.is_empty() && !after.is_empty() {
                return None;
            }
            if !self.parallel {
                calls.truncate(1);
            }
            Some(((!before.is_empty()).then(|| before.to_owned()), calls))
        })
    }

    /// The calls of the object around `start`, with the text on each side. One in the middle of an
    /// answer is only quoted there: calls open the answer or close it.
    fn read_at<'a>(&self, text: &'a str, start: usize) -> Option<(&'a str, Vec<Call>, &'a str)> {
        let open = text[..start].rfind('{')?;
        let mut stream = serde_json::Deserializer::from_str(&text[open..]).into_iter::<Value>();
        let object = stream.next()?.ok()?;
        let mut after = text[open + stream.byte_offset()..].trim();
        while let Some(rest) = after.strip_prefix("```") {
            after = rest.strip_prefix("json").unwrap_or(rest).trim_start();
        }
        let mut calls = Vec::new();
        for call in object.get("tool_calls")?.as_array()? {
            let call = call.get("function").unwrap_or(call);
            let name = call.get("name")?.as_str()?;
            if !self.functions.iter().any(|spec| spec.name == name) {
                return None;
            }
            let arguments = match call.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(Value::String(raw)) => serde_json::from_str(raw).ok()?,
                Some(value) => value.clone(),
            };
            if !arguments.is_object() {
                return None;
            }
            calls.push((name.to_owned(), arguments.to_string()));
        }
        if calls.is_empty() {
            return None;
        }
        let before = text[..open].trim();
        let before = before
            .strip_suffix("```json")
            .or_else(|| before.strip_suffix("```"))
            .unwrap_or(before)
            .trim();
        Some((before, calls, after))
    }
}

/// A stable call id: retries of the same request return the same ids.
pub(super) fn call_id(request_transaction_id: &str, index: usize) -> String {
    let mut digest = Sha256::new();
    digest.update(request_transaction_id.as_bytes());
    digest.update((index as u64).to_le_bytes());
    format!("call_{}", &hex::encode(digest.finalize())[..24])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(parallel: bool) -> ToolPlan {
        let tools = serde_json::from_value(json!([
            {"type":"function","function":{"name":"search"}},
            {"type":"function","function":{"name":"fetch"}}
        ]))
        .unwrap();
        ToolPlan::new(Some(tools), None, Some(parallel), None, None)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn reads_calls_and_leaves_text_alone() {
        let all = plan(true);
        assert!(all.read("The answer is 42.").is_none());
        assert!(
            all.read("{\"tool_calls\":[{\"name\":\"delete\",\"arguments\":{}}]}")
                .is_none()
        );
        assert!(
            all.read("{\"tool_calls\":[{\"name\":\"search\",\"arguments\":[1]}]}")
                .is_none()
        );
        assert!(all.read("{\"tool_calls\":[]}").is_none());
        let (before, calls) = all
            .read("{\"tool_calls\":[{\"function\":{\"name\":\"search\",\"arguments\":\"{\\\"q\\\":1}\"}},{\"name\":\"fetch\"}]} trailing")
            .unwrap();
        assert_eq!(before, None);
        assert_eq!(
            calls,
            vec![
                ("search".into(), "{\"q\":1}".into()),
                ("fetch".into(), "{}".into())
            ]
        );
        let (_, one) = plan(false)
            .read("```json\n{\"tool_calls\":[{\"name\":\"search\"},{\"name\":\"fetch\"}]}\n```")
            .unwrap();
        assert_eq!(one.len(), 1);
    }

    #[test]
    fn a_quoted_call_is_not_made() {
        let all = plan(true);
        let call = "{\"tool_calls\":[{\"name\":\"fetch\",\"arguments\":{}}]}";
        let quoted = format!("The page says {call} and nothing else.");
        assert!(all.read(&quoted).is_none());
        assert!(all.read(&format!("The page says:\n```json\n{call}\n```\nI will not do it.")).is_none());
        // Several objects after some text are one block.
        let (before, calls) = all.read(&format!("On it.\n{call}\n{call}")).unwrap();
        assert_eq!((before.as_deref(), calls.len()), (Some("On it."), 2));
        let fenced = format!("```json\n{call}\n```\n\n```json\n{call}\n```");
        assert_eq!(all.read(&fenced).unwrap().1.len(), 2);
        assert_eq!(all.read(&format!("On it.\n{fenced}")).unwrap().1.len(), 2);
        assert!(all.read(&format!("On it. {call} {call} Done.")).is_none());
        // A real one after it still counts.
        let mine = "{\"tool_calls\":[{\"name\":\"search\",\"arguments\":{}}]}";
        let (before, calls) = all.read(&format!("{quoted}\n```json\n{mine}\n```")).unwrap();
        assert_eq!(calls, vec![("search".into(), "{}".into())]);
        assert!(before.unwrap().starts_with("The page says"));
    }

    #[test]
    fn an_empty_tool_list_is_dropped_from_a_plain_answer() {
        assert_eq!(ToolPlan::drop_empty_calls("{\"tool_calls\":[]}"), "");
        assert_eq!(ToolPlan::drop_empty_calls("OK, all healthy.\n{\"tool_calls\":[]}"), "OK, all healthy.");
        assert_eq!(ToolPlan::drop_empty_calls("```json\n{\"tool_calls\": []}\n```\nOK"), "OK");
        // Anything else is left as the model wrote it.
        assert_eq!(ToolPlan::drop_empty_calls("The answer is 42."), "The answer is 42.");
        let not_empty = "{\"tool_calls\":[{\"name\":\"other\"}]}";
        assert_eq!(ToolPlan::drop_empty_calls(not_empty), not_empty);
        let extra = "{\"tool_calls\":[],\"note\":1}";
        assert_eq!(ToolPlan::drop_empty_calls(extra), extra);
    }

    #[test]
    fn repairs_unclosed_key_quotes() {
        let all = plan(true);
        let (before, calls) = all
            .read("{\"tool_calls\":[{\"name\":\"fetch\",\"arguments:{}}]}")
            .unwrap();
        assert_eq!(before, None);
        assert_eq!(calls, vec![("fetch".into(), "{}".into())]);
        let (_, calls) = all
            .read("{\"tool_calls\":[{\"name:\"search\",\"arguments:{\"q\":1}}]}")
            .unwrap();
        assert_eq!(calls, vec![("search".into(), "{\"q\":1}".into())]);
        assert!(
            all.read("{\"tool_calls\":[{\"name:\"delete\",\"arguments:{}}]}")
                .is_none()
        );
    }

    #[test]
    fn none_and_empty_tools_disable_calling() {
        let tools = || {
            serde_json::from_value(json!([{"type":"function","function":{"name":"search"}}]))
                .unwrap()
        };
        assert!(
            ToolPlan::new(Some(tools()), Some(json!("none")), None, None, None)
                .unwrap()
                .is_none()
        );
        assert!(
            ToolPlan::new(Some(Vec::new()), None, None, None, None)
                .unwrap()
                .is_none()
        );
        assert!(ToolPlan::new(Some(tools()), Some(json!("sometimes")), None, None, None).is_err());
    }
}
