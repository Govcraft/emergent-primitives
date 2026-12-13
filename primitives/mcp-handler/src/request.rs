//! Accept only explicit discovery or one tool call. Keep routing data local.
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{collections::HashSet, fmt};

#[derive(Debug, Serialize)]
pub struct Failure {
    kind: &'static str,
    message: &'static str,
    retryable: bool,
}

impl Failure {
    pub fn new(kind: &'static str, message: &'static str) -> Self {
        Self {
            kind,
            message,
            retryable: false,
        }
    }

    pub fn config(message: &'static str) -> Self {
        Self::new("config", message)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for Failure {}

pub enum Request {
    Discover,
    Call {
        name: String,
        arguments: Map<String, Value>,
    },
}

impl Request {
    pub fn parse(input: &Value, allowed: &HashSet<String>) -> Result<Self, Failure> {
        let invalid = || {
            Failure::new(
                "invalid_request",
                "Expected list_tools or one tool call with id, name and object arguments",
            )
        };
        let fields = input.as_object().ok_or_else(invalid)?;
        let only = |keys: &[&str]| fields.keys().all(|k| keys.contains(&k.as_str()));
        if only(&["operation", "context"]) && input["operation"] == "list_tools" {
            return Ok(Self::Discover);
        }
        if !only(&["id", "name", "arguments", "context"]) {
            return Err(invalid());
        }
        let nonblank = |key: &str| input[key].as_str().filter(|s| !s.trim().is_empty());
        nonblank("id").ok_or_else(invalid)?;
        let name = nonblank("name").ok_or_else(invalid)?;
        let arguments = input["arguments"].as_object().ok_or_else(invalid)?;
        if !allowed.contains(name) {
            return Err(Failure::new("forbidden", "Tool is not allowed"));
        }
        Ok(Self::Call {
            name: name.to_owned(),
            arguments: arguments.clone(),
        })
    }
}

pub fn payload(input: &Value, result: Result<Value, Failure>) -> Value {
    let mut output = result.unwrap_or_else(|error| json!({"error":error}));
    for field in ["id", "name", "context"] {
        if let Some(value) = input.get(field)
            && (field == "context" || value.is_string())
        {
            output[field] = value.clone();
        }
    }
    output
}
