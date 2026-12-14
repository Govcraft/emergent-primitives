//! Positive permissions and prohibitions are independent sets of rules.
use super::{Assessor, Error, Finding, Input, Result, read, revision, run};
use clap::{CommandFactory, FromArgMatches, Parser};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, path::PathBuf, process::ExitCode};

/// One handler owns one question. No decision selects another handler.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Modality {
    /// Which rules explicitly permit this proposal?
    Permission,
    /// Which rules prohibit this proposal?
    Prohibition,
    /// Which prohibitions were breached by an actual observation?
    Violation,
}

#[derive(Parser)]
#[command(version)]
struct Args {
    /// Trusted input topics. Use only actual occurrences for violation-handler.
    #[arg(short, long, required = true)]
    subscribe: Vec<String>,
    /// JSON file of independent permission and prohibition rules.
    #[arg(long)]
    norms: PathBuf,
    /// Assessment topic. For violation-handler only matches are published.
    #[arg(long)]
    publish_as: String,
    /// Invalid input topic.
    #[arg(long, default_value = "handler.error")]
    error_as: String,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Effect {
    Permit,
    Forbid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    name: String,
    effect: Effect,
    principal: String,
    action: String,
    resource: String,
    #[serde(default, deserialize_with = "conditions")]
    when: Map<String, Value>,
}

// Ordinary JSON maps silently replace an earlier condition on the same fact.
fn conditions<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Map<String, Value>, D::Error> {
    struct Conditions;
    impl<'de> Visitor<'de> for Conditions {
        type Value = Map<String, Value>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique context conditions")
        }
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut facts = Map::new();
            while let Some((key, value)) = map.next_entry::<String, Value>()? {
                if key.is_empty()
                    || key.trim() != key
                    || facts.contains_key(&key)
                    || !(value.is_boolean() || value.is_string() || value.is_i64())
                {
                    return Err(de::Error::custom(format!(
                        "invalid or duplicate condition {key:?}"
                    )));
                }
                facts.insert(key, value);
            }
            Ok(facts)
        }
    }
    d.deserialize_map(Conditions)
}

struct Norms {
    mode: Modality,
    args: Args,
    rules: Vec<Rule>,
    digest: String,
}

impl Norms {
    fn parse(mode: Modality, args: Args, src: &str) -> Result<Self> {
        let mut rules: Vec<Rule> = serde_json::from_str(src).map_err(|e| Error(e.to_string()))?;
        let mut names = BTreeSet::new();
        for rule in &rules {
            if !names.insert(&rule.name)
                || [&rule.name, &rule.principal, &rule.action, &rule.resource]
                    .iter()
                    .any(|v| v.trim().is_empty() || v.trim() != v.as_str() || v.contains('*'))
            {
                return Err(Error(
                    "use unique rule names and exact, nonempty scope values".into(),
                ));
            }
        }
        rules.retain(|r| (r.effect == Effect::Permit) == (mode == Modality::Permission));
        Ok(Self {
            mode,
            args,
            rules,
            digest: revision(&[src]),
        })
    }

    fn matches(&self, input: &Input) -> Result<Vec<&str>> {
        let mut found = Vec::new();
        for rule in &self.rules {
            if (&rule.principal, &rule.action, &rule.resource)
                != (&input.principal, &input.action, &input.resource)
            {
                continue;
            }
            let mut matches = true;
            for (name, want) in &rule.when {
                let actual = input
                    .context
                    .get(name)
                    .ok_or_else(|| Error(format!("missing context.{name}")))?;
                if std::mem::discriminant(actual) != std::mem::discriminant(want)
                    || (want.is_i64() && !actual.is_i64())
                {
                    return Err(Error(format!("wrong type for context.{name}")));
                }
                matches &= actual == want;
            }
            if matches {
                found.push(rule.name.as_str());
            }
        }
        Ok(found)
    }
}

impl Assessor for Norms {
    fn kind(&self) -> &'static str {
        match self.mode {
            Modality::Permission => "permission",
            Modality::Prohibition => "prohibition",
            Modality::Violation => "violation",
        }
    }
    fn inputs(&self) -> &[String] {
        &self.args.subscribe
    }
    fn outputs(&self) -> Vec<&str> {
        vec![&self.args.publish_as]
    }
    fn error_as(&self) -> &str {
        &self.args.error_as
    }
    fn evaluate(&self, input: &Input) -> Result<Option<Finding>> {
        let rules = self.matches(input)?;
        let verdict = match (self.mode, rules.is_empty()) {
            (Modality::Violation, true) => return Ok(None),
            (_, true) => "no_match",
            (Modality::Permission, false) => "permitted",
            (Modality::Prohibition, false) => "forbidden",
            (Modality::Violation, false) => "violated",
        };
        Ok(Some(Finding {
            topic: self.args.publish_as.clone(),
            details: json!({
                "verdict":verdict,"rules":rules,"revision":self.digest
            }),
        }))
    }
}

/// Load a static ruleset and listen only on explicitly configured inputs.
pub fn run_norm(mode: Modality) -> ExitCode {
    let (name, about) = match mode {
        Modality::Permission => (
            "permission-handler",
            "Find explicit permissions for a proposal",
        ),
        Modality::Prohibition => ("prohibition-handler", "Find prohibitions for a proposal"),
        Modality::Violation => (
            "violation-handler",
            "Detect prohibited acts from trusted observations",
        ),
    };
    let matches = Args::command().name(name).about(about).get_matches();
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    run(read(&args.norms).and_then(|src| Norms::parse(mode, args, &src)))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
