use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::Result;
use crate::core::timer_wheel::{DelayedEntry, TimerWheel};
use crate::events::{IncomingEvent, normalize_event};
use crate::ledger::{AppendOutcome, SharedEventLedger};
use crate::native_observability::{
    SharedNativeHookObservability, is_native_hook_event, native_event_telemetry_fields,
    with_native_observability,
};

use crate::render::Renderer;
use crate::router::{ResolvedDelivery, Router};
use crate::sink::{Sink, SinkMessage, SinkTarget, SinkTelemetry};
use crate::telemetry;

const DEFAULT_BATCH_TICK: Duration = Duration::from_secs(1);
const MAX_ALERT_DESTINATION_KEY: usize = 512;

pub struct Dispatcher {
    rx: mpsc::Receiver<IncomingEvent>,
    router: Router,
    renderer: Box<dyn Renderer>,
    sinks: HashMap<String, Box<dyn Sink>>,
    ci_batcher: GitHubCiBatcher,
    routine_batcher: Option<RoutineDeliveryBatcher>,
    batch_tick: Duration,
    native_observability: SharedNativeHookObservability,
    ledger: Option<SharedEventLedger>,
}

static ALERT_ACCEPTANCE: OnceLock<Mutex<HashMap<String, Vec<oneshot::Sender<bool>>>>> =
    OnceLock::new();

/// Durable delivery ownership for a native pending alert. A destination is
/// claimed before the sink call and transitions to one terminal outcome
/// afterwards. Claimed destinations are intentionally not replayed: this
/// preserves at-most-once delivery across a crash between the sink call and
/// the durable outcome update, while explicit failures remain retryable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlertDeliveryState {
    Claimed,
    Delivered,
    Failed,
}

pub(crate) trait AlertDeliveryJournal: Send + Sync {
    fn state(&self, destination: &str) -> Option<AlertDeliveryState>;
    fn claim(&self, destination: &str) -> bool;
    fn record(&self, destination: &str, delivered: bool) -> bool;
}

type AlertDeliveryJournalMap = Mutex<HashMap<String, std::sync::Arc<dyn AlertDeliveryJournal>>>;

static ALERT_DELIVERY_JOURNALS: OnceLock<AlertDeliveryJournalMap> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LedgerAcceptance {
    Accepted,
    Duplicate,
    Failed,
    Unavailable,
}

pub(crate) fn register_alert_acceptance(event_id: &str) -> oneshot::Receiver<bool> {
    let (sender, receiver) = oneshot::channel();
    if let Ok(mut pending) = ALERT_ACCEPTANCE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        pending
            .entry(event_id.to_string())
            .or_default()
            .push(sender);
    }
    receiver
}

pub(crate) fn register_alert_delivery_journal(
    event_id: &str,
    journal: std::sync::Arc<dyn AlertDeliveryJournal>,
) {
    if let Ok(mut pending) = ALERT_DELIVERY_JOURNALS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        pending.insert(event_id.to_string(), journal);
    }
}

pub(crate) fn clear_alert_delivery_journal(event_id: &str) {
    if let Ok(mut pending) = ALERT_DELIVERY_JOURNALS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        pending.remove(event_id);
    }
}

fn alert_delivery_journal(
    event: &IncomingEvent,
) -> Option<std::sync::Arc<dyn AlertDeliveryJournal>> {
    let event_id = event.payload.get("event_id").and_then(Value::as_str)?;
    ALERT_DELIVERY_JOURNALS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()
        .and_then(|pending| pending.get(event_id).cloned())
}

fn resolve_alert_acceptance(event: &IncomingEvent, accepted: bool) {
    let Some(event_id) = event.payload.get("event_id").and_then(Value::as_str) else {
        return;
    };
    resolve_alert_acceptance_id(event_id, accepted);
}

pub(crate) fn resolve_alert_acceptance_id(event_id: &str, accepted: bool) {
    if let Ok(mut pending) = ALERT_ACCEPTANCE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        && let Some(senders) = pending.remove(event_id)
    {
        for sender in senders {
            let _ = sender.send(accepted);
        }
    }
}

pub(crate) fn cancel_alert_acceptance(event_id: &str) {
    if let Ok(mut pending) = ALERT_ACCEPTANCE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        pending.remove(event_id);
    }
}

impl Dispatcher {
    pub fn new(
        rx: mpsc::Receiver<IncomingEvent>,
        router: Router,
        renderer: Box<dyn Renderer>,
        sinks: HashMap<String, Box<dyn Sink>>,
        ci_batch_window: Duration,
        routine_batch_window: Option<Duration>,
        native_observability: SharedNativeHookObservability,
    ) -> Self {
        Self {
            rx,
            router,
            renderer,
            sinks,
            ci_batcher: GitHubCiBatcher::new(ci_batch_window),
            routine_batcher: routine_batch_window.map(RoutineDeliveryBatcher::new),
            batch_tick: DEFAULT_BATCH_TICK,
            native_observability,
            ledger: None,
        }
    }

    pub fn with_ledger(mut self, ledger: SharedEventLedger) -> Self {
        self.ledger = Some(ledger);
        self
    }

    #[cfg(test)]
    fn with_ci_batch_window(mut self, window: Duration) -> Self {
        self.ci_batcher = GitHubCiBatcher::new(window);
        self
    }

    #[cfg(test)]
    fn with_routine_batch_window(mut self, window: Option<Duration>) -> Self {
        self.routine_batcher = window.map(RoutineDeliveryBatcher::new);
        self
    }

    #[cfg(test)]
    fn with_batch_tick(mut self, tick: Duration) -> Self {
        self.batch_tick = tick;
        self
    }

    pub async fn run(&mut self) -> Result<()> {
        let mut ticker = tokio::time::interval(self.batch_tick);
        loop {
            tokio::select! {
                maybe_event = self.rx.recv() => {
                    match maybe_event {
                        Some(event) => {
                            let event = normalize_event(event);
                            let ledger_result = self.record_event_result(&event);
                            match ledger_result {
                                LedgerAcceptance::Duplicate => {
                                    // A pending native alert owns its
                                    // per-destination retry state outside the
                                    // event ledger. Re-enter dispatch so a
                                    // failed destination can retry while
                                    // delivered destinations are skipped.
                                    if alert_delivery_journal(&event).is_none() {
                                        resolve_alert_acceptance(&event, true);
                                        continue;
                                    }
                                }
                                LedgerAcceptance::Failed => {
                                    resolve_alert_acceptance(&event, false);
                                    continue;
                                }
                                LedgerAcceptance::Accepted => {}
                                LedgerAcceptance::Unavailable => {
                                    // Delivery remains the acceptance boundary
                                    // when the optional ledger is disabled.
                                }
                            }
                            let acceptance_event = event.clone();
                            let now_ms = now_ms();
                            self.flush_due_batches(now_ms).await?;
                            if self.is_ci_event(&event) {
                                for flushed in self.ci_batcher.observe(event, now_ms) {
                                    self.deliver_event(flushed).await;
                                }
                                if matches!(
                                    ledger_result,
                                    LedgerAcceptance::Accepted
                                        | LedgerAcceptance::Duplicate
                                        | LedgerAcceptance::Unavailable
                                ) {
                                    resolve_alert_acceptance(&acceptance_event, true);
                                }
                            } else {
                                let routed = self.resolve_and_dispatch(event, now_ms).await;
                                if let Some(event_id) = acceptance_event
                                    .payload
                                    .get("event_id")
                                    .and_then(Value::as_str)
                                {
                                    clear_alert_delivery_journal(event_id);
                                }
                                if matches!(
                                    ledger_result,
                                    LedgerAcceptance::Accepted
                                        | LedgerAcceptance::Duplicate
                                        | LedgerAcceptance::Unavailable
                                ) {
                                    resolve_alert_acceptance(&acceptance_event, routed);
                                }
                            }
                        }
                        None => {
                            break;
                        }
                    }
                }
                _ = ticker.tick() => {
                    self.flush_due_batches(now_ms()).await?;
                    self.compact_ledger(now_ms() / 1_000);

                }
            }
        }

        Ok(())
    }

    fn record_event_result(&self, event: &IncomingEvent) -> LedgerAcceptance {
        let Some(ledger) = &self.ledger else {
            return LedgerAcceptance::Unavailable;
        };
        let mut ledger = match ledger.lock() {
            Ok(ledger) => ledger,
            Err(_) => {
                eprintln!("clawhip ledger rejected event: lock_poisoned");
                return LedgerAcceptance::Failed;
            }
        };
        match ledger.append(event) {
            Ok(AppendOutcome::Appended) => LedgerAcceptance::Accepted,
            Ok(AppendOutcome::Duplicate) => LedgerAcceptance::Duplicate,
            Err(error) => {
                eprintln!("clawhip ledger rejected event: {error}");
                LedgerAcceptance::Failed
            }
        }
    }

    fn compact_ledger(&self, now_unix: u64) {
        let Some(ledger) = &self.ledger else {
            return;
        };
        let Ok(mut ledger) = ledger.lock() else {
            eprintln!("clawhip ledger compaction skipped: lock_poisoned");
            return;
        };
        if let Err(error) = ledger.compact_if_due(now_unix as i64) {
            eprintln!("clawhip ledger compaction failed: {error}");
        }
    }

    async fn flush_due_batches(&mut self, now_ms: u64) -> Result<()> {
        for event in self.ci_batcher.flush_due(now_ms) {
            self.deliver_event(event).await;
        }
        if let Some(routine_batcher) = self.routine_batcher.as_mut() {
            for batch in routine_batcher.flush_due(now_ms) {
                self.send_routine_batch(batch).await;
            }
        }
        Ok(())
    }

    fn is_ci_event(&self, event: &IncomingEvent) -> bool {
        matches!(
            event.canonical_kind(),
            "github.ci-started" | "github.ci-failed" | "github.ci-passed" | "github.ci-cancelled"
        )
    }

    async fn deliver_event(&self, event: IncomingEvent) {
        let provenance = is_native_hook_event(&event).then(|| self.router.explain(&event));
        let deliveries = match self.router.resolve(&event).await {
            Ok(deliveries) => {
                self.observe_native_route_outcome(
                    &event,
                    provenance.as_ref(),
                    Some(deliveries.len()),
                    None,
                );
                deliveries
            }
            Err(error) => {
                let error_message = error.to_string();
                self.emit_dispatch_failure(
                    &event,
                    telemetry::reason::ROUTE_NONE,
                    None,
                    error_message.clone(),
                );
                self.observe_native_route_outcome(
                    &event,
                    provenance.as_ref(),
                    None,
                    Some(error_message),
                );
                eprintln!(
                    "clawhip dispatcher failed to resolve {}: {error}",
                    event.canonical_kind()
                );
                return;
            }
        };

        for delivery in deliveries {
            self.emit_route_trace(&event, &delivery);
            self.send_delivery(&event, &delivery).await;
        }
    }

