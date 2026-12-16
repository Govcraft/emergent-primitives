//! SEP-3415 push streams. Each stream owns its position and wakes on IPC
//! deliveries or a heartbeat. A cursor is advanced only after a successful
//! write or after ruling out every row in the intervening interval.
use crate::{
    catalog::{Cursor, Subscription, occurrence},
    config::{DELIVERED, SUBSCRIBED, UNSUBSCRIBED},
    fabric::{Fabric, Page, unavailable},
    server::{Context, Session},
};
use chrono::Utc;
use emergent_client::EmergentMessage;
use mti::prelude::*;
use rmcp::{
    ErrorData,
    model::{CustomNotification, CustomResult, ErrorCode, ServerNotification},
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep_until, timeout};

const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";

struct Stream<'a> {
    context: &'a Context,
    fabric: &'a Fabric,
    subscription: Subscription,
    scope: String,
    identity: Value,
    heartbeat: Duration,
}

struct Position {
    store: String,
    after: u64,
    eviction_seen: u64,
    replay_head: u64,
    oldest_ms: u64,
}

impl Position {
    fn start(
        page: &Page,
        previous: Option<Cursor<'_>>,
        max_age: Option<u64>,
        now: u64,
    ) -> (Self, bool) {
        let mut after = page.head;
        let mut gap = false;
        let mut oldest_ms = 0;
        if let Some(last) = previous {
            if last.store == page.store_id && last.sequence <= page.head {
                after = last.sequence;
                gap = after < page.evicted_through;
                oldest_ms = max_age.map_or(0, |age| now.saturating_sub(age));
            } else {
                gap = true;
            }
        }
        (
            Self {
                store: page.store_id.clone(),
                after,
                eviction_seen: page.evicted_through,
                replay_head: page.head,
                oldest_ms,
            },
            gap,
        )
    }

    fn stale(&self, sequence: u64, message: &EmergentMessage) -> bool {
        sequence <= self.replay_head && message.timestamp_ms.as_millis() < self.oldest_ms
    }

    /// Persist a fresh safe position on a gap. Rows before a timestamp
    /// eviction may still be visible. Never step over one of those rows.
    fn advance_gap(&mut self, page: &Page) {
        if let Some(entry) = page
            .events
            .iter()
            .find(|row| row.sequence > self.after && !self.stale(row.sequence, &row.message))
        {
            self.after = entry.sequence - 1;
        } else if page.more {
            if let Some(entry) = page.events.last() {
                self.after = self.after.max(entry.sequence);
            }
        } else {
            self.after = page.head;
        }
    }

    fn cursor(&self, scope: &str) -> String {
        Cursor {
            store: &self.store,
            sequence: self.after,
        }
        .encode(scope)
    }
}

pub async fn subscribe(
    session: &Session,
    context: &Context,
    request: Subscription,
) -> Result<CustomResult, ErrorData> {
    let _slot = session.slots.try_acquire().map_err(|_| {
        ErrorData::new(
            ErrorCode(-32025),
            "Subscription limit reached",
            Some(json!({"limit":"subscriptions","max":crate::server::STREAMS})),
        )
    })?;
    let stream = Stream {
        context,
        fabric: &session.fabric,
        scope: request.scope(&session.fabric.access),
        identity: json!({
            "session_id":session.id,
            "subscription_id":"sub".create_type_id::<V7>().to_string(),
            "topic":request.name, "principal":session.fabric.access.principal
        }),
        heartbeat: Duration::from_millis(
            request.heartbeat_ms.unwrap_or(30_000).clamp(1000, 60_000),
        ),
        subscription: request,
    };
    let previous = stream
        .subscription
        .cursor
        .as_deref()
        .map(|c| Cursor::parse(c, &stream.scope))
        .transpose()?;
    // Subscribe to wakeups before taking the boundary snapshot.
    let mut changes = session.fabric.changes.clone();
    changes.borrow_and_update();
    let page = stream
        .fabric
        .scan(
            &stream.subscription.name,
            previous.as_ref().map(|c| c.sequence),
        )
        .await?;
    let now = Utc::now().timestamp_millis().unsigned_abs();
    let (position, gap) = Position::start(&page, previous, stream.subscription.max_age_ms, now);
    if !context.ct.is_cancelled() {
        stream.lifecycle(SUBSCRIBED).await?;
        let result = stream.run(position, page, gap, changes).await;
        let closed = stream.lifecycle(UNSUBSCRIBED).await;
        if let Err(error) = result.and(closed)
            && !context.ct.is_cancelled()
        {
            stream.send("terminated", json!({"error":error})).await?;
        }
    }
    Ok(CustomResult::new(
        json!({"resultType":"complete","_meta":{(SUBSCRIPTION_ID):context.id}}),
    ))
}

