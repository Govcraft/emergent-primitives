//! Gate inference by spend already reported for a durable key.
use acton_inference_accounting::{
    Budget, BudgetConfig, BudgetDecision, BudgetEvent, ModelPricing, PricingTable, Spend, Usage,
    crossings, decide, dollars_to_microusd,
};
use clap::Parser;
use keyed_handler::{Action, Change, Common, Machine, Message, Output, Result, run};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, process::ExitCode};

/// Check a model's recorded spend before forwarding requests.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    #[command(flatten)]
    common: Common,
    /// Candidate request topic.
    #[arg(short, long, default_value = "budget.requested")]
    subscribe: String,
    /// Completion topic carrying model, provider and usage.
    #[arg(long, default_value = "llm.completed")]
    record_on: String,
    /// Topic for admitted requests.
    #[arg(long, default_value = "llm.requested")]
    publish_as: String,
    /// Topic for declined requests.
    #[arg(long, default_value = "budget.denied")]
    denied_as: String,
    /// Topic for spend updates.
    #[arg(long, default_value = "budget.recorded")]
    recorded_as: String,
    /// Expected provider on every usage report.
    #[arg(long)]
    provider: String,
    /// Expected model on every usage report.
    #[arg(long)]
    model: String,
    /// Spending cap per key in USD. Zero denies every request.
    #[arg(long, value_parser = amount)]
    limit_usd: f64,
    /// Warning threshold as a percentage of the cap. Zero disables warnings.
    #[arg(long, default_value = "80", value_parser = clap::value_parser!(u8).range(0..=100))]
    warn_at: u8,
    /// USD per million uncached input tokens.
    #[arg(long, value_parser = amount)]
    input_per_mtok: f64,
    /// USD per million output tokens.
    #[arg(long, value_parser = amount)]
    output_per_mtok: f64,
    /// USD per million cache reads. Defaults to the input rate.
    #[arg(long, value_parser = amount)]
    cache_read_per_mtok: Option<f64>,
    /// USD per million cache writes. Defaults to the input rate.
    #[arg(long, value_parser = amount)]
    cache_creation_per_mtok: Option<f64>,
}

fn amount(value: &str) -> std::result::Result<f64, &'static str> {
    let usd = value.parse::<f64>().map_err(|_| "expected a USD amount")?;
    let micro = dollars_to_microusd(usd);
    if !usd.is_finite() || usd < 0.0 || micro == u64::MAX || (usd > 0.0 && micro == 0) {
        return Err("expected zero or a positive amount representable in micro-USD");
    }
    Ok(usd)
}

#[derive(Debug)]
struct Gate {
    args: Args,
    config: BudgetConfig,
    rates: PricingTable,
    price: ModelPricing,
}

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
    usage: Usage,
    // Missing or unpriceable usage must never silently restore headroom.
    incomplete: bool,
}

impl Gate {
    fn new(args: Args) -> Result<Self> {
        let config = Budget::usd(args.limit_usd)
            .warn_at_percent(args.warn_at)
            .to_config()
            .map_err(|e| e.to_string())?;
        let input = args.input_per_mtok;
        let price = ModelPricing::from_dollars_per_mtok(input, args.output_per_mtok)
            .with_cache_read_per_mtok(args.cache_read_per_mtok.unwrap_or(input))
            .with_cache_creation_per_mtok(args.cache_creation_per_mtok.unwrap_or(input));
        let mut rates = PricingTable::new();
        rates.insert(&args.provider, price);
        Ok(Self {
            args,
            config,
            rates,
            price,
        })
    }

    fn spend(&self, usage: Usage) -> Spend {
        Spend::from_usage(&self.rates, [(self.args.provider.as_str(), usage)])
    }

    fn report(&self, payload: &Value) -> Option<Usage> {
        if payload.get("model")?.as_str()? != self.args.model
            || payload.get("provider")?.as_str()? != self.args.provider
        {
            return None;
        }
        Usage::deserialize(payload.get("usage")?)
            .ok()
            .filter(|u| !u.is_empty())
    }

    fn record(&self, msg: &Message, mut ledger: Ledger) -> Result<Change> {
        let Some(usage) = self.report(msg.payload()) else {
            ledger.incomplete = true;
            return Ok(Change::put(serde_json::to_value(ledger)?, None).emit(Output::new(
                &self.args.common.error_as, msg,
                json!({"event":"error","reason":"unknown provider, model or usage","incomplete":true}),
            )));
        };
        let before = self.spend(ledger.usage);
        ledger.usage += usage;
        let after = self.spend(ledger.usage);
        let thresholds = crossings(&self.config, &before, &after);
        let details = json!({
            "event": "recorded",
            "spent_microusd": after.total_microusd(),
            "cost_microusd": after.total_microusd() - before.total_microusd(),
            "limit_microusd": self.config.total_microusd(),
            "incomplete": ledger.incomplete,
            "warning": thresholds.iter().any(|e| matches!(e, BudgetEvent::ThresholdCrossed { .. })),
            "exceeded": thresholds.iter().any(|e| matches!(e, BudgetEvent::Exceeded { .. })),
        });
        Ok(
            Change::put(serde_json::to_value(ledger)?, None).emit(Output::new(
                &self.args.recorded_as,
                msg,
                details,
            )),
        )
    }
}