    async fn resolve_and_dispatch(&mut self, event: IncomingEvent, now_ms: u64) -> bool {
        let provenance = is_native_hook_event(&event).then(|| self.router.explain(&event));
        let deliveries = match self.router.resolve(&event).await {
            Ok(deliveries) => {
                self.observe_native_route_outcome(
                    &event,
                    provenance.as_ref(),
                    Some(deliveries.len()),
                    None,
                );
                deliveries
            }
            Err(error) => {
                let error_message = error.to_string();
                self.emit_dispatch_failure(
                    &event,
                    telemetry::reason::ROUTE_NONE,
                    None,
                    error_message.clone(),
                );
                self.observe_native_route_outcome(
                    &event,
                    provenance.as_ref(),
                    None,
                    Some(error_message),
                );
                eprintln!(
                    "clawhip dispatcher failed to resolve {}: {error}",
                    event.canonical_kind()
                );
                return false;
            }
        };
        if deliveries.is_empty() {
            return false;
        }

        let mut accepted = true;
        for delivery in deliveries {
            self.emit_route_trace(&event, &delivery);
            if self.should_batch_routine_delivery(&event, &delivery) {
                self.emit_routine_deferred(&event, &delivery);
                let Some(routine_batcher) = self.routine_batcher.as_mut() else {
                    accepted &= self.send_delivery(&event, &delivery).await;
                    continue;
                };
                routine_batcher.observe(
                    QueuedRoutineDelivery {
                        event: event.clone(),
                        delivery,
                    },
                    now_ms,
                );
                continue;
            }

            accepted &= self.send_delivery(&event, &delivery).await;
        }
        accepted
    }

    fn observe_native_route_outcome(
        &self,
        event: &IncomingEvent,
        provenance: Option<&crate::provenance::Provenance>,
        delivery_count: Option<usize>,
        error: Option<String>,
    ) {
        if !is_native_hook_event(event) {
            return;
        }

        let route_kind = match (delivery_count, provenance) {
            (Some(0), _) | (None, _) => "unresolved",
            (Some(_), Some(provenance))
                if provenance
                    .deliveries
                    .iter()
                    .any(|delivery| delivery.matched_route_index.is_some()) =>
            {
                "explicit_route"
            }
            (Some(_), _) => "default_route",
        };

        let count = delivery_count.unwrap_or_default();
        with_native_observability(&self.native_observability, |observability| {
            observability.observe_routed(event, count, route_kind);
        });

        eprintln!(
            "clawhip native hook routed: {} route={} deliveries={} error={}",
            native_event_telemetry_fields(event),
            route_kind,
            count,
            error.as_deref().unwrap_or("none")
        );
    }

    async fn send_delivery(&self, event: &IncomingEvent, delivery: &ResolvedDelivery) -> bool {
        let journal = alert_delivery_journal(event);
        let destination = journal.as_ref().map(|_| alert_destination_key(delivery));
        if let (Some(journal), Some(destination)) = (journal.as_ref(), destination.as_deref()) {
            if matches!(
                journal.state(destination),
                Some(AlertDeliveryState::Claimed | AlertDeliveryState::Delivered)
            ) {
                return true;
            }
            if !journal.claim(destination) {
                self.emit_dispatch_failure(
                    event,
                    telemetry::reason::SINK_SEND_FAILED,
                    Some(delivery),
                    "durable alert delivery ownership unavailable".to_string(),
                );
                return false;
            }
        }

        let finish = |delivered: bool| {
            if let (Some(journal), Some(destination)) = (journal.as_ref(), destination.as_deref()) {
                let persisted = journal.record(destination, delivered);
                return delivered && persisted;
            }
            delivered
        };

        let Some(sink) = self.sinks.get(delivery.sink.as_str()) else {
            self.emit_dispatch_failure(
                event,
                telemetry::reason::SINK_MISSING,
                Some(delivery),
                format!("missing sink '{}'", delivery.sink),
            );
            eprintln!(
                "clawhip dispatcher missing sink '{}' for target {}",
                delivery.sink,
                safe_target_for_log(&delivery.target)
            );
            return finish(false);
        };

        let content = match self
            .router
            .render_delivery(event, delivery, self.renderer.as_ref())
            .await
        {
            Ok(content) => content,
            Err(error) => {
                self.emit_dispatch_failure(
                    event,
                    telemetry::reason::RENDER_FAILED,
                    Some(delivery),
                    error.to_string(),
                );
                eprintln!(
                    "clawhip dispatcher failed to render {} for {}/ {}: {error}",
                    event.canonical_kind(),
                    delivery.sink,
                    safe_target_for_log(&delivery.target)
                );
                return finish(false);
            }
        };

        let mut payload = event.payload.clone();
        let mut sink_telemetry = sink_telemetry_for(event, delivery, None);
        if let Some(base_key) = payload
            .get("idempotency_key")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            // Include the route identity as well as the target so same-target
            // fanout routes keep distinct, restart-stable idempotency keys.
            let delivery_identity = alert_destination_key(delivery);
            let refined = telemetry::stable_correlation_id(
                "github.notification.delivery",
                &json!({"idempotency_key": base_key, "destination": delivery_identity}),
            );
            payload["idempotency_key"] = json!(refined);
            sink_telemetry.correlation_id = refined;
        }

        finish(
            self.send_sink_message(
                sink.as_ref(),
                &delivery.target,
                SinkMessage {
                    event_kind: event.canonical_kind().to_string(),
                    format: delivery.format.clone(),
                    content,
                    payload,
                    telemetry: Some(sink_telemetry),
                },
            )
            .await,
        )
    }

    async fn send_routine_batch(&self, batch: FlushedRoutineDeliveryBatch) {
        let Some(first) = batch.items.first() else {
            return;
        };
        if batch.items.len() == 1 {
            self.send_delivery(&first.event, &first.delivery).await;
            return;
        }

        let Some(sink) = self.sinks.get(first.delivery.sink.as_str()) else {
            self.emit_dispatch_failure(
                &first.event,
                telemetry::reason::SINK_MISSING,
                Some(&first.delivery),
                format!("missing sink '{}'", first.delivery.sink),
            );
            eprintln!(
                "clawhip dispatcher missing sink '{}' for batched target {}",
                first.delivery.sink,
                safe_target_for_log(&first.delivery.target)
            );
            return;
        };

        // Render all items, recording failures per-item (no silent loss).
        let mut rendered: Vec<(usize, String, String)> = Vec::new();
        for (idx, item) in batch.items.iter().enumerate() {
            match self
                .router
                .render_delivery_body(&item.event, &item.delivery, self.renderer.as_ref())
                .await
            {
                Ok(content) => {
                    rendered.push((idx, content, item.event.canonical_kind().to_string()));
                }
                Err(error) => {
                    self.emit_dispatch_failure(
                        &item.event,
                        telemetry::reason::RENDER_FAILED,
                        Some(&item.delivery),
                        error.to_string(),
                    );
                    eprintln!(
                        "clawhip dispatcher failed to render batched {} for {}/ {}: {error}",
                        item.event.canonical_kind(),
                        item.delivery.sink,
                        safe_target_for_log(&item.delivery.target)
                    );
                }
            }
        }

        if rendered.is_empty() {
            return;
        }

        let is_discord = matches!(
            &first.delivery.target,
            SinkTarget::DiscordChannel(_)
                | SinkTarget::DiscordThread(_)
                | SinkTarget::DiscordWebhook(_)
        );

        let total_events = rendered.len();
        let event_kinds: Vec<&str> = rendered.iter().map(|(_, _, k)| k.as_str()).collect();

        if is_discord {
            // Split into multiple ≤2000-scalar messages at event boundaries.
            // Each rendered item is included in full, or individually capped
            // if it alone exceeds the limit — never silently dropped.
            let chunks = split_discord_routine_chunks(&rendered, first, &event_kinds, total_events);
            self.emit_routine_flushed(first, total_events);
            for chunk in chunks {
                self.send_sink_message(
                    sink.as_ref(),
                    &first.delivery.target,
                    SinkMessage {
                        event_kind: "dispatch.routine-batched".to_string(),
                        format: first.delivery.format.clone(),
                        content: chunk.content,
                        payload: json!({
                            "batched": true,
                            "count": chunk.event_count,
                            "total_events": total_events,
                            "chunk_index": chunk.chunk_index,
                            "total_chunks": chunk.total_chunks,
                            "event_kinds": chunk.event_kinds,
                            "correlation_id": telemetry::correlation_id_for_event(&first.event),
                        }),
                        telemetry: Some(sink_telemetry_for(
                            &first.event,
                            &first.delivery,
                            Some(chunk.event_count),
                        )),
                    },
                )
                .await;
            }
        } else {
            // Slack / local-file: join all items, no Discord cap.
            let joined: String = rendered
                .iter()
                .map(|(_, content, _)| content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            self.emit_routine_flushed(first, total_events);
            self.send_sink_message(
                sink.as_ref(),
                &first.delivery.target,
                SinkMessage {
                    event_kind: "dispatch.routine-batched".to_string(),
                    format: first.delivery.format.clone(),
                    content: joined,
                    payload: json!({
                        "batched": true,
                        "count": total_events,
                        "event_kinds": event_kinds,
                        "correlation_id": telemetry::correlation_id_for_event(&first.event),
                    }),
                    telemetry: Some(sink_telemetry_for(
                        &first.event,
                        &first.delivery,
                        Some(total_events),
                    )),
                },
            )
            .await;
        }
    }

    async fn send_sink_message(
        &self,
        sink: &dyn Sink,
        target: &SinkTarget,
        message: SinkMessage,
    ) -> bool {
        if let Err(error) = sink.send(target, &message).await {
            let mut record = telemetry::record(
                telemetry::event_name::DISPATCH_FAILURE,
                telemetry::reason::SINK_SEND_FAILED,
                telemetry::correlation_id_for_message(&message.event_kind, &message.payload),
            );
            let safe_target = safe_target_for_log(target);
            record.insert("target".to_string(), json!(safe_target));
            record.insert("event_kind".to_string(), json!(message.event_kind));
            record.insert("error".to_string(), json!(error.to_string()));
            telemetry::emit(record);
            eprintln!("clawhip dispatcher delivery failed to {safe_target}: {error}");
            return false;
        }
        true
    }

    fn emit_route_trace(&self, event: &IncomingEvent, delivery: &ResolvedDelivery) {
        let mut record = telemetry::record(
            telemetry::event_name::ROUTE_TRACE,
            delivery.trace.result.reason_code(),
            telemetry::correlation_id_for_event(event),
        );
        record.insert("event_kind".to_string(), json!(event.canonical_kind()));
        record.insert(
            "route_result".to_string(),
            json!(delivery.trace.result.as_str()),
        );
        record.insert(
            "route_index".to_string(),
            json!(delivery.trace.matched_route_index),
        );
        record.insert(
            "event_pattern".to_string(),
            json!(delivery.trace.event_pattern),
        );
        record.insert("filter_keys".to_string(), json!(delivery.trace.filter_keys));
        record.insert("target".to_string(), json!(delivery.trace.target));
        telemetry::emit(record);
    }

    fn emit_routine_deferred(&self, event: &IncomingEvent, delivery: &ResolvedDelivery) {
        let mut record = telemetry::record(
            telemetry::event_name::ROUTINE_DEFERRED,
            telemetry::reason::ROUTINE_BATCH_DEFERRED,
            telemetry::correlation_id_for_event(event),
        );
        record.insert("event_kind".to_string(), json!(event.canonical_kind()));
        record.insert("target".to_string(), json!(delivery.trace.target));
        record.insert(
            "route_result".to_string(),
            json!(delivery.trace.result.as_str()),
        );
        telemetry::emit(record);
    }

    fn emit_routine_flushed(&self, first: &QueuedRoutineDelivery, count: usize) {
        let mut record = telemetry::record(
            telemetry::event_name::ROUTINE_FLUSHED,
            telemetry::reason::ROUTINE_BATCH_FLUSHED,
            telemetry::correlation_id_for_event(&first.event),
        );
        record.insert(
            "event_kind".to_string(),
            json!(first.event.canonical_kind()),
        );
        record.insert("target".to_string(), json!(first.delivery.trace.target));
        record.insert(
            "route_result".to_string(),
            json!(first.delivery.trace.result.as_str()),
        );
        record.insert("batch_count".to_string(), json!(count));
        telemetry::emit(record);
    }

    fn emit_dispatch_failure(
        &self,
        event: &IncomingEvent,
        reason_code: &str,
        delivery: Option<&ResolvedDelivery>,
        error: String,
    ) {
        let mut record = telemetry::record(
            telemetry::event_name::DISPATCH_FAILURE,
            reason_code,
            telemetry::correlation_id_for_event(event),
        );
        record.insert("event_kind".to_string(), json!(event.canonical_kind()));
        record.insert("error".to_string(), json!(error));
        if let Some(delivery) = delivery {
            record.insert("target".to_string(), json!(delivery.trace.target));
            record.insert(
                "route_result".to_string(),
                json!(delivery.trace.result.as_str()),
            );
            record.insert(
                "route_index".to_string(),
                json!(delivery.trace.matched_route_index),
            );
        }
        telemetry::emit(record);
    }

    fn should_batch_routine_delivery(
        &self,
        event: &IncomingEvent,
        delivery: &ResolvedDelivery,
    ) -> bool {
        self.routine_batcher.is_some()
            && delivery.sink == "discord"
            && !self.is_ci_event(event)
            && alert_delivery_journal(event).is_none()
            && !should_bypass_routine_batch(event)
    }
}

