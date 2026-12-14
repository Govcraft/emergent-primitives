//! Evaluate Cedar authorization requests independently from normative assessments.
use assessment_common::{Assessor, Error, Finding, Input, Result, read, revision, run};
use cedar_policy::{
    Authorizer, Context, Decision, Entities, EntityUid, PolicySet, Request, Schema, ValidationMode,
    Validator,
};
use clap::Parser;
use serde_json::{Value, json};
use std::{path::PathBuf, process::ExitCode};

/// Evaluate requests against a validated, local Cedar policy bundle.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Trusted request topic (repeatable).
    #[arg(short, long, required = true)]
    subscribe: Vec<String>,
    /// Static Cedar policies.
    #[arg(long)]
    policies: PathBuf,
    /// Cedar schema in human-readable syntax.
    #[arg(long)]
    schema: PathBuf,
    /// JSON entity set containing trusted principals and resources.
    #[arg(long)]
    entities: PathBuf,
    /// Allowed requests.
    #[arg(long, default_value = "authorization.granted")]
    permit_as: String,
    /// Denied requests, including default deny.
    #[arg(long, default_value = "authorization.denied")]
    deny_as: String,
    /// Invalid requests or policy evaluation errors.
    #[arg(long, default_value = "handler.error")]
    error_as: String,
}

struct Cedar {
    args: Args,
    authorizer: Authorizer,
    schema: Schema,
    policies: PolicySet,
    entities: Entities,
    digest: String,
}

fn invalid(e: impl std::fmt::Display) -> Error {
    Error(e.to_string())
}

impl Cedar {
    fn load(args: Args) -> Result<Self> {
        let policies = read(&args.policies)?;
        let schema = read(&args.schema)?;
        let entities = read(&args.entities)?;
        Self::parse(args, &policies, &schema, &entities)
    }

    fn parse(args: Args, policies: &str, schema: &str, entities: &str) -> Result<Self> {
        let digest = revision(&[policies, schema, entities]);
        let schema = schema.parse::<Schema>().map_err(invalid)?;
        let policies = policies.parse::<PolicySet>().map_err(invalid)?;
        if policies.templates().next().is_some() {
            return Err(Error(
                "supply static Cedar policies, not unlinked templates".into(),
            ));
        }
        let validation = Validator::new(schema.clone()).validate(&policies, ValidationMode::Strict);
        if let Some(e) = validation.validation_errors().next() {
            return Err(invalid(e));
        }
        let entities = Entities::from_json_str(entities, Some(&schema)).map_err(invalid)?;
        Ok(Self {
            args,
            authorizer: Authorizer::new(),
            schema,
            policies,
            entities,
            digest,
        })
    }

    fn request(&self, input: &Input) -> Result<Request> {
        let uid = |s: &str| -> Result<EntityUid> {
            let uid = s.parse::<EntityUid>().map_err(invalid)?;
            // Norms compare the exact same identifier strings.
            if uid.to_string() != s {
                return Err(Error("use canonical Cedar entity identifiers".into()));
            }
            Ok(uid)
        };
        let principal = uid(&input.principal)?;
        let resource = uid(&input.resource)?;
        let action = uid(&input.action)?;
        if self.entities.get(&principal).is_none() || self.entities.get(&resource).is_none() {
            return Err(Error(
                "principal or resource missing from trusted entity set".into(),
            ));
        }
        let context = Context::from_json_value(
            Value::Object(input.context.clone()),
            Some((&self.schema, &action)),
        )
        .map_err(invalid)?;
        Request::new(principal, action, resource, context, Some(&self.schema)).map_err(invalid)
    }
}

impl Assessor for Cedar {
    fn kind(&self) -> &'static str {
        "authorization"
    }
    fn inputs(&self) -> &[String] {
        &self.args.subscribe
    }
    fn outputs(&self) -> Vec<&str> {
        vec![&self.args.permit_as, &self.args.deny_as]
    }
    fn error_as(&self) -> &str {
        &self.args.error_as
    }
    fn evaluate(&self, input: &Input) -> Result<Option<Finding>> {
        let response =
            self.authorizer
                .is_authorized(&self.request(input)?, &self.policies, &self.entities);
        let mut rules: Vec<_> = response
            .diagnostics()
            .reason()
            .map(ToString::to_string)
            .collect();
        rules.sort_unstable();
        // Cedar can report Allow while skipping a rule that failed to evaluate.
        if response.diagnostics().errors().next().is_some() {
            return Ok(Some(Finding {
                topic: self.args.error_as.clone(),
                details: json!({
                    "verdict":"error","reason":"Cedar policy evaluation failed","revision":self.digest,
                    "errors":response.diagnostics().errors().map(ToString::to_string).collect::<Vec<_>>()
                }),
            }));
        }
        let (topic, verdict, reason) = match response.decision() {
            Decision::Allow => (&self.args.permit_as, "granted", "permit"),
            Decision::Deny if rules.is_empty() => (&self.args.deny_as, "denied", "default_deny"),
            Decision::Deny => (&self.args.deny_as, "denied", "forbid"),
        };
        Ok(Some(Finding {
            topic: topic.clone(),
            details: json!({
                "verdict":verdict,"reason":reason,"rules":rules,"revision":self.digest
            }),
        }))
    }
}

fn main() -> ExitCode {
    run(Cedar::load(Args::parse()))
}

#[cfg(test)]
mod tests;