impl Stream<'_> {
    async fn lifecycle(&self, topic: &str) -> Result<(), ErrorData> {
        self.fabric
            .publish(EmergentMessage::new(topic).with_payload(&self.identity))
            .await
    }

    async fn delivered(&self, message: &EmergentMessage) -> Result<(), ErrorData> {
        let mut payload = self.identity.clone();
        payload["event_id"] = json!(message.id);
        payload["case"] = json!(message.id);
        payload["action"] = json!("Action::\"respond\"");
        payload["resource"] = json!(format!("Event::\"{}\"", message.id));
        self.fabric
            .publish(
                EmergentMessage::new(DELIVERED)
                    .with_correlation_id_option(message.correlation_id.as_ref())
                    .with_causation_id(&message.id)
                    .with_payload(payload),
            )
            .await
    }

    async fn notify(&self, kind: &str, mut fields: Value, cursor: String) -> Result<(), ErrorData> {
        fields["cursor"] = cursor.into();
        self.send(kind, fields).await
    }

    async fn send(&self, kind: &str, mut fields: Value) -> Result<(), ErrorData> {
        fields["_meta"] = json!({(SUBSCRIPTION_ID): self.context.id});
        let notification =
            CustomNotification::new(format!("notifications/events/{kind}"), Some(fields));
        timeout(
            Duration::from_secs(5),
            self.context
                .peer
                .send_notification(ServerNotification::CustomNotification(notification)),
        )
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())
    }

    /// A read can safely resume from the same cursor. Keep error frames
    /// free of cursors so a failed read never changes the client's position.
    async fn next_page(&self, after: u64) -> Result<Page, ErrorData> {
        for attempt in 0..3 {
            match self.fabric.scan(&self.subscription.name, Some(after)).await {
                Ok(page) => return Ok(page),
                Err(error) => self.send("error", json!({"error":error})).await?,
            }
            tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
        }
        self.fabric.scan(&self.subscription.name, Some(after)).await
    }

    async fn run(
        &self,
        mut position: Position,
        mut page: Page,
        mut gap: bool,
        mut changes: tokio::sync::watch::Receiver<()>,
    ) -> Result<(), ErrorData> {
        let mut initial = true;
        let mut deadline = Instant::now() + self.heartbeat;
        loop {
            if self.context.ct.is_cancelled() {
                return Ok(());
            }
            if page.store_id != position.store || page.head < position.after {
                return Err(unavailable());
            }
            // Retention is ordered by timestamp. A later insertion can expire
            // first, so report the gap without jumping past surviving rows.
            gap |= page.evicted_through > position.eviction_seen.max(position.after);
            position.eviction_seen = page.evicted_through;
            gap |= page
                .events
                .iter()
                .any(|row| position.stale(row.sequence, &row.message));
            if gap {
                position.advance_gap(&page);
            }
            if initial || gap {
                self.notify(
                    "active",
                    json!({"heartbeatMs":self.heartbeat.as_millis(),"truncated":gap}),
                    position.cursor(&self.scope),
                )
                .await?;
                initial = false;
                gap = false;
                deadline = Instant::now() + self.heartbeat;
            }
            for entry in page.events {
                if self.context.ct.is_cancelled() {
                    return Ok(());
                }
                if entry.sequence <= position.after {
                    continue;
                }
                position.after = entry.sequence;
                if !position.stale(entry.sequence, &entry.message)
                    && self.subscription.arguments.matches(&entry.message)
                {
                    self.notify("event", occurrence(&entry)?, position.cursor(&self.scope))
                        .await?;
                    self.delivered(&entry.message).await?;
                    deadline = Instant::now() + self.heartbeat;
                }
            }
            if !page.more {
                position.after = page.head;
            }
            if Instant::now() >= deadline {
                self.notify("heartbeat", json!({}), position.cursor(&self.scope))
                    .await?;
                deadline = Instant::now() + self.heartbeat;
            }
            if !page.more {
                tokio::select! {
                    biased;
                    _ = self.context.ct.cancelled() => return Ok(()),
                    status = changes.changed() => if status.is_err() { return Ok(()); },
                    _ = sleep_until(deadline) => {}
                }
            }
            page = tokio::select! {
                biased;
                _ = self.context.ct.cancelled() => return Ok(()),
                next = self.next_page(position.after) => next?,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emergent_client::types::Timestamp;

    fn snapshot() -> Page {
        Page {
            store_id: "store".into(),
            head: 24,
            evicted_through: 13,
            events: vec![],
            more: false,
        }
    }

    #[test]
    fn bootstrap_skips_history_and_fresh_resume_is_exclusive() {
        let (fresh, gap) = Position::start(&snapshot(), None, Some(50), 1000);
        assert!(!gap);
        assert_eq!(fresh.after, 24);
        assert_eq!(fresh.oldest_ms, 0);
        let (resume, gap) = Position::start(
            &snapshot(),
            Some(Cursor {
                store: "store",
                sequence: 13,
            }),
            None,
            1000,
        );
        assert!(!gap);
        assert_eq!(resume.after, 13);
    }

    #[test]
    fn gaps_announce_retention_and_replaced_databases() {
        let (start, gap) = Position::start(
            &snapshot(),
            Some(Cursor {
                store: "store",
                sequence: 9,
            }),
            None,
            1000,
        );
        assert!(gap);
        // Timestamps can go backwards. An item before the eviction watermark may still exist.
        assert_eq!(start.after, 9);
        for previous in [
            Cursor {
                store: "other",
                sequence: 6,
            },
            Cursor {
                store: "store",
                sequence: 50,
            },
        ] {
            let (reset, gap) = Position::start(&snapshot(), Some(previous), None, 1000);
            assert!(gap);
            assert_eq!(reset.after, 24);
        }
    }

    #[test]
    fn gap_cursor_preserves_survivors_and_catches_up_over_expired_pages() {
        let mut page = snapshot();
        let (mut position, _) = Position::start(
            &page,
            Some(Cursor {
                store: "store",
                sequence: 4,
            }),
            Some(100),
            1000,
        );
        let row = |sequence, timestamp| {
            let mut message = EmergentMessage::new("triage.confident");
            message.timestamp_ms = Timestamp::from_millis(timestamp);
            crate::fabric::Entry {
                sequence,
                message,
                source_verified: true,
            }
        };
        page.events = vec![row(6, 500), row(8, 950), row(14, 500)];
        position.advance_gap(&page);
        assert_eq!(position.after, 7);
        position.after = 8;
        page.events = vec![row(14, 500)];
        page.more = true;
        position.advance_gap(&page);
        assert_eq!(position.after, 14);
        page.more = false;
        position.advance_gap(&page);
        assert_eq!(position.after, page.head);
    }

    #[test]
    fn replay_age_never_filters_a_new_live_commit() {
        let (resume, _) = Position::start(
            &snapshot(),
            Some(Cursor {
                store: "store",
                sequence: 15,
            }),
            Some(100),
            1000,
        );
        let mut msg = EmergentMessage::new("triage.confident");
        msg.timestamp_ms = Timestamp::from_millis(899);
        assert!(resume.stale(24, &msg));
        assert!(!resume.stale(25, &msg));
        msg.timestamp_ms = Timestamp::from_millis(900);
        assert!(!resume.stale(24, &msg));
    }
}
