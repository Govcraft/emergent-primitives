//! Apply one input or deadline to the latest committed state.
use crate::{Action, Change, HandlerError, Machine, Message, Output, Result, State, store::Store};
use serde_json::{Value, json};

#[derive(Debug)]
pub(crate) struct Processor {
    pub(crate) machine: Box<dyn Machine>,
    pub(crate) store: Store,
}

impl Processor {
    fn key(&self, payload: &Value) -> Result<Value> {
        self.machine
            .common()
            .key
            .iter()
            .map(|path| {
                let value = path.get(payload)?;
                if value.is_object() || value.is_array() {
                    return Err(format!("{} must be a scalar", path.source()).into());
                }
                Ok(value.clone())
            })
            .collect::<Result<Vec<_>>>()
            .map(Value::Array)
    }

    pub(crate) fn input(&mut self, input: &Message, now: u64) -> Result<()> {
        let (key, change) = match self.key(&input.payload) {
            Ok(key) => {
                let state = self.store.get(&key)?;
                let change = self.machine.step(&key, state, Action::Input(input), now);
                (key, change)
            }
            Err(error) => (Value::Null, Err(error)),
        };
        let change = match change {
            Ok(change) => change,
            Err(HandlerError::Invalid(reason)) => Change::keep().emit(Output::new(
                &self.machine.common().error_as,
                input,
                json!({"event": "error", "reason": reason}),
            )),
            Err(error) => return Err(error),
        };
        let receipt = self
            .machine
            .remember_inputs()
            .then(|| input.id().to_string());
        self.commit(&key, change, receipt.as_deref())
    }

    /// A scheduled wake is only a hint. A reset or cancellation may have
    /// superseded it, even if the old wake is already in the mailbox.
    pub(crate) fn expire(&mut self, now: u64, missed: bool) -> Result<Option<u64>> {
        while let Some((deadline, key)) = self.store.next_due()? {
            if deadline > now {
                return Ok(Some(deadline));
            }
            let state = self.store.get(&key)?;
            let change = self
                .machine
                .step(&key, state, Action::Due { missed }, now)?;
            if matches!(change.state, State::Keep)
                || matches!(change.state, State::Put(_, Some(next)) if next <= now)
            {
                return Err("deadline transition did not advance".into());
            }
            self.commit(&key, change, None)?;
        }
        Ok(None)
    }

    fn commit(&mut self, key: &Value, change: Change, receipt: Option<&str>) -> Result<()> {
        if change.outputs.is_empty() && change.state == State::Keep {
            return Ok(());
        }
        let messages = change
            .outputs
            .into_iter()
            .map(|output| envelope(self.machine.kind(), key, output))
            .collect::<Result<Vec<_>>>()?;
        self.store.commit(
            key,
            &change.state,
            &messages,
            self.machine.max_keys(),
            receipt,
        )
    }
}

fn envelope(kind: &str, key: &Value, mut output: Output) -> Result<Message> {
    let trigger = output.trigger;
    let mut payload = match trigger.payload {
        fields @ Value::Object(_) => fields,
        value => json!({"input": value}),
    };
    output.details["key"] = key.clone();
    payload[kind] = output.details;
    Ok(Message::try_new(&output.topic)?
        .with_correlation_id_option(trigger.correlation_id.as_ref())
        .with_causation_from_message(&trigger.id)
        .with_payload(payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Common;
    use emergent_client::types::{CausationId, CorrelationId};

    #[derive(Debug)]
    struct Counter(Common);

    impl Machine for Counter {
        fn common(&self) -> &Common {
            &self.0
        }
        fn kind(&self) -> &'static str {
            "count"
        }
        fn inputs(&self) -> Vec<String> {
            vec!["task.in".into()]
        }
        fn outputs(&self) -> Vec<String> {
            vec!["task.out".into()]
        }
        fn step(
            &self,
            _: &Value,
            state: Option<Value>,
            action: Action<'_>,
            now: u64,
        ) -> Result<Change> {
            let Action::Input(message) = action else {
                return Ok(Change::remove());
            };
            let n: u64 = state
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default();
            Ok(Change::put(json!(n + 1), Some(now + 10)).emit(Output::new(
                "task.out",
                message,
                json!({"previous": n}),
            )))
        }
    }

    fn processor(directory: &tempfile::TempDir) -> Result<Processor> {
        Ok(Processor {
            machine: Box::new(Counter(Common {
                key: vec![".run".parse()?, ".items[0].stage".parse()?],
                state: None,
                error_as: "task.invalid".into(),
            })),
            store: Store::open(&directory.path().join("test.db"), "counter")?,
        })
    }

    #[test]
    fn composite_keys_are_ordered_typed_and_independent_across_restart() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut owner = processor(&directory)?;
        for (run, stage) in [
            (json!("A"), 1),
            (json!("B"), 1),
            (json!("A"), 2),
            (json!("A"), 1),
        ] {
            owner.input(
                &Message::new("task.in").with_payload(json!({
                    "run": run, "items": [{"stage": stage}]
                })),
                3,
            )?;
        }
        drop(owner);
        let mut owner = processor(&directory)?;
        assert_eq!(owner.store.get(&json!(["A", 1]))?, Some(json!(2)));
        assert_eq!(owner.store.get(&json!(["B", 1]))?, Some(json!(1)));
        assert_eq!(owner.store.get(&json!(["A", 2]))?, Some(json!(1)));
        assert_eq!(owner.store.get(&json!(["A", "1"]))?, None);
        assert_eq!(owner.expire(12, true)?, Some(13));
        assert_eq!(owner.expire(13, false)?, None);
        assert_eq!(owner.store.get(&json!(["A", 1]))?, None);
        Ok(())
    }

    #[test]
    fn bad_keys_only_queue_correlated_errors() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut owner = processor(&directory)?;
        for payload in [
            json!({}),
            json!({"run":null}),
            json!({"run":[]}),
            json!(false),
        ] {
            let input = Message::new("task.in")
                .with_payload(&payload)
                .with_correlation_id(CorrelationId::new());
            owner.input(&input, 7)?;
            let (id, message) = owner.store.pending()?.ok_or("missing diagnostic")?;
            assert_eq!(message.message_type.as_str(), "task.invalid");
            assert_eq!(message.correlation_id, input.correlation_id);
            assert_eq!(message.causation_id, Some(CausationId::from(&input.id)));
            assert!(message.payload["count"]["reason"].is_string());
            assert_eq!(owner.store.next_due()?, None);
            assert_eq!(owner.store.get(&Value::Null)?, None);
            owner.store.ack(id)?;
        }
        Ok(())
    }

    #[test]
    fn incompatible_records_are_fatal_instead_of_being_blamed_on_the_input() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut owner = processor(&directory)?;
        owner.store.commit(
            &json!(["A", 1]),
            &State::Put(json!("bad"), None),
            &[],
            None,
            None,
        )?;
        let message =
            Message::new("task.in").with_payload(json!({"run":"A","items":[{"stage":1}]}));
        assert!(matches!(
            owner.input(&message, 1),
            Err(HandlerError::State(_))
        ));
        assert!(owner.store.pending()?.is_none());
        Ok(())
    }
}
