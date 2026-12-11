use crate::HandlerError;
use serde_json::Value;
use std::str::FromStr;

/// The field and nonnegative array-index subset of jq paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Path(String, Vec<Part>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Field(String),
    Index(usize),
}

impl FromStr for Path {
    type Err = HandlerError;

    fn from_str(source: &str) -> Result<Self, HandlerError> {
        let invalid = || {
            HandlerError::Invalid(format!(
                "invalid path {source:?}, expected .field or .array[0].field"
            ))
        };
        let mut rest = source.strip_prefix('.').ok_or_else(invalid)?;
        let mut parts = Vec::new();
        loop {
            if !rest.starts_with('[') || !parts.is_empty() {
                let len = rest
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                let field = &rest[..len];
                if field.is_empty() || field.as_bytes()[0].is_ascii_digit() {
                    return Err(invalid());
                }
                parts.push(Part::Field(field.to_owned()));
                rest = &rest[len..];
            }
            while let Some(indexed) = rest.strip_prefix('[') {
                let (index, suffix) = indexed.split_once(']').ok_or_else(invalid)?;
                if !index.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(invalid());
                }
                parts.push(Part::Index(index.parse().map_err(|_| invalid())?));
                rest = suffix;
            }
            if rest.is_empty() {
                return Ok(Self(source.to_owned(), parts));
            }
            rest = rest.strip_prefix('.').ok_or_else(invalid)?;
        }
    }
}

impl Path {
    /// Resolve a non-null value in the supplied payload.
    pub fn get<'a>(&self, payload: &'a Value) -> Result<&'a Value, HandlerError> {
        self.1.iter().try_fold(payload, |value, part| {
            match part {
                Part::Field(field) => value.get(field),
                Part::Index(index) => value.get(*index),
            }
            .filter(|v| !v.is_null())
            .ok_or_else(|| format!("missing or null field {}", self.0).into())
        })
    }

    /// The original path used for diagnostics and persisted identity.
    pub fn source(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lookups_reject_unresolved_paths_and_preserve_types() -> Result<(), HandlerError> {
        let input = json!([{"run": {"id": [null, 2, "2", false]}}]);
        let path = |text: &str| text.parse::<Path>()?.get(&input);
        assert_eq!(path(".[0].run.id[1]")?, 2);
        assert_eq!(path(".[0].run.id[2]")?, "2");
        assert_eq!(path(".[0].run.id[3]")?, false);
        for missing in [".[0].run.id[0]", ".[1]", ".[0].missing"] {
            assert!(path(missing).is_err());
        }
        Ok(())
    }

    #[test]
    fn unsupported_expressions_fail_at_startup() {
        for bad in [
            ".",
            "id",
            ".a.",
            ".a..b",
            ".[]",
            ".a[-1]",
            ".a | keys",
            ".id?",
        ] {
            assert!(bad.parse::<Path>().is_err(), "{bad}");
        }
    }
}