impl Machine for Gate {
    fn common(&self) -> &Common {
        &self.args.common
    }
    fn kind(&self) -> &'static str {
        "budget"
    }
    fn remember_inputs(&self) -> bool {
        true
    }
    fn state_schema(&self) -> Value {
        json!([self.args.provider, self.args.model, self.price])
    }
    fn inputs(&self) -> Vec<String> {
        vec![self.args.subscribe.clone(), self.args.record_on.clone()]
    }
    fn outputs(&self) -> Vec<String> {
        vec![
            self.args.publish_as.clone(),
            self.args.denied_as.clone(),
            self.args.recorded_as.clone(),
        ]
    }
    fn validate(&self) -> Result<()> {
        if self.args.model.trim().is_empty() || self.args.provider.trim().is_empty() {
            return Err("model and provider must not be blank".into());
        }
        let mut outputs = self.outputs();
        outputs.push(self.args.common.error_as.clone());
        if outputs.iter().collect::<HashSet<_>>().len() != outputs.len() {
            return Err("assign a different topic to each budget output".into());
        }
        Ok(())
    }
    fn step(&self, _: &Value, state: Option<Value>, action: Action<'_>, _: u64) -> Result<Change> {
        let Action::Input(msg) = action else {
            return Err("unexpected budget deadline".into());
        };
        let ledger: Ledger = state
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        if msg.message_type.as_str() == self.args.record_on {
            return self.record(msg, ledger);
        }
        let spend = self.spend(ledger.usage);
        let allowed = !ledger.incomplete
            && decide(&self.config, &spend, &self.args.provider) == BudgetDecision::Allowed;
        let (topic, event) = if allowed {
            (&self.args.publish_as, "allowed")
        } else {
            (&self.args.denied_as, "denied")
        };
        Ok(Change::keep().emit(Output::new(
            topic,
            msg,
            json!({
                "event": event,
                "spent_microusd": spend.total_microusd(),
                "limit_microusd": self.config.total_microusd(),
                "incomplete": ledger.incomplete,
            }),
        )))
    }
}

fn main() -> ExitCode {
    match Gate::new(Args::parse()) {
        Ok(gate) => run(gate),
        Err(error) => {
            eprintln!("invalid budget configuration: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keyed_handler::State;

    fn gate(limit: &str) -> Result<Gate> {
        Gate::new(
            Args::try_parse_from([
                "budget-handler",
                "--key",
                ".context.account",
                "--provider",
                "ollama",
                "--model",
                "demo",
                "--limit-usd",
                limit,
                "--input-per-mtok",
                "0.5",
                "--output-per-mtok",
                "2",
            ])
            .map_err(|e| e.to_string())?,
        )
    }

    fn apply(
        gate: &Gate,
        state: &mut Option<Value>,
        topic: &str,
        payload: Value,
    ) -> Result<Output> {
        let msg = Message::new(topic).with_payload(payload);
        let change = gate.step(&json!(["A"]), state.clone(), Action::Input(&msg), 0)?;
        if let State::Put(value, _) = change.state {
            *state = Some(value);
        }
        let [output] = change
            .outputs
            .try_into()
            .map_err(|_| "expected one outcome")?;
        Ok(output)
    }

    fn report(n: u64) -> Value {
        json!({"provider":"ollama","model":"demo","usage": Usage {input_tokens:n,..Usage::default()}})
    }

    #[test]
    fn aggregates_before_rounding_and_refuses_at_the_cap() -> Result<()> {
        let gate = gate("0.000005")?;
        let mut state = None;
        let request = json!({"prompt":"hi","context":{"account":"A"}});
        let admitted = apply(&gate, &mut state, "budget.requested", request.clone())?;
        assert_eq!(admitted.topic, "llm.requested");
        assert_eq!(admitted.trigger.payload, request);
        for (tokens, cost, warning, exceeded) in [
            (1, 0, false, false),
            (7, 4, true, false),
            (2, 1, false, true),
            (2, 1, false, false),
        ] {
            let out = apply(&gate, &mut state, "llm.completed", report(tokens))?;
            assert_eq!(out.topic, "budget.recorded");
            assert_eq!(out.details["cost_microusd"], cost);
            assert_eq!(out.details["warning"], warning);
            assert_eq!(out.details["exceeded"], exceeded);
            if exceeded {
                assert_eq!(
                    apply(&gate, &mut state, "budget.requested", request.clone())?.topic,
                    "budget.denied"
                );
            }
        }
        assert_eq!(
            apply(&gate, &mut state, "budget.requested", request)?.details["spent_microusd"],
            6
        );
        Ok(())
    }

    #[test]
    fn bad_or_unknown_usage_blocks_the_key_even_after_a_good_report() -> Result<()> {
        let gate = gate("1")?;
        let mut wrong_model = report(10);
        wrong_model["model"] = json!("other");
        for bad in [report(0), wrong_model, json!({})] {
            let mut state = None;
            assert_eq!(
                apply(&gate, &mut state, "llm.completed", bad)?.topic,
                "handler.error"
            );
            apply(&gate, &mut state, "llm.completed", report(1))?;
            let out = apply(&gate, &mut state, "budget.requested", json!({}))?;
            assert_eq!(out.topic, "budget.denied");
            assert_eq!(out.details["incomplete"], true);
        }
        Ok(())
    }

    #[test]
    fn invalid_limits_are_configuration_errors_and_zero_is_a_stop() -> Result<()> {
        for bad in ["NaN", "inf", "-5", "1e-100", "1e100"] {
            assert!(gate(bad).is_err());
        }
        assert_eq!(
            apply(&gate("0")?, &mut None, "budget.requested", json!({}))?.topic,
            "budget.denied"
        );
        Ok(())
    }

    #[test]
    fn cache_usage_defaults_to_input_price() -> Result<()> {
        let gate = gate("1")?;
        let usage = Usage {
            input_tokens: 2,
            output_tokens: 2,
            cache_read_tokens: 4,
            cache_creation_tokens: 6,
        };
        assert_eq!(gate.spend(usage).total_microusd(), 10);
        Ok(())
    }
}