fn sink_telemetry_for(
    event: &IncomingEvent,
    delivery: &ResolvedDelivery,
    batch_count: Option<usize>,
) -> SinkTelemetry {
    SinkTelemetry {
        correlation_id: telemetry::correlation_id_for_event(event),
        route_result: Some(delivery.trace.result.as_str().to_string()),
        route_index: delivery.trace.matched_route_index,
        target: delivery.trace.target.clone(),
        batch_count,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScheduledBatchKey {
    key: String,
    version: u64,
}

#[derive(Debug, Clone)]
struct GitHubCiBatcher {
    pending: HashMap<String, PendingCiBatch>,
    timer_wheel: TimerWheel,
    window: Duration,
}

#[derive(Debug, Clone)]
struct PendingCiBatch {
    repo: String,
    number: Option<u64>,
    branch: Option<String>,
    sha: String,
    url: String,
    channel: Option<String>,
    mention: Option<String>,
    format: Option<crate::events::MessageFormat>,
    jobs: HashMap<String, BatchedCiJob>,
    expected_jobs: usize,
    run_all_terminal: bool,
    saw_in_progress: bool,
    deliver_at_ms: u64,
    version: u64,
}

#[derive(Debug, Clone, Serialize)]
struct BatchedCiJob {
    workflow: String,
    status: String,
    conclusion: Option<String>,
    url: String,
}

#[derive(Debug, Clone)]
struct RoutineDeliveryBatcher {
    pending: HashMap<String, PendingRoutineDeliveryBatch>,
    timer_wheel: TimerWheel,
    window: Duration,
}

#[derive(Debug, Clone)]
struct PendingRoutineDeliveryBatch {
    items: Vec<QueuedRoutineDelivery>,
    deliver_at_ms: u64,
    version: u64,
}

#[derive(Debug, Clone)]
struct QueuedRoutineDelivery {
    event: IncomingEvent,
    delivery: ResolvedDelivery,
}

#[derive(Debug, Clone)]
struct FlushedRoutineDeliveryBatch {
    items: Vec<QueuedRoutineDelivery>,
}

impl RoutineDeliveryBatcher {
    fn new(window: Duration) -> Self {
        Self {
            pending: HashMap::new(),
            timer_wheel: TimerWheel::new(now_ms()),
            window,
        }
    }

    fn observe(&mut self, delivery: QueuedRoutineDelivery, now_ms: u64) {
        let key = routine_batch_key(&delivery);
        let batch =
            self.pending
                .entry(key.clone())
                .or_insert_with(|| PendingRoutineDeliveryBatch {
                    items: Vec::new(),
                    deliver_at_ms: now_ms + self.window.as_millis() as u64,
                    version: 0,
                });
        batch.items.push(delivery);
        batch.version += 1;
        self.timer_wheel.schedule(DelayedEntry {
            deliver_at_ms: batch.deliver_at_ms,
            record: serde_json::to_vec(&ScheduledBatchKey {
                key,
                version: batch.version,
            })
            .unwrap_or_default(),
        });
    }

    fn flush_due(&mut self, now_ms: u64) -> Vec<FlushedRoutineDeliveryBatch> {
        let mut batches = Vec::new();
        for entry in self.timer_wheel.tick(now_ms) {
            let Some(scheduled) = serde_json::from_slice::<ScheduledBatchKey>(&entry.record).ok()
            else {
                continue;
            };
            let is_current = self
                .pending
                .get(&scheduled.key)
                .map(|batch| batch.version == scheduled.version)
                .unwrap_or(false);
            if is_current && let Some(batch) = self.flush_batch(&scheduled.key) {
                batches.push(batch);
            }
        }
        batches
    }

    fn flush_batch(&mut self, key: &str) -> Option<FlushedRoutineDeliveryBatch> {
        let batch = self.pending.remove(key)?;
        Some(FlushedRoutineDeliveryBatch { items: batch.items })
    }
}

impl GitHubCiBatcher {
    fn new(window: Duration) -> Self {
        Self {
            pending: HashMap::new(),
            timer_wheel: TimerWheel::new(now_ms()),
            window,
        }
    }

    fn observe(&mut self, event: IncomingEvent, now_ms: u64) -> Vec<IncomingEvent> {
        let key = ci_batch_key(&event.payload);
        let workflow = event
            .payload
            .get("workflow")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let batch = self
            .pending
            .entry(key.clone())
            .or_insert_with(|| PendingCiBatch {
                repo: event.payload["repo"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_string(),
                number: event.payload.get("number").and_then(Value::as_u64),
                branch: event
                    .payload
                    .get("branch")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                sha: event.payload["sha"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                url: event.payload["url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                channel: event.channel.clone(),
                mention: event.mention.clone(),
                format: event.format.clone(),
                jobs: HashMap::new(),
                expected_jobs: ci_run_job_count(&event.payload),
                run_all_terminal: event
                    .payload
                    .get("run_all_terminal")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                saw_in_progress: false,
                deliver_at_ms: now_ms + self.window.as_millis() as u64,
                version: 0,
            });
        batch.repo = event.payload["repo"]
            .as_str()
            .unwrap_or(&batch.repo)
            .to_string();
        batch.number = event
            .payload
            .get("number")
            .and_then(Value::as_u64)
            .or(batch.number);
        batch.branch = event
            .payload
            .get("branch")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or(batch.branch.clone());
        batch.sha = event.payload["sha"]
            .as_str()
            .unwrap_or(&batch.sha)
            .to_string();
        batch.url = event.payload["url"]
            .as_str()
            .unwrap_or(&batch.url)
            .to_string();
        batch.channel = event.channel.clone().or(batch.channel.clone());
        batch.mention = event.mention.clone().or(batch.mention.clone());
        batch.format = event.format.clone().or(batch.format.clone());
        batch.expected_jobs = batch.expected_jobs.max(ci_run_job_count(&event.payload));
        batch.run_all_terminal = event
            .payload
            .get("run_all_terminal")
            .and_then(Value::as_bool)
            .unwrap_or(batch.run_all_terminal);
        batch.version += 1;
        if event.payload["status"].as_str().unwrap_or("unknown") != "completed" {
            batch.saw_in_progress = true;
        }
        batch.jobs.insert(
            workflow.clone(),
            BatchedCiJob {
                workflow,
                status: event.payload["status"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_string(),
                conclusion: event
                    .payload
                    .get("conclusion")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                url: event.payload["url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            },
        );

        let version = batch.version;
        let deliver_at_ms = batch.deliver_at_ms;
        self.timer_wheel.schedule(DelayedEntry {
            deliver_at_ms,
            record: serde_json::to_vec(&ScheduledBatchKey {
                key: key.clone(),
                version,
            })
            .unwrap_or_default(),
        });

        if batch.saw_in_progress
            && batch.run_all_terminal
            && batch.jobs.len() >= batch.expected_jobs
            && batch.jobs.values().all(is_terminal_job)
        {
            return self.flush_batch(&key).into_iter().collect();
        }

        Vec::new()
    }

    fn flush_due(&mut self, now_ms: u64) -> Vec<IncomingEvent> {
        let mut events = Vec::new();
        for entry in self.timer_wheel.tick(now_ms) {
            let Some(scheduled) = serde_json::from_slice::<ScheduledBatchKey>(&entry.record).ok()
            else {
                continue;
            };
            let is_current = self
                .pending
                .get(&scheduled.key)
                .map(|batch| batch.version == scheduled.version)
                .unwrap_or(false);
            if is_current && let Some(event) = self.flush_batch(&scheduled.key) {
                events.push(event);
            }
        }
        events
    }

    fn flush_batch(&mut self, key: &str) -> Option<IncomingEvent> {
        let batch = self.pending.remove(key)?;
        let mut jobs = batch.jobs.into_values().collect::<Vec<_>>();
        jobs.sort_by(|left, right| left.workflow.cmp(&right.workflow));

        let total_count = batch.expected_jobs.max(jobs.len());
        let passed_count = jobs
            .iter()
            .filter(|job| matches!(job.conclusion.as_deref(), Some("success") | Some("neutral")))
            .count();
        let skipped_count = jobs
            .iter()
            .filter(|job| job.conclusion.as_deref() == Some("skipped"))
            .count();
        let failed_count = jobs.iter().filter(|job| is_failure(job)).count();
        let cancelled_count = jobs
            .iter()
            .filter(|job| job.conclusion.as_deref() == Some("cancelled"))
            .count();
        let kind = if failed_count > 0 {
            "github.ci-failed"
        } else if jobs.iter().all(is_terminal_job) {
            if cancelled_count > 0 && passed_count == 0 && skipped_count == 0 {
                "github.ci-cancelled"
            } else {
                "github.ci-passed"
            }
        } else {
            "github.ci-started"
        };

        let payload = json!({
            "repo": batch.repo,
            "number": batch.number,
            "branch": batch.branch,
            "sha": batch.sha,
            "url": batch.url,
            "batched": true,
            "total_count": total_count,
            "passed_count": passed_count,
            "skipped_count": skipped_count,
            "failed_count": failed_count,
            "cancelled_count": cancelled_count,
            "jobs": jobs,
        });

        Some(IncomingEvent {
            kind: kind.to_string(),
            channel: batch.channel,
            mention: batch.mention,
            format: batch.format,
            template: None,
            payload,
        })
    }
}

fn is_terminal_job(job: &BatchedCiJob) -> bool {
    job.status == "completed"
}

fn is_failure(job: &BatchedCiJob) -> bool {
    matches!(
        job.conclusion.as_deref(),
        Some("failure" | "timed_out" | "startup_failure" | "action_required")
    )
}

fn ci_batch_key(payload: &Value) -> String {
    let repo = payload
        .get("repo")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let number = payload
        .get("number")
        .and_then(Value::as_u64)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "none".into());
    let sha = payload
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let url = payload
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let run_id = extract_run_id(url).unwrap_or_else(|| url.to_string());
    format!("{repo}:{number}:{sha}:{run_id}")
}

fn extract_run_id(url: &str) -> Option<String> {
    url.split("/actions/runs/")
        .nth(1)
        .and_then(|tail| tail.split('/').next())
        .filter(|part| !part.is_empty())
        .map(ToString::to_string)
}

fn ci_run_job_count(payload: &Value) -> usize {
    payload
        .get("run_job_count")
        .and_then(Value::as_u64)
        .map(|count| count as usize)
        .unwrap_or(1)
}

fn should_bypass_routine_batch(event: &IncomingEvent) -> bool {
    let kind = event.canonical_kind();
    kind.ends_with(".failed")
        || kind.ends_with("-failed")
        || kind.ends_with(".blocked")
        || kind.ends_with(".stalled")
        || kind.ends_with(".retry-needed")
        || kind.starts_with("session.")
        || kind == "tmux.stale"
        || kind.starts_with("github.ci-")
        // GJC SDK question/gate notifications (#324) are operator-facing
        // alerts and must never sit in the routine delivery batch window.
        || kind == "workflow.question"
        || kind == "workflow.gate"
}

/// One chunk of a split Discord routine batch.
struct DiscordRoutineChunk {
    content: String,
    event_count: usize,
    chunk_index: usize,
    total_chunks: usize,
    event_kinds: Vec<String>,
}

/// Split rendered routine batch items into one or more ≤2000-scalar Discord
/// messages, preserving event boundaries. No event is silently dropped:
/// items that individually exceed the limit are individually capped.
fn split_discord_routine_chunks(
    rendered: &[(usize, String, String)],
    _first: &QueuedRoutineDelivery,
    _all_kinds: &[&str],
    _total_events: usize,
) -> Vec<DiscordRoutineChunk> {
    use crate::router::cap_to_discord_limit;

    const MAX_SCALARS: usize = 2_000;
    const SEPARATOR: &str = "\n";
    let sep_len = SEPARATOR.chars().count();

    let item_lens: Vec<usize> = rendered.iter().map(|(_, c, _)| c.chars().count()).collect();

    // Greedy forward pass: accumulate items into a chunk until adding the next
    // would exceed the limit, then start a new chunk.
    let mut chunks: Vec<(Vec<usize>, String, Vec<String>)> = Vec::new();
    let mut current_items: Vec<usize> = Vec::new();
    let mut current_len = 0usize;
    let mut current_kinds: Vec<String> = Vec::new();

    for (i, (_, content, kind)) in rendered.iter().enumerate() {
        let item_len = item_lens[i];
        let added_len = if current_items.is_empty() {
            item_len
        } else {
            sep_len + item_len
        };

        if current_len + added_len <= MAX_SCALARS {
            current_items.push(i);
            current_len += added_len;
            current_kinds.push(kind.clone());
        } else if !current_items.is_empty() {
            // Flush current chunk, start new one with this item.
            let joined = current_items
                .iter()
                .map(|&idx| rendered[idx].1.as_str())
                .collect::<Vec<_>>()
                .join(SEPARATOR);
            chunks.push((current_items.clone(), joined, current_kinds.clone()));
            current_items.clear();
            current_kinds.clear();

            // Start new chunk with this item. If it alone exceeds the limit,
            // cap it individually rather than dropping it.
            if item_len <= MAX_SCALARS {
                current_items.push(i);
                current_len = item_len;
                current_kinds.push(kind.clone());
            } else {
                // Individually oversized: cap deterministically, emit as its own chunk.
                let capped = cap_to_discord_limit(content.clone());
                chunks.push((vec![i], capped, vec![kind.clone()]));
                current_len = 0;
            }
        } else {
            // First item already exceeds the limit: cap it individually.
            if item_len <= MAX_SCALARS {
                current_items.push(i);
                current_len = item_len;
                current_kinds.push(kind.clone());
            } else {
                let capped = cap_to_discord_limit(content.clone());
                chunks.push((vec![i], capped, vec![kind.clone()]));
                current_len = 0;
            }
        }
    }

    // Flush remaining items.
    if !current_items.is_empty() {
        let joined = current_items
            .iter()
            .map(|&idx| rendered[idx].1.as_str())
            .collect::<Vec<_>>()
            .join(SEPARATOR);
        chunks.push((current_items, joined, current_kinds));
    }

    let total_chunks = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(idx, (_, content, kinds))| DiscordRoutineChunk {
            content,
            event_count: kinds.len(),
            chunk_index: idx,
            total_chunks,
            event_kinds: kinds,
        })
        .collect()
}

fn routine_batch_key(queued: &QueuedRoutineDelivery) -> String {
    let delivery = &queued.delivery;
    let mention = normalized_delivery_text(delivery.mention.as_deref());
    let template = normalized_delivery_text(delivery.template.as_deref());
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        queued.event.canonical_kind(),
        delivery.sink,
        sink_target_key(&delivery.target),
        delivery.format.as_str(),
        mention,
        template,
        delivery.allow_dynamic_tokens
    )
}

fn normalized_delivery_text(value: Option<&str>) -> String {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| "-".to_string())
}

fn safe_target_for_log(target: &SinkTarget) -> String {
    telemetry::safe_target_id(target)
}

fn sink_target_key(target: &SinkTarget) -> String {
    match target {
        SinkTarget::DiscordChannel(channel) => format!("discord-channel:{channel}"),
        SinkTarget::DiscordThread(thread) => format!("discord-thread:{thread}"),
        SinkTarget::DiscordWebhook(webhook) => format!("discord-webhook:{webhook}"),
        SinkTarget::SlackWebhook(webhook) => format!("slack-webhook:{webhook}"),
        SinkTarget::HttpEndpoint(endpoint) => format!("http-endpoint:{endpoint}"),
        SinkTarget::LocalFile(path) => format!("localfile:{path}"),
    }
}

fn alert_destination_key(delivery: &ResolvedDelivery) -> String {
    let safe_target = telemetry::safe_target_id(&delivery.target);
    // A route index distinguishes two fanout entries that intentionally use
    // the same sink target but different templates/mentions. The target is
    // still redacted before it crosses the durable boundary.
    let key = format!(
        "route:{}:{safe_target}",
        delivery
            .trace
            .matched_route_index
            .map(|index| index.to_string())
            .unwrap_or_else(|| "fallback".to_string())
    );
    if key.len() <= MAX_ALERT_DESTINATION_KEY {
        return key;
    }
    telemetry::stable_correlation_id("gjc.alert.destination", &json!({"key": key}))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::config::{AppConfig, HttpConfig, ProvidersConfig, RouteRule};
    use crate::native_observability::new_shared_native_hook_observability;
    use crate::render::DefaultRenderer;
    use crate::sink::{DiscordSink, HttpSink, SlackSink};
    use tempfile::tempdir;

    fn dummy_queued_delivery() -> QueuedRoutineDelivery {
        QueuedRoutineDelivery {
            event: IncomingEvent {
                kind: "test".into(),
                channel: None,
                mention: None,
                format: None,
                template: None,
                payload: json!({}),
            },
            delivery: ResolvedDelivery {
                sink: "discord".into(),
                target: SinkTarget::DiscordWebhook("test".into()),
                format: crate::events::MessageFormat::Compact,
                mention: None,
                template: None,
                allow_dynamic_tokens: false,
                trace: crate::router::RouteTrace {
                    result: crate::router::RouteTraceResult::Matched,
                    matched_route_index: None,
                    event_pattern: Some("test".into()),
                    filter_keys: vec![],
                    target: "test".into(),
                },
            },
        }
    }

    fn test_dispatcher(rx: mpsc::Receiver<IncomingEvent>, router: Router) -> Dispatcher {
        let mut sinks: HashMap<String, Box<dyn Sink>> = HashMap::new();
        sinks.insert(
            "discord".into(),
            Box::new(DiscordSink::from_config(Arc::new(AppConfig::default())).unwrap()),
        );
        sinks.insert("slack".into(), Box::new(SlackSink::default()));
        Dispatcher::new(
            rx,
            router,
            Box::new(DefaultRenderer),
            sinks,
            Duration::from_secs(30),
            None,
            new_shared_native_hook_observability(),
        )
    }

    fn native_dispatch_event(kind: &str) -> IncomingEvent {
        IncomingEvent {
            kind: kind.into(),
            channel: None,
            mention: None,
            format: None,
            template: None,
            payload: json!({
                "provider": "codex",
                "hook_event_name": "SessionStart",
                "repo_name": "clawhip",
                "repo_path": "/tmp/clawhip",
                "worktree_path": "/tmp/clawhip",
                "session_id": "sess-route"
            }),
        }
    }

    #[test]
    fn dispatcher_log_target_redacts_thread_id() {
        let raw_thread_id = "123456789012345678";
        let safe = safe_target_for_log(&SinkTarget::DiscordThread(raw_thread_id.into()));

        assert!(safe.starts_with("discord:thread:redacted:"));
        assert!(!safe.contains(raw_thread_id));
    }

    fn dispatcher_with_observability(
        config: AppConfig,
        observability: crate::native_observability::SharedNativeHookObservability,
    ) -> Dispatcher {
        let (_tx, rx) = mpsc::channel(1);
        Dispatcher::new(
            rx,
            Router::new(Arc::new(config)),
            Box::new(DefaultRenderer),
            HashMap::new(),
            Duration::from_secs(30),
            None,
            observability,
        )
    }

    #[tokio::test]
    async fn native_route_observability_counts_explicit_route() {
        let observability = new_shared_native_hook_observability();
        let mut config = AppConfig::default();
        config.routes.push(RouteRule {
            event: "session.started".into(),
            channel: Some("ops".into()),
            ..RouteRule::default()
        });
        let mut dispatcher = dispatcher_with_observability(config, observability.clone());

        dispatcher
            .resolve_and_dispatch(native_dispatch_event("session.started"), now_ms())
            .await;

        let snapshot = crate::native_observability::snapshot_shared(&observability);
        assert_eq!(snapshot["totals"]["routed"], json!(1));
        assert_eq!(snapshot["reasons"]["explicit_route"], json!(1));
        assert_eq!(snapshot["recent_groups"][0]["routed"], json!(1));
    }

    #[tokio::test]
    async fn native_route_observability_counts_default_route() {
        let observability = new_shared_native_hook_observability();
        let mut config = AppConfig::default();
        config.defaults.channel = Some("default".into());
        let mut dispatcher = dispatcher_with_observability(config, observability.clone());

        dispatcher
            .resolve_and_dispatch(native_dispatch_event("session.started"), now_ms())
            .await;

        let snapshot = crate::native_observability::snapshot_shared(&observability);
        assert_eq!(snapshot["totals"]["routed"], json!(1));
        assert_eq!(snapshot["reasons"]["default_route"], json!(1));
    }

    #[tokio::test]
    async fn native_route_observability_counts_unresolved_route() {
        let observability = new_shared_native_hook_observability();
        let mut dispatcher =
            dispatcher_with_observability(AppConfig::default(), observability.clone());

        dispatcher
            .resolve_and_dispatch(native_dispatch_event("session.started"), now_ms())
            .await;

        let snapshot = crate::native_observability::snapshot_shared(&observability);
        assert_eq!(snapshot["totals"]["routed"], json!(0));
        assert_eq!(snapshot["totals"]["unresolved"], json!(1));
        assert_eq!(snapshot["reasons"]["unresolved"], json!(1));
    }

    #[tokio::test]
    async fn route_observability_ignores_non_native_events() {
        let observability = new_shared_native_hook_observability();
        let mut config = AppConfig::default();
        config.defaults.channel = Some("default".into());
        let mut dispatcher = dispatcher_with_observability(config, observability.clone());

        dispatcher
            .resolve_and_dispatch(IncomingEvent::custom(None, "hello".into()), now_ms())
            .await;

        let snapshot = crate::native_observability::snapshot_shared(&observability);
        assert_eq!(snapshot["totals"]["routed"], json!(0));
        assert!(snapshot["recent_groups"].as_array().unwrap().is_empty());
    }

    async fn spawn_webhook_collector(
        expected_requests: usize,
    ) -> (
        String,
        tokio::sync::mpsc::Receiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(expected_requests);
        let handle = tokio::spawn(async move {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0_u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                request_tx
                    .send(String::from_utf8_lossy(&buf[..n]).to_string())
                    .await
                    .unwrap();
                // connection: close prevents reqwest's default keep-alive
                // from reusing the TCP stream. The collector calls accept()
                // per request, so pooling the connection causes the 2nd
                // request under load to hit a dead stream and the collector
                // to hang on accept() forever (flake root-cause, see #194).
                stream
                    .write_all(
                        b"HTTP/1.1 204 No Content\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
                    )
                    .await
                    .unwrap();
            }
        });

        (format!("http://{addr}/webhook"), request_rx, handle)
    }

    #[tokio::test]
    async fn dispatcher_stops_cleanly_when_channel_closes() {
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let router = Router::new(Arc::new(AppConfig::default()));
        let mut dispatcher = test_dispatcher(rx, router);

        dispatcher.run().await.unwrap();
    }

    #[tokio::test]
    async fn dispatcher_continues_after_webhook_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{Duration, timeout};

        async fn spawn_webhook(status: &str) -> (String, tokio::task::JoinHandle<String>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let status_line = status.to_string();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0_u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let response = format!("HTTP/1.1 {status_line}\r\ncontent-length: 0\r\n\r\n");
                stream.write_all(response.as_bytes()).await.unwrap();
                req
            });

            (format!("http://{addr}/webhook"), server)
        }

        let (failing_webhook, failing_server) = spawn_webhook("500 Internal Server Error").await;
        let (successful_webhook, successful_server) = spawn_webhook("204 No Content").await;
        let config = AppConfig {
            routes: vec![
                RouteRule {
                    event: "tmux.keyword".into(),
                    sink: "discord".into(),
                    filter: Default::default(),
                    channel: None,
                    thread: None,
                    channel_name: None,
                    webhook: Some(failing_webhook),
                    slack_webhook: None,
                    local_path: None,
                    mention: None,
                    allow_dynamic_tokens: false,
                    format: None,
                    template: Some("first".into()),
                    gajae: None,
                },
                RouteRule {
                    event: "tmux.keyword".into(),
                    sink: "discord".into(),
                    filter: Default::default(),
                    channel: None,
                    thread: None,
                    channel_name: None,
                    webhook: Some(successful_webhook),
                    slack_webhook: None,
                    local_path: None,
                    mention: None,
                    allow_dynamic_tokens: false,
                    format: None,
                    template: Some("second".into()),
                    gajae: None,
                },
            ],
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(1);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router);
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        tx.send(IncomingEvent::tmux_keyword(
            "issue-24".into(),
            "error".into(),
            "boom".into(),
            None,
        ))
        .await
        .unwrap();
        drop(tx);

        task.await.unwrap();
        let failing_request = timeout(Duration::from_secs(2), failing_server)
            .await
            .unwrap()
            .unwrap();
        let successful_request = timeout(Duration::from_secs(2), successful_server)
            .await
            .unwrap()
            .unwrap();
        assert!(failing_request.contains("\"content\":\"first\""));
        assert!(successful_request.contains("\"content\":\"second\""));
    }

    #[tokio::test]
    async fn dispatcher_sends_to_slack_webhook() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{Duration, timeout};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0_u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let response = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
            stream.write_all(response.as_bytes()).await.unwrap();
            req
        });

        let config = AppConfig {
            routes: vec![RouteRule {
                event: "tmux.keyword".into(),
                slack_webhook: Some(format!("http://{addr}/webhook")),
                format: Some(crate::events::MessageFormat::Alert),
                ..RouteRule::default()
            }],
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(1);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router);
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        tx.send(IncomingEvent::tmux_keyword(
            "issue-28".into(),
            "error".into(),
            "boom".into(),
            None,
        ))
        .await
        .unwrap();
        drop(tx);

        task.await.unwrap();
        let request = timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert!(
            request.contains("\"text\":\"🚨 tmux session issue-28 hit keyword 'error': boom\"")
        );
        assert!(request.contains("\"blocks\""));
    }

    #[tokio::test]
    async fn dispatcher_fans_out_to_signed_http_and_discord() {
        use tokio::time::{Duration, timeout};

        let (http_endpoint, mut http_requests, http_server) = spawn_webhook_collector(1).await;
        let (discord_webhook, mut discord_requests, discord_server) =
            spawn_webhook_collector(1).await;
        let config = AppConfig {
            providers: ProvidersConfig {
                http: HttpConfig {
                    endpoint: Some(http_endpoint),
                    hmac_secret_env: Some("HERMES_CLAWHIP_HMAC_SECRET".into()),
                },
                ..ProvidersConfig::default()
            },
            routes: vec![
                RouteRule {
                    event: "tmux.keyword".into(),
                    sink: "http".into(),
                    ..RouteRule::default()
                },
                RouteRule {
                    event: "tmux.keyword".into(),
                    sink: "discord".into(),
                    webhook: Some(discord_webhook),
                    ..RouteRule::default()
                },
            ],
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(1);
        let router = Router::new(Arc::new(config));
        let mut sinks: HashMap<String, Box<dyn Sink>> = HashMap::new();
        sinks.insert(
            "http".into(),
            Box::new(HttpSink::new(b"shared-secret").unwrap()),
        );
        sinks.insert(
            "discord".into(),
            Box::new(DiscordSink::from_config(Arc::new(AppConfig::default())).unwrap()),
        );
        let mut dispatcher = Dispatcher::new(
            rx,
            router,
            Box::new(DefaultRenderer),
            sinks,
            Duration::from_secs(30),
            None,
            new_shared_native_hook_observability(),
        );
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        tx.send(IncomingEvent::tmux_keyword(
            "issue-301".into(),
            "error".into(),
            "boom".into(),
            None,
        ))
        .await
        .unwrap();
        drop(tx);
        task.await.unwrap();

        let http_request = timeout(Duration::from_secs(2), http_requests.recv())
            .await
            .unwrap()
            .unwrap();
        let discord_request = timeout(Duration::from_secs(2), discord_requests.recv())
            .await
            .unwrap()
            .unwrap();
        http_server.await.unwrap();
        discord_server.await.unwrap();

        let lower_http = http_request.to_ascii_lowercase();
        assert!(lower_http.contains("x-hub-signature-256: sha256="));
        assert!(lower_http.contains("x-request-id:"));
        assert!(http_request.contains("\"schema\":\"clawhip.http-event.v1\""));
        assert!(http_request.contains("\"type\":\"tmux.keyword\""));
        assert!(discord_request.contains("\"content\":\"tmux:issue-301 matched 'error' => boom\""));
    }

    #[tokio::test]
    async fn dispatcher_batches_ci_events_into_single_delivery() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{Duration, timeout};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..1 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0_u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                requests.push(String::from_utf8_lossy(&buf[..n]).to_string());
                stream
                    .write_all(b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n")
                    .await
                    .unwrap();
            }
            requests
        });

        let config = AppConfig {
            routes: vec![RouteRule {
                event: "github.ci-*".into(),
                sink: "discord".into(),
                webhook: Some(format!("http://{addr}/webhook")),
                ..RouteRule::default()
            }],
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(4);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router)
            .with_ci_batch_window(Duration::from_millis(20))
            .with_batch_tick(Duration::from_millis(5));
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        for workflow in ["Build", "Test"] {
            let mut event = IncomingEvent::github_ci(
                "github.ci-passed",
                "clawhip".into(),
                Some(85),
                workflow.into(),
                "completed".into(),
                Some("success".into()),
                "abcdef1234567".into(),
                format!("https://github.com/Yeachan-Heo/clawhip/actions/runs/123/jobs/{workflow}"),
                Some("feat/retry".into()),
                None,
            );
            event.payload["run_job_count"] = json!(2);
            event.payload["run_all_terminal"] = json!(true);
            tx.send(event).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        drop(tx);
        task.await.unwrap();

        let requests = timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("2/2 passed"));
        assert!(requests[0].contains("Build, Test"));
    }

    #[tokio::test]
    async fn dispatcher_batches_routine_discord_deliveries_into_single_send() {
        use tokio::time::{Duration, timeout};

        let (webhook, mut requests, server) = spawn_webhook_collector(1).await;
        let config = AppConfig {
            routes: vec![RouteRule {
                event: "tmux.keyword".into(),
                sink: "discord".into(),
                webhook: Some(webhook),
                mention: Some("<@ops>".into()),
                ..RouteRule::default()
            }],
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(4);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router)
            .with_routine_batch_window(Some(Duration::from_millis(20)))
            .with_batch_tick(Duration::from_millis(5));
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        tx.send(IncomingEvent::tmux_keyword(
            "issue-122".into(),
            "error".into(),
            "first".into(),
            None,
        ))
        .await
        .unwrap();
        tx.send(IncomingEvent::tmux_keyword(
            "issue-122".into(),
            "warn".into(),
            "second".into(),
            None,
        ))
        .await
        .unwrap();

        let request = timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        drop(tx);
        task.await.unwrap();
        server.await.unwrap();

        assert!(request.contains("tmux:issue-122 matched 'error' => first"));
        assert!(request.contains("tmux:issue-122 matched 'warn' => second"));
        assert!(!request.contains("<@ops>"));
    }

    #[tokio::test]
    async fn dispatcher_drops_single_routine_delivery_on_shutdown() {
        use tokio::time::{Duration, timeout};

        let (webhook, mut requests, server) = spawn_webhook_collector(1).await;
        let config = AppConfig {
            routes: vec![RouteRule {
                event: "tmux.keyword".into(),
                sink: "discord".into(),
                webhook: Some(webhook),
                mention: Some("<@ops>".into()),
                ..RouteRule::default()
            }],
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(1);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router)
            .with_routine_batch_window(Some(Duration::from_secs(30)))
            .with_batch_tick(Duration::from_millis(5));
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        tx.send(IncomingEvent::tmux_keyword(
            "issue-122".into(),
            "error".into(),
            "only".into(),
            None,
        ))
        .await
        .unwrap();
        drop(tx);

        assert!(
            timeout(Duration::from_millis(250), requests.recv())
                .await
                .is_err(),
            "routine delivery should be dropped on shutdown rather than flushed"
        );
        task.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn dispatcher_sends_bypass_events_immediately_while_routine_delivery_waits() {
        use tokio::time::{Duration, timeout};

        // Regression for #196: the prior version used an 80ms routine batch
        // window and a 30ms negative wait. Under CI load the bypass HTTP
        // delivery could take long enough that the 30ms "no second request"
        // check overlapped the 80ms batch-window expiry, letting the routine
        // event escape the batcher mid-assertion. We now use the same
        // stable pattern as the other batching tests in this file: a 30s
        // batch window so the batcher cannot time out during the test.
        let (webhook, mut requests, server) = spawn_webhook_collector(2).await;
        let config = AppConfig {
            routes: vec![
                RouteRule {
                    event: "tmux.keyword".into(),
                    sink: "discord".into(),
                    webhook: Some(webhook.clone()),
                    ..RouteRule::default()
                },
                RouteRule {
                    event: "agent.failed".into(),
                    sink: "discord".into(),
                    webhook: Some(webhook),
                    ..RouteRule::default()
                },
            ],
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(4);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router)
            .with_routine_batch_window(Some(Duration::from_secs(30)))
            .with_batch_tick(Duration::from_millis(5));
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        tx.send(IncomingEvent::tmux_keyword(
            "issue-122".into(),
            "error".into(),
            "queued".into(),
            None,
        ))
        .await
        .unwrap();
        tx.send(IncomingEvent::agent_failed(
            "codex".into(),
            Some("session-1".into()),
            Some("clawhip".into()),
            Some(3),
            Some("boom".into()),
            "stacktrace".into(),
            None,
            None,
        ))
        .await
        .unwrap();

        // Bypass delivery (agent.failed) must arrive first, even though it
        // was enqueued second — the routine delivery (tmux.keyword) is still
        // held by the 30s batch window.
        let first = timeout(Duration::from_secs(2), requests.recv())
            .await
            .expect("bypass delivery should arrive promptly")
            .expect("webhook collector closed before bypass delivery");
        assert!(first.contains("agent codex"));
        assert!(first.contains("failed"));

        // A short negative wait confirms the routine delivery is still in
        // the batcher rather than already in-flight. With a 30s batch
        // window this is deterministic: the batcher cannot expire during
        // the wait, so any second request would indicate a bypass leak.
        assert!(
            timeout(Duration::from_millis(50), requests.recv())
                .await
                .is_err(),
            "routine delivery escaped batch before shutdown drop"
        );

        // Shutdown (channel close) now drops routine deliveries instead of
        // flushing them, so no second request should arrive.
        drop(tx);
        assert!(
            timeout(Duration::from_millis(250), requests.recv())
                .await
                .is_err(),
            "routine delivery should be dropped on shutdown"
        );
        task.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn dispatcher_keeps_ci_events_off_routine_batcher() {
        use tokio::time::{Duration, timeout};

        let (webhook, mut requests, server) = spawn_webhook_collector(1).await;
        let config = AppConfig {
            routes: vec![RouteRule {
                event: "github.ci-*".into(),
                sink: "discord".into(),
                webhook: Some(webhook),
                ..RouteRule::default()
            }],
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(4);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router)
            .with_ci_batch_window(Duration::from_millis(20))
            .with_routine_batch_window(Some(Duration::from_millis(200)))
            .with_batch_tick(Duration::from_millis(5));
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        for workflow in ["Build", "Test"] {
            let mut event = IncomingEvent::github_ci(
                "github.ci-passed",
                "clawhip".into(),
                Some(122),
                workflow.into(),
                "completed".into(),
                Some("success".into()),
                "abcdef1234567".into(),
                format!("https://github.com/Yeachan-Heo/clawhip/actions/runs/456/jobs/{workflow}"),
                Some("feat/routine-batch".into()),
                None,
            );
            event.payload["run_job_count"] = json!(2);
            event.payload["run_all_terminal"] = json!(true);
            tx.send(event).await.unwrap();
        }

        let request = timeout(Duration::from_millis(250), requests.recv())
            .await
            .unwrap()
            .unwrap();
        drop(tx);
        task.await.unwrap();
        server.await.unwrap();

        assert!(request.contains("2/2 passed"));
    }

    #[tokio::test]
    async fn dispatcher_keeps_distinct_delivery_signatures_in_separate_batches() {
        use tokio::time::{Duration, timeout};

        let (webhook, mut requests, server) = spawn_webhook_collector(2).await;
        let config = AppConfig {
            routes: vec![
                RouteRule {
                    event: "tmux.keyword".into(),
                    sink: "discord".into(),
                    webhook: Some(webhook.clone()),
                    template: Some("first".into()),
                    ..RouteRule::default()
                },
                RouteRule {
                    event: "tmux.keyword".into(),
                    sink: "discord".into(),
                    webhook: Some(webhook),
                    template: Some("second".into()),
                    ..RouteRule::default()
                },
            ],
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(1);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router)
            .with_routine_batch_window(Some(Duration::from_millis(20)))
            .with_batch_tick(Duration::from_millis(5));
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        tx.send(IncomingEvent::tmux_keyword(
            "issue-122".into(),
            "error".into(),
            "boom".into(),
            None,
        ))
        .await
        .unwrap();

        let first = timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        let second = timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        drop(tx);
        task.await.unwrap();
        server.await.unwrap();

        assert!(
            first.contains("\"content\":\"first\"") || second.contains("\"content\":\"first\"")
        );
        assert!(
            first.contains("\"content\":\"second\"") || second.contains("\"content\":\"second\"")
        );
    }

    #[tokio::test]
    async fn dispatcher_keeps_distinct_event_kinds_in_separate_routine_batches() {
        use tokio::time::{Duration, timeout};

        let (webhook, mut requests, server) = spawn_webhook_collector(2).await;
        let config = AppConfig {
            routes: vec![
                RouteRule {
                    event: "tmux.keyword".into(),
                    sink: "discord".into(),
                    webhook: Some(webhook.clone()),
                    ..RouteRule::default()
                },
                RouteRule {
                    event: "git.commit".into(),
                    sink: "discord".into(),
                    webhook: Some(webhook),
                    ..RouteRule::default()
                },
            ],
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(2);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router)
            .with_routine_batch_window(Some(Duration::from_millis(20)))
            .with_batch_tick(Duration::from_millis(5));
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        tx.send(IncomingEvent::tmux_keyword(
            "issue-132".into(),
            "error".into(),
            "boom".into(),
            None,
        ))
        .await
        .unwrap();
        tx.send(IncomingEvent::git_commit(
            "clawhip".into(),
            "main".into(),
            "1234567890abcdef".into(),
            "ship it".into(),
            None,
        ))
        .await
        .unwrap();

        let first = timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        let second = timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        drop(tx);
        task.await.unwrap();
        server.await.unwrap();

        assert!(
            first.contains("tmux:issue-132 matched 'error' => boom")
                || second.contains("tmux:issue-132 matched 'error' => boom")
        );
        assert!(
            first.contains("git:clawhip@main 1234567 ship it")
                || second.contains("git:clawhip@main 1234567 ship it")
        );
        assert!(
            (first.contains("tmux:issue-132 matched 'error' => boom")
                && !first.contains("git:clawhip@main 1234567 ship it"))
                || (second.contains("tmux:issue-132 matched 'error' => boom")
                    && !second.contains("git:clawhip@main 1234567 ship it"))
        );
        assert!(
            (first.contains("git:clawhip@main 1234567 ship it")
                && !first.contains("tmux:issue-132 matched 'error' => boom"))
                || (second.contains("git:clawhip@main 1234567 ship it")
                    && !second.contains("tmux:issue-132 matched 'error' => boom"))
        );
    }

    #[test]
    fn batch_key_prefers_workflow_run_id() {
        let payload = json!({
            "repo": "clawhip",
            "number": 86,
            "sha": "abc",
            "url": "https://github.com/org/repo/actions/runs/123456789/jobs/42"
        });
        assert_eq!(ci_batch_key(&payload), "clawhip:86:abc:123456789");
    }

    #[test]
    fn dispatcher_uses_provided_ci_batch_window() {
        let (_tx, rx) = mpsc::channel(1);
        let router = Router::new(Arc::new(AppConfig::default()));
        let dispatcher = Dispatcher::new(
            rx,
            router,
            Box::new(DefaultRenderer),
            HashMap::new(),
            Duration::from_secs(90),
            None,
            new_shared_native_hook_observability(),
        );

        assert_eq!(dispatcher.ci_batcher.window, Duration::from_secs(90));
    }

    #[test]
    fn batcher_flushes_when_all_jobs_for_run_are_terminal() {
        let mut batcher = GitHubCiBatcher::new(Duration::from_secs(30));

        let mut first = IncomingEvent::github_ci(
            "github.ci-started",
            "clawhip".into(),
            Some(86),
            "Build".into(),
            "in_progress".into(),
            None,
            "abc".into(),
            "https://github.com/org/repo/actions/runs/123/jobs/1".into(),
            Some("feat/batch".into()),
            None,
        );
        first.payload["run_job_count"] = json!(2);
        first.payload["run_all_terminal"] = json!(false);
        assert!(batcher.observe(first, now_ms()).is_empty());

        let mut second = IncomingEvent::github_ci(
            "github.ci-passed",
            "clawhip".into(),
            Some(86),
            "Build".into(),
            "completed".into(),
            Some("success".into()),
            "abc".into(),
            "https://github.com/org/repo/actions/runs/123/jobs/1".into(),
            Some("feat/batch".into()),
            None,
        );
        second.payload["run_job_count"] = json!(2);
        second.payload["run_all_terminal"] = json!(true);
        assert!(batcher.observe(second, now_ms()).is_empty());

        let mut third = IncomingEvent::github_ci(
            "github.ci-failed",
            "clawhip".into(),
            Some(86),
            "Test".into(),
            "completed".into(),
            Some("failure".into()),
            "abc".into(),
            "https://github.com/org/repo/actions/runs/123/jobs/2".into(),
            Some("feat/batch".into()),
            None,
        );
        third.payload["run_job_count"] = json!(2);
        third.payload["run_all_terminal"] = json!(true);
        let flushed = batcher.observe(third, now_ms());
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].canonical_kind(), "github.ci-failed");
        assert_eq!(flushed[0].payload["total_count"], json!(2));
    }

    #[test]
    fn dispatcher_uses_configured_ci_batch_window_from_app_config() {
        let (_tx, rx) = mpsc::channel(1);
        let router = Router::new(Arc::new(AppConfig::default()));
        let mut sinks: HashMap<String, Box<dyn Sink>> = HashMap::new();
        sinks.insert(
            "discord".into(),
            Box::new(DiscordSink::from_config(Arc::new(AppConfig::default())).unwrap()),
        );
        sinks.insert("slack".into(), Box::new(SlackSink::default()));

        let config = AppConfig {
            dispatch: crate::config::DispatchConfig {
                ci_batch_window_secs: 90,
                routine_batch_window_secs: 5,
            },
            ..AppConfig::default()
        };

        let dispatcher = Dispatcher::new(
            rx,
            router,
            Box::new(DefaultRenderer),
            sinks,
            Duration::from_secs(config.dispatch.ci_batch_window_secs),
            config.dispatch.routine_batch_window(),
            new_shared_native_hook_observability(),
        );

        assert_eq!(
            dispatcher.ci_batcher.window,
            Duration::from_secs(config.dispatch.ci_batch_window_secs)
        );
    }
    #[test]
    fn dispatcher_ledger_gate_suppresses_duplicates_and_failures() {
        let (_tx, rx) = mpsc::channel(1);
        let router = Router::new(Arc::new(AppConfig::default()));
        let dir = tempdir().unwrap();
        let ledger_config = crate::config::LedgerConfig {
            enabled: true,
            path: Some(dir.path().to_path_buf()),
            raw_retention_days: 7,
            summary_retention_days: 30,
            compaction_interval_secs: 60,
            max_records: 1,
            max_record_bytes: 4096,
            max_keywords: 8,
            max_keyword_bytes: 32,
            max_query_results: 20,
            max_records_per_compaction: 20,
        };
        let ledger = Arc::new(std::sync::Mutex::new(
            crate::ledger::EventLedger::open(ledger_config, dir.path()).unwrap(),
        ));
        let dispatcher = test_dispatcher(rx, router).with_ledger(ledger.clone());
        let first = IncomingEvent {
            kind: "agent.finished".into(),
            channel: None,
            mention: None,
            format: None,
            template: None,
            payload: json!({"event_id":"one","repo":"owner/repo","summary":"private text"}),
        };
        assert_eq!(
            dispatcher.record_event_result(&first),
            LedgerAcceptance::Accepted
        );
        assert_eq!(
            dispatcher.record_event_result(&first),
            LedgerAcceptance::Duplicate
        );
        let second = IncomingEvent {
            kind: "agent.failed".into(),
            channel: None,
            mention: None,
            format: None,
            template: None,
            payload: json!({"event_id":"two","repo":"owner/repo"}),
        };
        assert_eq!(
            dispatcher.record_event_result(&second),
            LedgerAcceptance::Failed
        );
        assert_eq!(ledger.lock().unwrap().status().records, 1);
        let persisted = std::fs::read_dir(dir.path().join("raw"))
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect::<String>();
        assert!(!persisted.contains("private text"));
    }

    #[tokio::test]
    async fn native_alert_fanout_retries_only_failed_destinations() {
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TestJournal {
            states: Mutex<HashMap<String, AlertDeliveryState>>,
        }

        impl AlertDeliveryJournal for TestJournal {
            fn state(&self, destination: &str) -> Option<AlertDeliveryState> {
                self.states
                    .lock()
                    .expect("journal")
                    .get(destination)
                    .copied()
            }

            fn claim(&self, destination: &str) -> bool {
                let mut states = self.states.lock().expect("journal");
                match states.get(destination) {
                    Some(AlertDeliveryState::Claimed | AlertDeliveryState::Delivered) => true,
                    _ => {
                        states.insert(destination.to_string(), AlertDeliveryState::Claimed);
                        true
                    }
                }
            }

            fn record(&self, destination: &str, delivered: bool) -> bool {
                self.states.lock().expect("journal").insert(
                    destination.to_string(),
                    if delivered {
                        AlertDeliveryState::Delivered
                    } else {
                        AlertDeliveryState::Failed
                    },
                );
                true
            }
        }

        struct TestSink {
            calls: Arc<Mutex<Vec<String>>>,
            failed_once: AtomicUsize,
        }

        #[async_trait]
        impl Sink for TestSink {
            async fn send(&self, target: &SinkTarget, _message: &SinkMessage) -> crate::Result<()> {
                let target = safe_target_for_log(target);
                self.calls.lock().expect("calls").push(target.clone());
                if target.contains("channel:b")
                    && self.failed_once.fetch_add(1, Ordering::SeqCst) == 0
                {
                    return Err("deterministic sink failure".into());
                }
                Ok(())
            }
        }

        let config = AppConfig {
            routes: vec![
                RouteRule {
                    event: "session.failed".into(),
                    sink: "discord".into(),
                    channel: Some("a".into()),
                    ..RouteRule::default()
                },
                RouteRule {
                    event: "session.failed".into(),
                    sink: "discord".into(),
                    channel: Some("b".into()),
                    ..RouteRule::default()
                },
            ],
            ..AppConfig::default()
        };
        let (_tx, rx) = mpsc::channel(1);
        let mut sinks: HashMap<String, Box<dyn Sink>> = HashMap::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        sinks.insert(
            "discord".into(),
            Box::new(TestSink {
                calls: calls.clone(),
                failed_once: AtomicUsize::new(0),
            }),
        );
        let mut dispatcher = Dispatcher::new(
            rx,
            Router::new(Arc::new(config)),
            Box::new(DefaultRenderer),
            sinks,
            Duration::from_secs(30),
            None,
            new_shared_native_hook_observability(),
        );
        let journal = Arc::new(TestJournal {
            states: Mutex::new(HashMap::new()),
        });
        let event = IncomingEvent {
            kind: "session.failed".into(),
            channel: None,
            mention: None,
            format: None,
            template: None,
            payload: json!({"event_id": "fanout-retry", "provider": "codex"}),
        };

        register_alert_delivery_journal(
            event.payload["event_id"].as_str().unwrap(),
            journal.clone(),
        );
        assert!(
            !dispatcher
                .resolve_and_dispatch(event.clone(), now_ms())
                .await
        );
        let first_calls = calls.lock().expect("calls").clone();
        assert_eq!(first_calls.len(), 2);
        assert_eq!(
            journal.state("route:0:discord:channel:a"),
            Some(AlertDeliveryState::Delivered)
        );
        assert_eq!(
            journal.state("route:1:discord:channel:b"),
            Some(AlertDeliveryState::Failed)
        );

        clear_alert_delivery_journal("fanout-retry");
        register_alert_delivery_journal("fanout-retry", journal.clone());
        assert!(dispatcher.resolve_and_dispatch(event, now_ms()).await);
        assert_eq!(calls.lock().expect("calls").len(), 3);
        assert_eq!(
            journal.state("route:0:discord:channel:a"),
            Some(AlertDeliveryState::Delivered)
        );
        assert_eq!(
            journal.state("route:1:discord:channel:b"),
            Some(AlertDeliveryState::Delivered)
        );
        clear_alert_delivery_journal("fanout-retry");
    }

    #[tokio::test]
    async fn same_target_fanout_routes_use_distinct_retry_stable_idempotency_keys() {
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct TestJournal {
            states: Mutex<HashMap<String, AlertDeliveryState>>,
        }

        impl AlertDeliveryJournal for TestJournal {
            fn state(&self, destination: &str) -> Option<AlertDeliveryState> {
                self.states
                    .lock()
                    .expect("journal")
                    .get(destination)
                    .copied()
            }

            fn claim(&self, destination: &str) -> bool {
                let mut states = self.states.lock().expect("journal");
                match states.get(destination) {
                    Some(AlertDeliveryState::Claimed | AlertDeliveryState::Delivered) => true,
                    _ => {
                        states.insert(destination.to_string(), AlertDeliveryState::Claimed);
                        true
                    }
                }
            }

            fn record(&self, destination: &str, delivered: bool) -> bool {
                self.states.lock().expect("journal").insert(
                    destination.to_string(),
                    if delivered {
                        AlertDeliveryState::Delivered
                    } else {
                        AlertDeliveryState::Failed
                    },
                );
                true
            }
        }

        struct FlakyCaptureSink {
            received: Arc<Mutex<Vec<(String, String)>>>,
            fail_second: AtomicBool,
        }

        #[async_trait]
        impl Sink for FlakyCaptureSink {
            async fn send(&self, _target: &SinkTarget, message: &SinkMessage) -> crate::Result<()> {
                let key = message
                    .payload
                    .get("idempotency_key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                self.received
                    .lock()
                    .expect("received")
                    .push((message.content.clone(), key));
                if message.content.contains("<@222>")
                    && self.fail_second.swap(false, Ordering::SeqCst)
                {
                    return Err("deterministic sink failure".into());
                }
                Ok(())
            }
        }

        let config = AppConfig {
            providers: ProvidersConfig {
                http: HttpConfig {
                    endpoint: Some("https://controller.example/events".into()),
                    ..HttpConfig::default()
                },
                ..ProvidersConfig::default()
            },
            routes: vec![
                RouteRule {
                    event: "github.notification".into(),
                    sink: "http".into(),
                    mention: Some("<@111>".into()),
                    ..RouteRule::default()
                },
                RouteRule {
                    event: "github.notification".into(),
                    sink: "http".into(),
                    mention: Some("<@222>".into()),
                    ..RouteRule::default()
                },
            ],
            ..AppConfig::default()
        };
        let (_tx, rx) = mpsc::channel(1);
        let received = Arc::new(Mutex::new(Vec::new()));
        let mut sinks: HashMap<String, Box<dyn Sink>> = HashMap::new();
        sinks.insert(
            "http".into(),
            Box::new(FlakyCaptureSink {
                received: received.clone(),
                fail_second: AtomicBool::new(true),
            }),
        );
        let mut dispatcher = Dispatcher::new(
            rx,
            Router::new(Arc::new(config)),
            Box::new(DefaultRenderer),
            sinks,
            Duration::from_secs(30),
            None,
            new_shared_native_hook_observability(),
        );
        let journal = Arc::new(TestJournal {
            states: Mutex::new(HashMap::new()),
        });
        let event = IncomingEvent {
            kind: "github.notification".into(),
            channel: None,
            mention: None,
            format: None,
            template: None,
            payload: json!({
                "event_id": "same-target-event",
                "idempotency_key": "ghnotif-base-key",
                "repo": "owner/repo",
                "thread_id": "thread-1",
                "reason": "mention",
                "subject_type": "Issue",
                "title": "Demo notification",
                "url": "https://github.com/owner/repo/issues/1",
                "updated_at": "2026-10-15T00:00:00Z"
            }),
        };
        let key_for = |entries: &[(String, String)], mention: &str| {
            entries
                .iter()
                .find(|(content, _)| content.contains(mention))
                .map(|(_, key)| key.clone())
                .expect("matching route delivery")
        };

        register_alert_delivery_journal("same-target-event", journal.clone());
        assert!(
            !dispatcher
                .resolve_and_dispatch(event.clone(), now_ms())
                .await
        );
        let first = received.lock().expect("received").clone();
        assert_eq!(first.len(), 2);
        let first_key = key_for(&first, "<@111>");
        let second_key = key_for(&first, "<@222>");
        assert_ne!(first_key, second_key);
        assert_eq!(
            journal
                .states
                .lock()
                .expect("journal")
                .values()
                .filter(|state| **state == AlertDeliveryState::Delivered)
                .count(),
            1
        );
        assert_eq!(
            journal
                .states
                .lock()
                .expect("journal")
                .values()
                .filter(|state| **state == AlertDeliveryState::Failed)
                .count(),
            1
        );

        clear_alert_delivery_journal("same-target-event");
        register_alert_delivery_journal("same-target-event", journal.clone());
        assert!(dispatcher.resolve_and_dispatch(event, now_ms()).await);
        let all = received.lock().expect("received").clone();
        assert_eq!(all.len(), 3);
        assert_eq!(
            all.iter()
                .filter(|(content, _)| content.contains("<@111>"))
                .count(),
            1
        );
        let retried_second_keys: Vec<String> = all
            .iter()
            .filter(|(content, _)| content.contains("<@222>"))
            .map(|(_, key)| key.clone())
            .collect();
        assert_eq!(
            retried_second_keys,
            vec![second_key.clone(), second_key.clone()]
        );
        assert_eq!(
            all[2].1, second_key,
            "retry must reuse the route-specific key"
        );
        clear_alert_delivery_journal("same-target-event");
    }

    #[tokio::test]
    async fn routine_batch_splits_oversized_discord_into_multiple_messages() {
        use tokio::time::{Duration, timeout};

        // Three ~1000-scalar routine events that combine > 2000 when joined.
        // The Discord webhook should receive multiple ≤2000-scalar messages,
        // preserving all three event identities and order — no silent loss.
        let (webhook, mut requests, server) = spawn_webhook_collector(2).await;
        let config = AppConfig {
            defaults: crate::config::DefaultsConfig {
                channel: None,
                channel_name: None,
                format: crate::events::MessageFormat::Compact,
            },
            routes: vec![RouteRule {
                event: "tmux.keyword".into(),
                sink: "discord".into(),
                webhook: Some(webhook),
                template: None,
                ..RouteRule::default()
            }],
            dispatch: crate::config::DispatchConfig {
                ci_batch_window_secs: 30,
                routine_batch_window_secs: 5,
            },
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(8);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router)
            .with_routine_batch_window(Some(Duration::from_millis(50)))
            .with_batch_tick(Duration::from_millis(5));
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        // Send three events with ~1000-scalar bodies that will combine past 2000.
        for i in 0..3 {
            let event = IncomingEvent {
                kind: "tmux.keyword".into(),
                channel: Some("ops".into()),
                mention: None,
                format: Some(crate::events::MessageFormat::Compact),
                template: None,
                payload: json!({
                    "session": format!("session-{i}"),
                    "keyword": "notice",
                    "line": format!("event-{i} body: {}", "x".repeat(950)),
                }),
            };
            tx.send(event).await.unwrap();
        }

        let mut all_contents = Vec::new();
        for _ in 0..2 {
            let request = timeout(Duration::from_millis(300), requests.recv())
                .await
                .unwrap()
                .unwrap();
            let json_start = request.find("{").unwrap_or(0);
            let json_str = &request[json_start..];
            let parsed: serde_json::Value = serde_json::from_str(json_str).unwrap_or_default();
            let content = parsed["content"].as_str().unwrap_or("").to_string();
            all_contents.push(content);
        }

        drop(tx);
        task.await.unwrap();
        server.await.unwrap();

        // Each chunk must be ≤2000 scalars.
        for (i, content) in all_contents.iter().enumerate() {
            let len = content.chars().count();
            assert!(
                len <= 2000,
                "Discord routine batch chunk {i} is {len} scalars, exceeds 2000"
            );
        }

        // All three event identities must be present across the chunks.
        let combined: String = all_contents.join("\n");
        assert!(combined.contains("event-0"), "event-0 missing from output");
        assert!(combined.contains("event-1"), "event-1 missing from output");
        assert!(combined.contains("event-2"), "event-2 missing from output");

        // Order must be preserved: event-0 appears before event-1 before event-2.
        let pos0 = combined.find("event-0").unwrap();
        let pos1 = combined.find("event-1").unwrap();
        let pos2 = combined.find("event-2").unwrap();
        assert!(pos0 < pos1, "event-0 must precede event-1");
        assert!(pos1 < pos2, "event-1 must precede event-2");
    }

    #[test]
    fn split_discord_routine_chunks_preserves_all_events() {
        let rendered = vec![
            (
                0usize,
                "event-A: ".to_string() + &"x".repeat(990),
                "tmux.keyword".to_string(),
            ),
            (
                1usize,
                "event-B: ".to_string() + &"x".repeat(990),
                "tmux.keyword".to_string(),
            ),
            (
                2usize,
                "event-C: ".to_string() + &"x".repeat(990),
                "tmux.keyword".to_string(),
            ),
        ];

        let chunks = split_discord_routine_chunks(&rendered, &dummy_queued_delivery(), &[], 3);

        assert!(
            chunks.len() >= 2,
            "expected multiple chunks, got {}",
            chunks.len()
        );

        for (i, chunk) in chunks.iter().enumerate() {
            assert!(
                chunk.content.chars().count() <= 2000,
                "chunk {i} exceeds 2000 scalars: {}",
                chunk.content.chars().count()
            );
        }

        let combined: String = chunks
            .iter()
            .map(|c| c.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let pos_a = combined.find("event-A").unwrap();
        let pos_b = combined.find("event-B").unwrap();
        let pos_c = combined.find("event-C").unwrap();
        assert!(pos_a < pos_b && pos_b < pos_c, "order not preserved");

        let total: usize = chunks.iter().map(|c| c.event_count).sum();
        assert_eq!(total, 3, "total events across chunks must be 3");
    }

    #[test]
    fn split_discord_routine_chunks_caps_individually_oversized_event() {
        let rendered = vec![
            (
                0usize,
                "small-event body".to_string(),
                "tmux.keyword".to_string(),
            ),
            (
                1usize,
                "huge-event: ".to_string() + &"x".repeat(2500),
                "tmux.keyword".to_string(),
            ),
            (
                2usize,
                "another-small body".to_string(),
                "tmux.keyword".to_string(),
            ),
        ];

        let chunks = split_discord_routine_chunks(&rendered, &dummy_queued_delivery(), &[], 3);

        for (i, chunk) in chunks.iter().enumerate() {
            assert!(
                chunk.content.chars().count() <= 2000,
                "chunk {i} exceeds 2000 scalars"
            );
        }

        let combined: String = chunks
            .iter()
            .map(|c| c.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(combined.contains("small-event"), "small-event missing");
        assert!(
            combined.contains("huge-event"),
            "huge-event missing (was it dropped?)"
        );
        assert!(combined.contains("another-small"), "another-small missing");

        let total: usize = chunks.iter().map(|c| c.event_count).sum();
        assert_eq!(total, 3, "all 3 events must be represented");
    }

    #[test]
    fn split_discord_routine_chunks_single_small_chunk() {
        let rendered = vec![
            (0usize, "short-a".to_string(), "tmux.keyword".to_string()),
            (1usize, "short-b".to_string(), "tmux.keyword".to_string()),
        ];

        let chunks = split_discord_routine_chunks(&rendered, &dummy_queued_delivery(), &[], 2);
        assert_eq!(chunks.len(), 1, "should be one chunk");
        assert_eq!(chunks[0].event_count, 2);
        assert!(chunks[0].content.contains("short-a"));
        assert!(chunks[0].content.contains("short-b"));
    }

    #[tokio::test]
    async fn routine_batch_slack_path_is_not_discord_capped() {
        // The routine batcher only batches sink=="discord", so Slack items
        // go through send_delivery individually (which caps Discord only).
        // This test verifies a long Slack custom event is not Discord-capped
        // through the render_delivery path.
        use tokio::time::{Duration, timeout};

        let (webhook, mut requests, server) = spawn_webhook_collector(1).await;
        let config = AppConfig {
            defaults: crate::config::DefaultsConfig {
                channel: None,
                channel_name: None,
                format: crate::events::MessageFormat::Compact,
            },
            routes: vec![RouteRule {
                event: "custom".into(),
                sink: "slack".into(),
                slack_webhook: Some(webhook),
                template: None,
                ..RouteRule::default()
            }],
            dispatch: crate::config::DispatchConfig {
                ci_batch_window_secs: 30,
                routine_batch_window_secs: 5,
            },
            ..AppConfig::default()
        };
        let (tx, rx) = mpsc::channel(4);
        let router = Router::new(Arc::new(config));
        let mut dispatcher = test_dispatcher(rx, router)
            .with_routine_batch_window(Some(Duration::from_millis(50)))
            .with_batch_tick(Duration::from_millis(5));
        let task = tokio::spawn(async move { dispatcher.run().await.unwrap() });

        let long_msg = "x".repeat(2500);
        let event = IncomingEvent {
            kind: "custom".into(),
            channel: Some("ops".into()),
            mention: None,
            format: Some(crate::events::MessageFormat::Compact),
            template: None,
            payload: json!({
                "message": long_msg,
            }),
        };
        tx.send(event).await.unwrap();

        let request = timeout(Duration::from_millis(300), requests.recv())
            .await
            .unwrap()
            .unwrap();
        drop(tx);
        task.await.unwrap();
        server.await.unwrap();

        // Slack payload must contain the full long message, not Discord-capped.
        assert!(
            request.contains(&"x".repeat(100)),
            "Slack delivery should not be Discord-capped"
        );
    }
}
