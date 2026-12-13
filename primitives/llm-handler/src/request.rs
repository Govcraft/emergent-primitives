//! Validate the inbound envelope before spending a model request.
use crate::Failure;
use acton_llm::{Message, MessageRole, SamplingParams, ToolChoice, ToolDefinition};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    prompt: Option<String>,
    messages: Option<Vec<Message>>,
    tools: Option<Vec<ToolDefinition>>,
    tool_choice: Option<ToolChoice>,
    sampling: Option<SamplingParams>,
    // A budget-handler can admit requests directly. Keep its local accounting
    // details out of the model request, just like caller context.
    #[serde(rename = "budget")]
    _budget: Option<serde::de::IgnoredAny>,
    #[serde(rename = "context")]
    _context: Option<serde::de::IgnoredAny>,
}

/// Normalized input for exactly one model round.
#[derive(Debug)]
pub struct Request {
    pub(crate) messages: Vec<Message>,
    pub(crate) tools: Option<Vec<ToolDefinition>>,
    pub(crate) tool_choice: Option<ToolChoice>,
    pub(crate) sampling: Option<SamplingParams>,
}

impl Request {
    /// Accept one prompt or a nonempty history and reject ambiguous requests.
    pub fn parse(value: &Value) -> Result<Self, Failure> {
        if !value.is_object() {
            return Err(Failure::invalid("Expected an inference request object"));
        }
        let input = Input::deserialize(value)
            .map_err(|_| Failure::invalid("Invalid inference payload or unknown field"))?;
        let messages = match (input.prompt, input.messages) {
            (Some(prompt), None) if !prompt.trim().is_empty() => vec![Message::user(prompt)],
            (None, Some(messages)) if !messages.is_empty() => messages,
            _ => {
                return Err(Failure::invalid(
                    "Provide one nonblank prompt or a nonempty messages array",
                ));
            }
        };
        for msg in &messages {
            if msg.role == MessageRole::Tool
                && msg
                    .tool_call_id
                    .as_ref()
                    .is_none_or(|id| id.trim().is_empty())
            {
                return Err(Failure::invalid("Tool results require tool_call_id"));
            }
        }
        let tools = input.tools.filter(|items| !items.is_empty());
        let mut names = std::collections::HashSet::new();
        for tool in tools.iter().flatten() {
            if tool.name.trim().is_empty()
                || !names.insert(&tool.name)
                || !tool.input_schema.is_object()
            {
                return Err(Failure::invalid(
                    "Tools require unique nonblank names and object schemas",
                ));
            }
        }
        match &input.tool_choice {
            Some(ToolChoice::Tool(name)) if !names.contains(name) => {
                return Err(Failure::invalid("Named tool is absent from tools"));
            }
            Some(ToolChoice::Any) if tools.is_none() => {
                return Err(Failure::invalid(
                    "Required tool choice needs at least one tool",
                ));
            }
            _ => {}
        }
        Ok(Self {
            messages,
            tools,
            tool_choice: input.tool_choice,
            sampling: input.sampling,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_ambiguous_or_invalid_input_before_dispatch() {
        for payload in [
            json!(["hello"]),
            json!({"prompt":"  "}),
            json!({"prompt":"hello","messages":[]}),
            json!({"prompt":"hello","base_url":"http://localhost"}),
            json!({"messages":[{"role":"tool","content":"result"}]}),
            json!({"prompt":"hello","tool_choice":{"tool":"missing"}}),
            json!({"prompt":"hello","tool_choice":"any"}),
            json!({"prompt":"hello","tools":[{"name":"foo","description":"Foo","input_schema":[] }]}),
            json!({"prompt":"hello","tools":[{"name":"a","description":"Foo","input_schema":{}},{"name":"a","description":"Bar","input_schema":{}}]}),
        ] {
            assert!(matches!(
                Request::parse(&payload),
                Err(Failure {
                    kind: "invalid_request",
                    ..
                })
            ));
        }
    }
}
