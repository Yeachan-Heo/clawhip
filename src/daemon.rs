use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use std::time::Duration;

use crate::Result;
use crate::VERSION;
use crate::config::{AppConfig, GajaeRouteAction, RouteRule};
use crate::cron::CronSource;
use crate::dispatch::Dispatcher;
use crate::event::compat::from_incoming_event;
use crate::event::{GitHubPRCommentEvent, GitHubPRReviewCommentEvent, GitHubPRReviewEvent};
use crate::events::{IncomingEvent, MessageFormat, normalize_event};
use crate::gajae::{HandlerAction, HandlerLimits, HandlerOutcome};
use crate::gjc_sdk_events::{
    GjcEventBridge, GjcSnapshotIdentity, snapshot_from_response_payload,
    snapshot_from_session_query,
};
use crate::ledger::{EventLedger, LedgerQuery, SharedEventLedger};
use crate::native_hooks::{
    NATIVE_NON_GIT_OUTCOME, NATIVE_NORMALIZATION_OUTCOME_FIELD,
    incoming_event_from_native_hook_json,
};
use crate::native_observability::{
    SharedNativeHookObservability, is_native_hook_event, native_event_telemetry_fields,
    new_shared_native_hook_observability, snapshot_shared, with_native_observability,
};
use crate::render::{DefaultRenderer, Renderer};
use crate::router::Router;

use crate::gjc_lane::{
    GjcControlPlaneAdapter, GjcLaneRegistrationRequest, GjcLaneStore, GjcReconciler,
    SharedGjcLaneStore, SharedGjcReconciler,
};
use crate::gjc_lane::{default_gjc_lane_state_path, health_json as gjc_health_json};
use crate::sink::{DiscordSink, HttpSink, LocalFileSink, Sink, SlackSink};
use crate::source::tmux::{
    AbsentRegistrationCandidate, prune_absent_dynamic_registrations, session_exists,
};
use crate::source::tmux::{
    BoundedCategory, BoundedReason, LaneDeliveryMutation, LaneEvidenceMutation, LaneLaunchState,
    LaneRegistrationInput, LaneRetirementMutation, LaneVerificationMutation, LaneVisibility,
    LaneWorkflow, LaneWorkflowMutation, claim_lane, lane_detail_for_session, list_lane_snapshots,
    record_lane_delivery, record_lane_verification, register_lane_registration,
    retire_lane_if_absent, update_lane_evidence, update_lane_workflow,
};
use crate::source::{
    GitHubNotificationsSource, GitHubSource, GitHubStatusSource, GitMonitorLifecycleCounts,
    GitSource, RegisteredTmuxSession, SharedGitMonitorDiagnostics, SharedTmuxRegistry, Source,
    SubscriptionSnapshot, SubscriptionState, SubscriptionWorker, TmuxSource, WorkspaceSource,
    default_github_ci_baseline_path, default_github_notifications_state_path,
    default_registry_state_path, github_notifications_durability_status,
    inspect_tmux_registry_state, list_active_tmux_registrations, load_tmux_registry_state,
    new_shared_git_monitor_diagnostics, new_shared_github_monitor_auth_status,
    reconcile_restored_tmux_registry, register_runtime_tmux_registration,
    snapshot_git_monitor_diagnostics, snapshot_github_monitor_auth_status,
    tmux_registry_diagnostics,
};
use crate::telemetry;
use crate::update::{self, SharedPendingUpdate};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequestParts, Query, State};

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router as AxumRouter};
use ring::hmac;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::{Mutex, RwLock, mpsc, watch};

const EVENT_QUEUE_CAPACITY: usize = 256;
pub const LOCAL_CONTROL_HEADER: &str = "x-clawhip-local-control";
const LOCAL_CONTROL_HEADER_VALUE: &str = "1";
const LOCAL_CONTROL_REJECTED: &str = "local_control_rejected";

static EVENT_LEDGER: OnceLock<std::sync::Mutex<Option<SharedEventLedger>>> = OnceLock::new();

fn event_ledger_slot() -> &'static std::sync::Mutex<Option<SharedEventLedger>> {
    EVENT_LEDGER.get_or_init(|| std::sync::Mutex::new(None))
}

fn shared_event_ledger() -> Option<SharedEventLedger> {
    event_ledger_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
}

/// Process-wide GJC SDK event bridge (#324): authoritative snapshots pushed by
/// sibling tracks reduce here into lifecycle/question/notification events that
/// flow through the normal accept pipeline (ledger -> router -> sinks).
static GJC_SDK_BRIDGE: OnceLock<std::sync::Mutex<GjcEventBridge>> = OnceLock::new();
static GJC_BRIDGE_INGRESS: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn gjc_bridge_slot() -> &'static std::sync::Mutex<GjcEventBridge> {
    GJC_SDK_BRIDGE.get_or_init(|| std::sync::Mutex::new(GjcEventBridge::new()))
}

fn gjc_bridge_ingress() -> &'static tokio::sync::Mutex<()> {
    GJC_BRIDGE_INGRESS.get_or_init(|| tokio::sync::Mutex::new(()))
}

const STALE_NATIVE_REPLAY_GRACE: Duration = Duration::from_secs(5 * 60);
const STALE_NATIVE_REPLAY_REASON: &str = "stale_replay";
const NATIVE_REPLAY_TIMESTAMP_POINTERS: &[&str] = &[
    "/event_timestamp",
    "/timestamp",
    "/observed_at",
    "/created_at",
    "/event_payload/event_timestamp",
    "/event_payload/timestamp",
];
const EVENT_REPLAY_TIMESTAMP_POINTERS: &[&str] = &[
    "/first_seen_at",
    "/event_timestamp",
    "/timestamp",
    "/observed_at",
    "/created_at",
];

#[derive(Clone)]
struct AppState {
    config: Arc<AppConfig>,
    port: u16,
    tx: mpsc::Sender<IncomingEvent>,
    tmux_registry: SharedTmuxRegistry,
    pending_update: SharedPendingUpdate,
    native_observability: SharedNativeHookObservability,
    cron_state_path: PathBuf,
    discord_watch_lock: Arc<Mutex<()>>,
    github_webhook: Arc<GitHubWebhookState>,
    subscriptions: SharedSubscriptionRegistry,
    git_monitor_diagnostics: SharedGitMonitorDiagnostics,
    gjc: crate::gjc::control::GjcControlPlane,
    gjc_store: Option<SharedGjcLaneStore>,
    gjc_reconciler: Option<SharedGjcReconciler>,
}

type SharedSubscriptionRegistry = Arc<RwLock<BTreeMap<String, SubscriptionEntry>>>;

const GITHUB_DELIVERY_CAPACITY: usize = 1_000;

#[derive(Default)]
struct GitHubWebhookState {
    deliveries: Mutex<GitHubDeliveries>,
    missing_secret_logged: OnceLock<()>,
}

#[derive(Default)]
struct GitHubDeliveries {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl GitHubDeliveries {
    fn record(&mut self, delivery: &str) {
        if self.seen.len() == GITHUB_DELIVERY_CAPACITY
            && let Some(oldest) = self.order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        self.seen.insert(delivery.to_string());
        self.order.push_back(delivery.to_string());
    }
}

struct SubscriptionEntry {
    config: Arc<crate::config::SubscriptionConfig>,
    snapshot: Arc<Mutex<SubscriptionSnapshot>>,
    cancel: watch::Sender<bool>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl AppState {
    fn subscription_registry(&self) -> SharedSubscriptionRegistry {
        self.subscriptions.clone()
    }
}

pub async fn run(
    config: Arc<AppConfig>,
    port_override: Option<u16>,
    cron_state_path: PathBuf,
) -> Result<()> {
    config.validate()?;
    let token_source = config.discord_token_source();
    let build = crate::build_info::stamp();
    println!(
        "clawhip v{} starting (token_source: {token_source})",
        build.describe()
    );
    telemetry::emit(daemon_record(
        telemetry::reason::DAEMON_STARTUP,
        json!({
            "version": VERSION,
            "build": build.payload(),
            "token_source": token_source,
            "http_routes_configured": config.has_http_routes(),
        }),
    ));
    if let Some(env_var) = config.discord_token_env_shadow() {
        let warning = discord_token_shadow_warning(env_var);
        eprintln!("warning: {warning}");
        telemetry::emit(daemon_record(
            telemetry::reason::DISCORD_TOKEN_ENV_SHADOW,
            json!({"env_var": env_var, "token_source": token_source, "warning": warning}),
        ));
    }

    let mut sinks: HashMap<String, Box<dyn Sink>> = HashMap::new();
    sinks.insert(
        "discord".into(),
        Box::new(DiscordSink::from_config(config.clone())?),
    );
    sinks.insert("slack".into(), Box::new(SlackSink::default()));
    sinks.insert("localfile".into(), Box::new(LocalFileSink));
    if config.has_http_routes() {
        sinks.insert(
            "http".into(),
            Box::new(HttpSink::from_config(&config.providers.http)?),
        );
    }
    let renderer: Box<dyn Renderer> = Box::new(DefaultRenderer);
    let router = Router::new(config.clone());
    let tmux_registry: SharedTmuxRegistry = Arc::new(RwLock::new(HashMap::new()));
    let tmux_registry_state_path = default_registry_state_path(&cron_state_path);
    load_tmux_registry_state(&tmux_registry_state_path, &tmux_registry).await;
    // #341: reconcile runtime-gone dynamic registrations out of the restored
    // active set before the daemon serves or polls, so a restart cannot
    // resurrect persisted ghost watches. Reconciled entries leave bounded
    // tombstone evidence in the audit trail beside the registry state.
    if let Err(error) =
        reconcile_restored_tmux_registry(&tmux_registry, &tmux_registry_state_path).await
    {
        eprintln!("clawhip tmux restart reconcile failed: {error}");
    }
    let (tx, rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
    let native_observability = new_shared_native_hook_observability();
    let subscriptions = new_subscription_registry(config.as_ref(), tx.clone()).await;
    let ledger_root = cron_state_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let ledger: SharedEventLedger = Arc::new(std::sync::Mutex::new(EventLedger::open(
        config.ledger.clone(),
        ledger_root,
    )?));
    if let Ok(mut slot) = event_ledger_slot().lock() {
        *slot = Some(ledger.clone());
    }

    let ci_batch_window = config.dispatch.ci_batch_window();
    let routine_batch_window = config.dispatch.routine_batch_window();
    let dispatcher_native_observability = native_observability.clone();
    let dispatcher_ledger = ledger.clone();

    tokio::spawn(async move {
        let mut dispatcher = Dispatcher::new(
            rx,
            router,
            renderer,
            sinks,
            ci_batch_window,
            routine_batch_window,
            dispatcher_native_observability,
        )
        .with_ledger(dispatcher_ledger);

        if let Err(error) = dispatcher.run().await {
            eprintln!("clawhip dispatcher stopped: {error}");
        }
    });
    let git_monitor_diagnostics = new_shared_git_monitor_diagnostics();
    let github_monitor_auth = new_shared_github_monitor_auth_status();
    spawn_source(
        GitSource::new(config.clone(), git_monitor_diagnostics.clone()),
        tx.clone(),
    );
    spawn_source(
        GitHubSource::with_ci_baseline_path_and_auth(
            config.clone(),
            default_github_ci_baseline_path(&cron_state_path),
            github_monitor_auth.clone(),
        ),
        tx.clone(),
    );
    spawn_source(GitHubStatusSource::new(config.clone()), tx.clone());
    spawn_source(
        GitHubNotificationsSource::new(config.clone())
            .with_state_path(default_github_notifications_state_path(&cron_state_path)),
        tx.clone(),
    );
    spawn_source(
        TmuxSource::new(
            config.clone(),
            tmux_registry.clone(),
            tmux_registry_state_path.clone(),
        ),
        tx.clone(),
    );
    spawn_source(WorkspaceSource::new(config.clone()), tx.clone());
    spawn_source(
        CronSource::new(config.clone(), cron_state_path.clone()),
        tx.clone(),
    );

    let pending_update = update::new_shared_pending_update();
    {
        let config = config.clone();
        let tx = tx.clone();
        let pending = pending_update.clone();
        tokio::spawn(async move {
            update::run_checker(config, tx, pending).await;
        });
    }
    {
        // Detect a running binary that no longer matches its source checkout,
        // so a merged-but-undeployed fix reports itself instead of waiting for
        // an operator to compare revisions by hand.
        let config = config.clone();
        let tx = tx.clone();
        let report = crate::deployment::shared_drift_report();
        tokio::spawn(async move {
            crate::deployment::run_checker(config, tx, report).await;
        });
    }
    let gjc_registry = crate::gjc::control::new_shared_command_registry();
    let gjc_control = match std::env::current_dir() {
        Ok(cwd) => Arc::new(crate::gjc::control::GjcControlPlane::for_worktree(
            &cwd,
            gjc_registry.clone(),
        )),
        // Without a resolvable worktree anchor the plane stays explicitly
        // unavailable instead of silently re-scoping the trust boundary.
        Err(_) => Arc::new(crate::gjc::control::GjcControlPlane::unavailable(
            gjc_registry.clone(),
        )),
    };
    if config.gjc.enabled && config.gjc_lanes.enabled {
        let _ = crate::gjc_lane::register_gjc_control_plane(Arc::new(GjcControlPlaneAdapter::new(
            gjc_registry.clone(),
        )));
    }
    let (gjc_store, gjc_reconciler) =
        spawn_gjc_lane_reconciler(config.clone(), cron_state_path.clone(), tx.clone()).await?;

    let app = AxumRouter::new()
        .route("/health", get(health))
        .route("/api/status", get(status))
        .route("/event", post(post_event))
        .route("/api/event", post(post_event))
        .route("/events", post(post_event))
        .route("/native/hook", post(post_native_hook))
        .route("/api/native/hook", post(post_native_hook))
        .route("/api/tmux/register", post(register_tmux))
        .route("/api/tmux", get(list_tmux))
        .route("/github", post(post_github))
        .route("/api/update/status", get(update_status))
        .route("/api/update/approve", post(approve_update))
        .route("/api/update/dismiss", post(dismiss_update))
        .route("/api/lane", get(list_lanes))
        .route("/api/lane/claim", post(claim_lane_handler))
        .route("/api/lane/evidence", post(update_lane_evidence_handler))
        .route("/api/lane/workflow", post(update_lane_workflow_handler))
        .route("/api/lane/detail/{session}", get(lane_detail_handler))
        .route("/api/lane/register", post(register_lane_handler))
        .route(
            "/api/lane/verification",
            post(record_lane_verification_handler),
        )
        .route("/api/lane/delivery", post(record_lane_delivery_handler))
        .route("/api/lane/retire", post(retire_lane_handler))
        .route("/api/subscriptions", get(list_subscriptions))
        .route("/api/subscriptions/{name}", get(subscription_detail))
        .route("/api/ledger/status", get(ledger_status))
        .route("/api/ledger/query", get(ledger_query))
        .route("/api/subscriptions/{name}/start", post(start_subscription))
        .route("/api/subscriptions/{name}/stop", post(stop_subscription));
    // The GJC surface is strictly opt-in: with `[gjc] enabled = false` no
    // /api/gjc route is registered at all, not merely reported disabled.
    let app = if config.gjc.enabled {
        app.route("/api/gjc/health", get(gjc_health_handler))
            .route(
                "/api/gjc/lanes",
                get(list_gjc_lanes_handler).post(register_gjc_lane_handler),
            )
            .route("/api/gjc/lanes/{lane}", get(gjc_lane_detail_handler))
            .route(
                "/api/gjc/lanes/{lane}/retire",
                post(retire_gjc_lane_handler),
            )
            .route("/api/gjc/lane/reconcile", post(reconcile_gjc_lanes_handler))
            .route("/api/gjc/capabilities", get(gjc_capabilities))
            .route("/api/gjc/session/{session}", get(gjc_session_query))
            .route(
                "/api/gjc/session/{session}/turn/{turn}",
                get(gjc_turn_outcome),
            )
            .route("/api/gjc/prompt", post(gjc_prompt))
            .route("/api/gjc/steer", post(gjc_steer))
            .route("/api/gjc/abort-and-prompt", post(gjc_abort_and_prompt))
            .route(
                "/api/gjc/workflow-gate-answer",
                post(gjc_workflow_gate_answer),
            )
            .route("/api/gjc/ask-answer", post(gjc_ask_answer))
            .route("/api/gjc/model-selection", post(gjc_model_selection))
            .route("/api/gjc/command/{key}", get(gjc_command_receipt))
            .route("/api/gjc/bridge", post(post_gjc_bridge))
    } else {
        app
    };
    let port = port_override.unwrap_or(config.daemon.port);

    let app = app.with_state(AppState {
        config: config.clone(),
        port,
        tx,
        tmux_registry,
        pending_update,
        native_observability,
        cron_state_path,
        discord_watch_lock: Arc::new(Mutex::new(())),
        github_webhook: Arc::default(),
        subscriptions: subscriptions.clone(),
        git_monitor_diagnostics,
        gjc: (*gjc_control).clone(),
        gjc_store,
        gjc_reconciler,
    });
    let addr: SocketAddr = format!("{}:{}", config.daemon.bind_host, port).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;
    println!(
        "clawhip daemon v{VERSION} listening on http://{} (token_source: {token_source})",
        local_addr
    );

    telemetry::emit(daemon_record(
        telemetry::reason::DAEMON_LISTENING,
        json!({"version": VERSION, "addr": local_addr.to_string(), "token_source": token_source}),
    ));
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(daemon_shutdown_signal())
    .await?;
    shutdown_subscriptions(&subscriptions).await;
    Ok(())
}

#[derive(Debug, serde::Deserialize)]
struct LedgerQueryParams {
    repo: Option<String>,
    worktree: Option<String>,
    session_id: Option<String>,
    event_type: Option<String>,
    since: Option<i64>,
    until: Option<i64>,
    keywords: Option<String>,
    limit: Option<usize>,
}

async fn ledger_status(_peer: LoopbackLanePeer) -> impl IntoResponse {
    let Some(ledger) = shared_event_ledger() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"ledger_unavailable"})),
        );
    };
    match ledger.lock() {
        Ok(ledger) => (StatusCode::OK, Json(json!(ledger.status()))),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"ledger_unavailable"})),
        ),
    }
}

async fn ledger_query(
    _peer: LoopbackLanePeer,
    Query(params): Query<LedgerQueryParams>,
) -> impl IntoResponse {
    let query = LedgerQuery {
        repo: params.repo,
        worktree: params.worktree,
        session_id: params.session_id,
        event_type: params.event_type,
        since_unix: params.since,
        until_unix: params.until,
        keywords: params
            .keywords
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        limit: params.limit,
    };
    let Some(ledger) = shared_event_ledger() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"ledger_unavailable"})),
        );
    };
    match ledger.lock() {
        Ok(mut ledger) => (
            StatusCode::OK,
            Json(json!({"records": ledger.query(&query)})),
        ),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"ledger_unavailable"})),
        ),
    }
}

/// Open the durable GJC lane store and start the reconciler when enabled.
///
/// The reconciler runs only once a control plane registers through the
/// [`crate::gjc_lane::register_gjc_control_plane`] seam; until then durable
/// ownership, status surfaces, and PR reconciliation stay live while polling
/// stays idle instead of fabricating SDK evidence (transport contract under
/// repair by its own track).
async fn spawn_gjc_lane_reconciler(
    config: Arc<AppConfig>,
    cron_state_path: PathBuf,
    tx: mpsc::Sender<IncomingEvent>,
) -> Result<(Option<SharedGjcLaneStore>, Option<SharedGjcReconciler>)> {
    if !config.gjc_lanes.enabled {
        return Ok((None, None));
    }
    let path = config
        .gjc_lanes
        .state_path
        .clone()
        .unwrap_or_else(|| default_gjc_lane_state_path(&cron_state_path));
    let store = Arc::new(GjcLaneStore::open(&path)?);
    store.note_restart()?;
    println!(
        "clawhip gjc lane reconciliation enabled ({})",
        path.display()
    );
    let Some(plane) = crate::gjc_lane::take_registered_control_plane() else {
        eprintln!("clawhip gjc lanes: control plane not registered yet; reconciliation idle");
        return Ok((Some(store), None));
    };
    let pr_resolver: Option<std::sync::Arc<dyn crate::gjc_lane::GjcLanePrResolver>> =
        crate::gjc_lane::GithubApiPrResolver::from_config(&config.gjc_lanes.pr)?
            .map(|resolver| resolver as _);
    let reconciler = Arc::new(
        GjcReconciler::new(
            plane,
            pr_resolver,
            store.clone(),
            tx,
            config.gjc_lanes.polling_policy(),
        )
        .with_auto_enrollment({
            let mut worktrees = vec![std::env::current_dir().unwrap_or_default()];
            worktrees.extend(config.gjc_lanes.discovery_worktrees.iter().cloned());
            worktrees
        }),
    );
    {
        let runner = reconciler.clone();
        tokio::spawn(async move {
            runner.run().await;
        });
    }
    Ok((Some(store), Some(reconciler)))
}

fn gjc_lanes_disabled() -> (StatusCode, Json<Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"ok": false, "error": "gjc lanes are not enabled"})),
    )
}

fn gjc_lane_error(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    let status = if message.contains("not found") {
        StatusCode::NOT_FOUND
    } else if message.contains("conflict") || message.contains("revision") {
        StatusCode::CONFLICT
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        Json(json!({"ok": false, "error": "gjc lane request rejected"})),
    )
}

#[derive(Debug, serde::Deserialize)]
struct GjcLaneListParams {
    removed: Option<bool>,
}

async fn gjc_health_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let Some(store) = &state.gjc_store else {
        return gjc_lanes_disabled().into_response();
    };
    Json(gjc_health_json(store, state.gjc_reconciler.is_some())).into_response()
}

async fn list_gjc_lanes_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Query(params): Query<GjcLaneListParams>,
) -> impl IntoResponse {
    let Some(store) = &state.gjc_store else {
        return gjc_lanes_disabled().into_response();
    };
    let include_removed = params.removed.unwrap_or(false);
    Json(json!({
        "schema": crate::gjc_lane::GJC_LANE_STATE_SCHEMA,
        "lanes": store.snapshot_watches(include_removed),
    }))
    .into_response()
}

async fn gjc_lane_detail_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    axum::extract::Path(lane_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    let Some(store) = &state.gjc_store else {
        return gjc_lanes_disabled().into_response();
    };
    match store.record(&lane_id) {
        Some(record) => Json(record).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "gjc lane not found"})),
        )
            .into_response(),
    }
}

async fn register_gjc_lane_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Json(request): Json<GjcLaneRegistrationRequest>,
) -> impl IntoResponse {
    let Some(store) = &state.gjc_store else {
        return gjc_lanes_disabled().into_response();
    };
    match store.register_lane(&request, &crate::gjc_lane::now_rfc3339()) {
        Ok(record) => Json(record).into_response(),
        Err(error) if error.to_string().contains("registration conflict") => {
            let Some(record) = store.record_for_session(&request.sdk_session_id) else {
                return gjc_lane_error(error).into_response();
            };
            let same_owner = record.ownership.owner_id == request.owner_id;
            let same_endpoint = request
                .endpoint_generation
                .is_none_or(|generation| record.endpoint_generation == generation);
            let same_worktree = record.worktree == request.worktree;
            let same_pr = record
                .pr
                .as_ref()
                .map(|pr| {
                    request.pr.as_ref().is_some_and(|input| {
                        pr.repo == input.repo
                            && pr.number == input.number
                            && pr.head_sha == input.head_sha.to_ascii_lowercase()
                            && pr.base_branch == input.base_branch
                    })
                })
                .unwrap_or(request.pr.is_none());
            if record.watch_removed_at.is_some() || record.terminal_disposition.is_some() {
                gjc_lane_error("lane registration conflict: session is retired").into_response()
            } else if same_owner && same_endpoint && same_worktree && same_pr {
                Json(record).into_response()
            } else {
                gjc_lane_error(error).into_response()
            }
        }
        Err(error) => gjc_lane_error(error).into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
struct GjcLaneRetireRequest {
    reason: Option<String>,
}

async fn retire_gjc_lane_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    axum::extract::Path(lane_id): axum::extract::Path<String>,
    Json(request): Json<GjcLaneRetireRequest>,
) -> impl IntoResponse {
    let Some(store) = &state.gjc_store else {
        return gjc_lanes_disabled().into_response();
    };
    let Some(record) = store.record(&lane_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "gjc lane not found"})),
        )
            .into_response();
    };
    match store.retire_lane(
        &lane_id,
        record.revision,
        request.reason.as_deref().unwrap_or("manual retirement"),
        &crate::gjc_lane::now_rfc3339(),
    ) {
        Ok(updated) => Json(updated).into_response(),
        Err(error) => gjc_lane_error(error).into_response(),
    }
}

async fn reconcile_gjc_lanes_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let Some(reconciler) = &state.gjc_reconciler else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "gjc reconciler is idle; control plane not registered"})),
        )
            .into_response();
    };
    if params
        .get("force_resume")
        .is_some_and(|value| value == "true")
        && let Some(store) = &state.gjc_store
    {
        store.resume_suspended(&crate::gjc_lane::now_rfc3339());
    }
    match reconciler.poll_once(OffsetDateTime::now_utc()).await {
        Ok(outcome) => Json(json!({"ok": true, "outcome": outcome})).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": "gjc reconcile pass failed"})),
        )
            .into_response(),
    }
}

fn spawn_source<S>(source: S, tx: mpsc::Sender<IncomingEvent>)
where
    S: Source + Send + Sync + 'static,
{
    let source_name = source.name().to_string();
    tokio::spawn(async move {
        println!("clawhip source '{}' starting", source_name);
        telemetry::emit(source_lifecycle_record(
            telemetry::reason::SOURCE_START,
            &source_name,
            None,
        ));
        if let Err(error) = source.run(tx.clone()).await {
            telemetry::emit(source_lifecycle_record(
                telemetry::reason::SOURCE_STOPPED,
                &source_name,
                Some(error.to_string()),
            ));
            eprintln!("clawhip source '{}' stopped: {error}", source_name);
            if let Err(alert_error) = tx
                .send(source_failure_alert_event(&source_name, &error.to_string()))
                .await
            {
                eprintln!(
                    "clawhip source '{}' could not enqueue degraded alert: {alert_error}",
                    source_name
                );
            }
        }
    });
}

fn source_failure_alert_event(source_name: &str, error_message: &str) -> IncomingEvent {
    let mut event = IncomingEvent::custom(
        None,
        format!("clawhip degraded: source '{source_name}' stopped: {error_message}"),
    )
    .with_format(Some(MessageFormat::Alert));

    if let Some(payload) = event.payload.as_object_mut() {
        payload.insert("source_name".to_string(), json!(source_name));
        payload.insert("health_status".to_string(), json!("degraded"));
        payload.insert("error_message".to_string(), json!(error_message));
    }

    event
}

fn daemon_record(reason_code: &str, details: Value) -> serde_json::Map<String, Value> {
    let mut record = telemetry::record(
        telemetry::event_name::DAEMON_PHASE,
        reason_code,
        format!("daemon:{reason_code}"),
    );
    record.insert("details".to_string(), details);
    record
}

fn discord_token_shadow_warning(env_var: &str) -> String {
    format!(
        "Discord token from environment variable {env_var} is overriding the token configured in the config file (token_source: env). Unset {env_var} to use the configured token, or remove the config token to silence this notice."
    )
}

fn source_lifecycle_record(
    reason_code: &str,
    source_name: &str,
    error: Option<String>,
) -> serde_json::Map<String, Value> {
    let event_name = if reason_code == telemetry::reason::SOURCE_STOPPED {
        telemetry::event_name::SOURCE_DEGRADED
    } else {
        telemetry::event_name::SOURCE_INVENTORY
    };
    let mut record = telemetry::record(event_name, reason_code, format!("source:{source_name}"));
    record.insert("source".to_string(), json!(source_name));
    if let Some(error) = error {
        record.insert("error".to_string(), json!(error));
    }
    record
}

fn event_record(
    event_name: &str,
    reason_code: &str,
    event: &IncomingEvent,
    details: Value,
) -> serde_json::Map<String, Value> {
    let mut record = telemetry::record(
        event_name,
        reason_code,
        telemetry::correlation_id_for_event(event),
    );
    record.insert("event_kind".to_string(), json!(event.canonical_kind()));
    record.insert("details".to_string(), details);
    record
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let registered = state.tmux_registry.read().await.len();
    let native_hooks = snapshot_shared(&state.native_observability);
    let registry_state =
        inspect_tmux_registry_state(&default_registry_state_path(&state.cron_state_path)).await;
    let tmux = tmux_registry_diagnostics(&state.tmux_registry, registry_state).await;
    let subscriptions = subscription_snapshots(&state.subscription_registry()).await;
    let git_monitors = snapshot_git_monitor_diagnostics(&state.git_monitor_diagnostics);
    let github_monitor_auth =
        snapshot_github_monitor_auth_status(&new_shared_github_monitor_auth_status());
    let deployment = crate::deployment::shared_drift_report()
        .read()
        .await
        .as_ref()
        .map(crate::deployment::DriftReport::payload);
    let mut payload = health_payload(
        state.config.as_ref(),
        state.port,
        registered,
        native_hooks,
        json!(tmux),
        &subscriptions,
        git_monitors,
    );
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "github_monitor_auth".to_string(),
            json!(github_monitor_auth),
        );
        if state.config.monitors.github_notifications.durable_delivery {
            object.insert(
                "github_notifications".to_string(),
                github_notifications_durability_status(&default_github_notifications_state_path(
                    &state.cron_state_path,
                )),
            );
        }
        if let Some(deployment) = deployment {
            object.insert("deployment".to_string(), deployment);
        }
    }
    Json(payload)
}

fn health_payload(
    config: &AppConfig,
    port: u16,
    registered_tmux_sessions: usize,
    native_hooks: Value,
    mut tmux: Value,
    subscriptions: &[SubscriptionSnapshot],
    git_monitors: GitMonitorLifecycleCounts,
) -> Value {
    if let Some(diagnostics) = tmux.as_object_mut() {
        diagnostics.insert(
            "configured_monitor_count".to_string(),
            json!(config.monitors.tmux.sessions.len()),
        );
        diagnostics.insert(
            "registry_registration_count".to_string(),
            json!(registered_tmux_sessions),
        );
    }
    let subscription_degraded = subscriptions.iter().any(|subscription| {
        subscription.enabled
            && subscription.desired_running
            && subscription.state == SubscriptionState::Exhausted
    });
    let git_degraded = git_monitors.degraded > 0 || git_monitors.quarantined > 0;
    json!({
        "ok": !subscription_degraded && !git_degraded,
        "version": VERSION,
        // Build provenance of the running binary. `version` alone cannot
        // distinguish a freshly deployed daemon from one still running a
        // binary built several merges ago, which is how deployment drift
        // stayed invisible behind a green repository backlog.
        "build": crate::build_info::stamp().payload(),
        "token_source": config.discord_token_source(),
        "token_precedence_warning": config.discord_token_env_shadow().map(discord_token_shadow_warning),
        "github_monitor_auth": {
            "ready": config.monitor_github_token().is_some(),
            "source": if std::env::var("CLAWHIP_GITHUB_TOKEN").ok().is_some_and(|value| !value.trim().is_empty()) { "environment" } else if config.monitors.github_token.as_deref().is_some_and(|value| !value.trim().is_empty()) { "config" } else { "unavailable" },
            "error": if config.monitor_github_token().is_some() { Value::Null } else { json!("GitHub monitor authentication has not been checked") },
        },
        "expected_discord_bot_id": config.expected_discord_bot_id(),
        "webhook_routes_configured": config.has_webhook_routes(),
        "http_routes_configured": config.has_http_routes(),
        "port": port,
        "configured_git_monitors": config.monitors.git.repos.len(),
        "git_monitors": git_monitors,
        "configured_tmux_monitors": config.monitors.tmux.sessions.len(),
        "configured_workspace_monitors": config.monitors.workspace.len(),
        "configured_github_status_monitor": config.monitors.github_status.enabled,
        "configured_github_notifications_monitor": config.monitors.github_notifications.enabled,
        "configured_cron_jobs": config.cron.jobs.len(),
        "registered_tmux_sessions": registered_tmux_sessions,
        "tmux": tmux,
        "native_hooks": native_hooks,
        "subscriptions": {"configured": subscriptions.len(), "degraded": subscription_degraded},
        "gjc": {
            "enabled": config.gjc.enabled,
            "question_subscription": config.subscriptions.iter().any(|subscription| {
                subscription.name == crate::config::GJC_QUESTION_SUBSCRIPTION_NAME
            }),
        },
    })
}

async fn status(State(state): State<AppState>) -> impl IntoResponse {
    health(State(state)).await
}

async fn daemon_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut signal) = signal(SignalKind::terminate()) {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = terminate => {} }
}

async fn new_subscription_registry(
    config: &AppConfig,
    tx: mpsc::Sender<IncomingEvent>,
) -> SharedSubscriptionRegistry {
    let registry = Arc::new(RwLock::new(BTreeMap::new()));
    for subscription in &config.subscriptions {
        let config = Arc::new(subscription.clone());
        let snapshot = Arc::new(Mutex::new(SubscriptionSnapshot::new(&config)));
        let (cancel, receiver) = watch::channel(false);
        let worker = config.enabled.then(|| {
            spawn_subscription_worker(config.clone(), snapshot.clone(), receiver, tx.clone())
        });
        registry.write().await.insert(
            config.name.clone(),
            SubscriptionEntry {
                config,
                snapshot,
                cancel,
                worker,
            },
        );
    }
    registry
}

fn spawn_subscription_worker(
    config: Arc<crate::config::SubscriptionConfig>,
    snapshot: Arc<Mutex<SubscriptionSnapshot>>,
    cancel: watch::Receiver<bool>,
    tx: mpsc::Sender<IncomingEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        {
            let mut status = snapshot.lock().await;
            status.mark_started();
            status.transition(SubscriptionState::Connecting, "connecting");
        }
        let cancellation = cancel.clone();
        let result = SubscriptionWorker {
            config,
            snapshot: snapshot.clone(),
            cancel,
        }
        .run(tx)
        .await;
        let mut status = snapshot.lock().await;
        if result.is_err() {
            if status.state != SubscriptionState::Exhausted {
                status.transition(SubscriptionState::Exhausted, "worker_failed");
            }
        } else if *cancellation.borrow() {
            status.transition(SubscriptionState::Stopped, "cancelled");
        }
    })
}

async fn subscription_snapshots(
    registry: &SharedSubscriptionRegistry,
) -> Vec<SubscriptionSnapshot> {
    let snapshots: Vec<_> = registry
        .read()
        .await
        .values()
        .map(|entry| entry.snapshot.clone())
        .collect();
    let mut values = Vec::with_capacity(snapshots.len());
    for snapshot in snapshots {
        values.push(snapshot.lock().await.clone());
    }
    values
}

fn subscription_error(status: StatusCode, reason: &'static str) -> axum::response::Response {
    (status, Json(json!({"ok": false, "reason": reason}))).into_response()
}

async fn list_subscriptions(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
) -> axum::response::Response {
    Json(json!({"schema": "clawhip.subscriptions.v1", "subscriptions": subscription_snapshots(&state.subscription_registry()).await})).into_response()
}

async fn subscription_detail(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> axum::response::Response {
    let snapshot = state
        .subscription_registry()
        .read()
        .await
        .get(&name)
        .map(|entry| entry.snapshot.clone());
    match snapshot {
        Some(snapshot) => Json(json!({"schema": "clawhip.subscription.v1", "subscription": snapshot.lock().await.clone()})).into_response(),
        None => subscription_error(StatusCode::NOT_FOUND, "unknown_subscription"),
    }
}

async fn start_subscription(
    _control: SubscriptionControlRequest,

    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> axum::response::Response {
    let registry_handle = state.subscription_registry();
    let mut registry = registry_handle.write().await;
    let Some(entry) = registry.get_mut(&name) else {
        return subscription_error(StatusCode::NOT_FOUND, "unknown_subscription");
    };
    if !entry.config.enabled {
        return subscription_error(StatusCode::CONFLICT, "disabled_subscription");
    }
    if entry
        .worker
        .as_ref()
        .is_some_and(|worker| worker.is_finished())
    {
        entry.worker = None;
    }
    if entry.worker.is_some() {
        return Json(json!({"ok": true, "name": name, "reason": "already_running"}))
            .into_response();
    }
    let (cancel, receiver) = watch::channel(false);
    entry.cancel = cancel;
    {
        let mut snapshot = entry.snapshot.lock().await;
        snapshot.desired_running = true;
        snapshot.transition(SubscriptionState::Starting, "start_requested");
    }
    entry.worker = Some(spawn_subscription_worker(
        entry.config.clone(),
        entry.snapshot.clone(),
        receiver,
        state.tx.clone(),
    ));
    Json(json!({"ok": true, "name": name, "reason": "started"})).into_response()
}

async fn stop_subscription_entry(
    registry: &SharedSubscriptionRegistry,
    name: &str,
) -> std::result::Result<&'static str, (StatusCode, &'static str)> {
    let (mut worker, snapshot) = {
        let mut registry = registry.write().await;
        let Some(entry) = registry.get_mut(name) else {
            return Err((StatusCode::NOT_FOUND, "unknown_subscription"));
        };
        if !entry.config.enabled {
            return Err((StatusCode::CONFLICT, "disabled_subscription"));
        }
        let snapshot = entry.snapshot.clone();
        let Some(worker) = entry.worker.take() else {
            let mut status = snapshot.lock().await;
            status.desired_running = false;
            status.transition(SubscriptionState::Stopped, "already_stopped");
            return Ok("already_stopped");
        };
        let _ = entry.cancel.send(true);
        {
            let mut status = snapshot.lock().await;
            status.desired_running = false;
            status.transition(SubscriptionState::Stopping, "stop_requested");
        }
        (worker, snapshot)
    };
    let reason = if tokio::time::timeout(Duration::from_secs(5), &mut worker)
        .await
        .is_ok()
    {
        "stopped"
    } else {
        worker.abort();
        let _ = worker.await;
        "stop_timeout"
    };
    let mut status = snapshot.lock().await;
    status.desired_running = false;
    status.transition(SubscriptionState::Stopped, reason);
    Ok(reason)
}

async fn stop_subscription(
    _control: SubscriptionControlRequest,

    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> axum::response::Response {
    match stop_subscription_entry(&state.subscription_registry(), &name).await {
        Ok(reason) => Json(json!({"ok": true, "name": name, "reason": reason})).into_response(),
        Err((status, reason)) => subscription_error(status, reason),
    }
}
// --- GJC SDK control plane (#323): public-safe, loopback-guarded surface ---

fn gjc_error_response(error: &crate::gjc::model::GjcError) -> axum::response::Response {
    let (status, body) = crate::gjc::api::error_response(error);
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
        Json(body),
    )
        .into_response()
}

/// Resolve the authoritative control plane for an enrolled SDK session.
///
/// The daemon's startup control plane is anchored to its own current working
/// directory, which is not necessarily the worktree owning a requested lane.
/// Public session handlers must first consult the durable lane store, reject
/// sessions that are not enrolled (or whose watch has been retired), then
/// scope transport discovery to the stored worktree. Missing worktree
/// identity is treated as an invisible session rather than falling back to
/// the daemon CWD.
fn gjc_control_for_session(
    state: &AppState,
    session: &crate::gjc::model::SessionId,
) -> crate::gjc::model::GjcResult<crate::gjc::control::GjcControlPlane> {
    gjc_control_for_session_with_policy(state, session, true)
}

fn gjc_read_control_for_session(
    state: &AppState,
    session: &crate::gjc::model::SessionId,
) -> crate::gjc::model::GjcResult<crate::gjc::control::GjcControlPlane> {
    gjc_control_for_session_with_policy(state, session, false)
}

fn gjc_control_for_session_with_policy(
    state: &AppState,
    session: &crate::gjc::model::SessionId,
    reject_terminal: bool,
) -> crate::gjc::model::GjcResult<crate::gjc::control::GjcControlPlane> {
    let not_found = || crate::gjc::model::GjcError::SessionNotFound {
        session_id: session.as_str().to_string(),
    };
    let Some(store) = state.gjc_store.as_ref() else {
        if state.config.gjc_lanes.enabled {
            return Err(not_found());
        }
        // Preserve pre-#349 configurations where [gjc] was enabled without
        // [gjc_lanes]. The lane-scoped store is unavailable there, so the
        // existing daemon-CWD control plane remains the explicit legacy
        // boundary instead of silently disabling established controls.
        return Ok(state.gjc.clone());
    };
    let Some(record) = store.record_for_session(session.as_str()) else {
        return Err(not_found());
    };
    if record.watch_removed_at.is_some()
        || (reject_terminal && record.terminal_disposition.is_some())
    {
        return Err(not_found());
    }
    let Some(worktree) = record
        .worktree
        .as_deref()
        .filter(|path| !path.trim().is_empty())
    else {
        return Err(not_found());
    };
    Ok(state.gjc.scoped_to_worktree(std::path::Path::new(worktree)))
}

async fn gjc_capabilities(
    _control: SubscriptionControlRequest,
    State(state): State<AppState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let caps = if let Some(session) = params.get("session") {
        let session_id = match crate::gjc::model::SessionId::new(session) {
            Ok(session_id) => session_id,
            Err(error) => return gjc_error_response(&error),
        };
        match gjc_control_for_session(&state, &session_id) {
            Ok(control) => control.capabilities_for_session(&session_id).await,
            Err(error) => return gjc_error_response(&error),
        }
    } else {
        state.gjc.capabilities().await
    };
    Json(crate::gjc::api::capabilities_body(&caps)).into_response()
}

async fn gjc_session_query(
    _control: SubscriptionControlRequest,
    State(state): State<AppState>,
    axum::extract::Path(session): axum::extract::Path<String>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let session_id = match crate::gjc::model::SessionId::new(&session) {
        Ok(session) => session,
        Err(error) => return gjc_error_response(&error),
    };
    let sections = match crate::gjc::api::parse_sections(params.get("sections").map(String::as_str))
    {
        Ok(sections) => sections,
        Err(error) => return gjc_error_response(&error),
    };
    let control = match gjc_read_control_for_session(&state, &session_id) {
        Ok(control) => control,
        Err(error) => return gjc_error_response(&error),
    };
    let refs = sections.iter().map(String::as_str).collect::<Vec<_>>();
    // Full-section reads feed the #324 event bridge from the same authoritative
    // evidence they return; partial `sections` reads skip the bridge because a
    // reducer fed partial state could derive wrong transitions.
    if !params.contains_key("sections") {
        match control.query_session(&session_id, &refs).await {
            Ok(query) => {
                if state.gjc_store.is_none() {
                    return Json(crate::gjc::api::session_query_body(&query)).into_response();
                }
                if !feed_gjc_bridge_from_query(&state, &session, &query).await {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"ok": false, "error": "gjc bridge delivery unavailable"})),
                    )
                        .into_response();
                }
                return Json(crate::gjc::api::session_query_body(&query)).into_response();
            }
            Err(error) => return gjc_error_response(&error),
        }
    }
    match crate::gjc::api::run_session_query(
        &control,
        &session,
        params.get("sections").map(String::as_str),
    )
    .await
    {
        Ok(body) => Json(body).into_response(),
        Err(error) => gjc_error_response(&error),
    }
}

/// Reduce one authoritative #323 session query through the #324 event bridge.
/// Only registered lanes feed the bridge: routing identity and the monotonic
/// dedupe revision come from the durable lane store (#325). Emitted events are
/// enqueued through the normal dispatch pipeline (ledger -> router -> sinks).
async fn feed_gjc_bridge_from_query(
    state: &AppState,
    sdk_session_id: &str,
    query: &crate::gjc::model::SessionQuery,
) -> bool {
    let Some(store) = state.gjc_store.as_ref() else {
        return false;
    };
    let lane_id = crate::gjc_lane::gjc_lane_id(sdk_session_id);
    let Some(record) = store.record(&lane_id) else {
        return false;
    };
    let identity = GjcSnapshotIdentity {
        repo_name: record.pr.as_ref().map(|pr| pr.repo.clone()),
        repo_path: record.worktree.clone(),
        worktree_path: record.worktree.clone(),
        branch: record.branch.clone(),
    };
    let _ingress_guard = gjc_bridge_ingress().lock().await;
    let Some(query_revision) = query.revision else {
        return false;
    };
    let (candidate, mut events) = {
        let Ok(bridge) = gjc_bridge_slot().lock() else {
            return false;
        };
        let Some(record) = store.record(&lane_id) else {
            return false;
        };
        if query_revision <= record.sdk_revision {
            return true;
        }
        let snapshot =
            snapshot_from_session_query(sdk_session_id, query_revision, query, &identity);
        let mut candidate = bridge.clone();
        let Ok(outcome) = candidate.observe(&snapshot) else {
            return false;
        };
        (candidate, outcome.events)
    };
    let failure_event = events
        .iter()
        .find(|event| event.kind == "session.failed")
        .cloned();
    let staged_failure = failure_event.is_some();
    if let Some(failure_event) = failure_event.as_ref() {
        let Some(current) = store.record(&lane_id) else {
            return false;
        };
        if store
            .stage_bridge_failure(
                &lane_id,
                current.revision,
                failure_event,
                &crate::gjc_lane::now_rfc3339(),
            )
            .is_err()
        {
            return false;
        }
        events.retain(|event| event.kind != "session.failed");
    }
    for event in &events {
        if enqueue_event(&state.tx, normalize_event(event.clone()))
            .await
            .is_err()
        {
            return false;
        }
    }
    if !staged_failure {
        let Some(current) = store.record(&lane_id) else {
            return false;
        };
        if store
            .set_sdk_revision_if(
                &lane_id,
                current.sdk_revision,
                query_revision,
                &crate::gjc_lane::now_rfc3339(),
            )
            .is_err()
        {
            return false;
        }
    }
    let Ok(mut bridge) = gjc_bridge_slot().lock() else {
        return false;
    };
    *bridge = candidate;
    true
}

async fn gjc_turn_outcome(
    _control: SubscriptionControlRequest,
    State(state): State<AppState>,
    axum::extract::Path((session, turn)): axum::extract::Path<(String, String)>,
) -> axum::response::Response {
    let session = match crate::gjc::model::SessionId::new(session) {
        Ok(session) => session,
        Err(error) => return gjc_error_response(&error),
    };
    if turn.is_empty() || turn.len() > 128 {
        return gjc_error_response(&crate::gjc::model::GjcError::InvalidRequest {
            field: "turn_id",
            reason: "must be 1..=128 bytes".into(),
        });
    }
    let control = match gjc_read_control_for_session(&state, &session) {
        Ok(control) => control,
        Err(error) => return gjc_error_response(&error),
    };
    match control.turn_outcome(&session, &turn).await {
        Ok(outcome) => Json(crate::gjc::api::outcome_body(&outcome)).into_response(),
        Err(error) => gjc_error_response(&error),
    }
}

async fn gjc_prompt(
    _control: SubscriptionControlRequest,
    State(state): State<AppState>,
    Json(dto): Json<crate::gjc::api::PromptDto>,
) -> axum::response::Response {
    match dto.into_request() {
        Ok(request) => {
            let control = match gjc_control_for_session(&state, &request.envelope.session) {
                Ok(control) => control,
                Err(error) => return gjc_error_response(&error),
            };
            match control.prompt(request).await {
                Ok(receipt) => {
                    Json(crate::gjc::api::command_receipt_body(&receipt)).into_response()
                }
                Err(error) => gjc_error_response(&error),
            }
        }
        Err(error) => gjc_error_response(&error),
    }
}

async fn gjc_steer(
    _control: SubscriptionControlRequest,
    State(state): State<AppState>,
    Json(dto): Json<crate::gjc::api::SteerDto>,
) -> axum::response::Response {
    match dto.into_request() {
        Ok(request) => {
            let control = match gjc_control_for_session(&state, &request.envelope.session) {
                Ok(control) => control,
                Err(error) => return gjc_error_response(&error),
            };
            match control.steer(request).await {
                Ok(receipt) => {
                    Json(crate::gjc::api::command_receipt_body(&receipt)).into_response()
                }
                Err(error) => gjc_error_response(&error),
            }
        }
        Err(error) => gjc_error_response(&error),
    }
}

async fn gjc_abort_and_prompt(
    _control: SubscriptionControlRequest,
    State(state): State<AppState>,
    Json(dto): Json<crate::gjc::api::AbortAndPromptDto>,
) -> axum::response::Response {
    match dto.into_request() {
        Ok(request) => {
            let control = match gjc_control_for_session(&state, &request.envelope.session) {
                Ok(control) => control,
                Err(error) => return gjc_error_response(&error),
            };
            match control.abort_and_prompt(request).await {
                Ok(receipt) => {
                    Json(crate::gjc::api::command_receipt_body(&receipt)).into_response()
                }
                Err(error) => gjc_error_response(&error),
            }
        }
        Err(error) => gjc_error_response(&error),
    }
}

async fn gjc_workflow_gate_answer(
    _control: SubscriptionControlRequest,
    State(state): State<AppState>,
    Json(dto): Json<crate::gjc::api::WorkflowGateAnswerDto>,
) -> axum::response::Response {
    match dto.into_request() {
        Ok(request) => {
            let control = match gjc_control_for_session(&state, &request.envelope.session) {
                Ok(control) => control,
                Err(error) => return gjc_error_response(&error),
            };
            match control.answer_workflow_gate(request).await {
                Ok(receipt) => {
                    Json(crate::gjc::api::command_receipt_body(&receipt)).into_response()
                }
                Err(error) => gjc_error_response(&error),
            }
        }
        Err(error) => gjc_error_response(&error),
    }
}

async fn gjc_ask_answer(
    _control: SubscriptionControlRequest,
    State(state): State<AppState>,
    Json(dto): Json<crate::gjc::api::AskAnswerDto>,
) -> axum::response::Response {
    match dto.into_request() {
        Ok(request) => {
            let control = match gjc_control_for_session(&state, &request.envelope.session) {
                Ok(control) => control,
                Err(error) => return gjc_error_response(&error),
            };
            match control.answer_ask(request).await {
                Ok(receipt) => {
                    Json(crate::gjc::api::command_receipt_body(&receipt)).into_response()
                }
                Err(error) => gjc_error_response(&error),
            }
        }
        Err(error) => gjc_error_response(&error),
    }
}

async fn gjc_model_selection(
    _control: SubscriptionControlRequest,
    State(state): State<AppState>,
    Json(dto): Json<crate::gjc::api::ModelSelectionDto>,
) -> axum::response::Response {
    match dto.into_request() {
        Ok(request) => {
            if request.model.is_none() == request.profile.is_none() {
                return gjc_error_response(&crate::gjc::model::GjcError::InvalidRequest {
                    field: "model",
                    reason: "exactly one of model or profile must be provided".into(),
                });
            }
            let control = match gjc_control_for_session(&state, &request.envelope.session) {
                Ok(control) => control,
                Err(error) => return gjc_error_response(&error),
            };
            match control.select_model(request).await {
                Ok(receipt) => {
                    Json(crate::gjc::api::command_receipt_body(&receipt)).into_response()
                }
                Err(error) => gjc_error_response(&error),
            }
        }
        Err(error) => gjc_error_response(&error),
    }
}

async fn gjc_command_receipt(
    _control: SubscriptionControlRequest,
    State(state): State<AppState>,
    axum::extract::Path(key): axum::extract::Path<String>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let Some(session) = params.get("session") else {
        return gjc_error_response(&crate::gjc::model::GjcError::InvalidRequest {
            field: "session",
            reason: "receipt lookup requires a session".into(),
        });
    };
    let key = match crate::gjc::model::IdempotencyKey::new(key) {
        Ok(key) => key,
        Err(error) => return gjc_error_response(&error),
    };
    if let Some(store) = &state.gjc_store
        && store
            .record_for_session(session)
            .is_none_or(|record| record.watch_removed_at.is_some())
    {
        return gjc_error_response(&crate::gjc::model::GjcError::SessionNotFound {
            session_id: session.clone(),
        });
    }
    match state.gjc.command_receipt(&key).await {
        Ok(receipt) => {
            if receipt.session_id != *session {
                return gjc_error_response(&crate::gjc::model::GjcError::InvalidRequest {
                    field: "session",
                    reason: "receipt is bound to another session".into(),
                });
            }
            Json(crate::gjc::api::command_receipt_body(&receipt)).into_response()
        }
        Err(error) => gjc_error_response(&error),
    }
}

async fn shutdown_subscriptions(registry: &SharedSubscriptionRegistry) {
    let workers: Vec<_> = {
        let mut entries = registry.write().await;
        let mut workers = Vec::new();
        for entry in entries.values_mut() {
            let _ = entry.cancel.send(true);
            if let Some(worker) = entry.worker.take() {
                workers.push((worker, entry.snapshot.clone()));
            }
        }
        workers
    };
    for (mut worker, snapshot) in workers {
        {
            let mut snapshot = snapshot.lock().await;
            snapshot.desired_running = false;
            if snapshot.state != SubscriptionState::Exhausted {
                snapshot.transition(SubscriptionState::Stopping, "shutdown_requested");
            }
        }
        if tokio::time::timeout(Duration::from_secs(5), &mut worker)
            .await
            .is_err()
        {
            worker.abort();
            let _ = worker.await;
            let mut snapshot = snapshot.lock().await;
            if snapshot.state != SubscriptionState::Exhausted {
                snapshot.transition(SubscriptionState::Stopped, "shutdown_timeout");
            }
        }
    }
}
async fn post_event(
    State(state): State<AppState>,
    Json(event): Json<IncomingEvent>,
) -> impl IntoResponse {
    let canonical_kind = event.canonical_kind();
    if let Some(defer) = stale_replay_defer(
        canonical_kind,
        &event.payload,
        EVENT_REPLAY_TIMESTAMP_POINTERS,
    ) {
        return stale_replay_defer_response(canonical_kind, &defer);
    }

    accept_event(&state, normalize_event(event)).await
}

async fn post_native_hook(
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let raw_non_git = native_payload_is_non_git(&payload);
    with_native_observability(&state.native_observability, |observability| {
        observability.observe_received_raw(&payload);
    });
    eprintln!(
        "clawhip native hook received: provider={} event={} repo={} session={}",
        raw_native_field(
            &payload,
            &["/provider", "/source/provider", "/context/provider"],
        ),
        raw_native_field(
            &payload,
            &[
                "/event_name",
                "/event",
                "/hook_event_name",
                "/hookEventName",
            ],
        ),
        raw_native_field(
            &payload,
            &[
                "/repo_name",
                "/context/repo_name",
                "/project",
                "/project_name",
            ],
        ),
        raw_native_field(
            &payload,
            &[
                "/session_id",
                "/sessionId",
                "/context/session_id",
                "/event_payload/session_id",
            ],
        ),
    );

    let event = match incoming_event_from_native_hook_json(&payload) {
        Ok(event) => normalize_event(event),
        Err(error) => {
            with_native_observability(&state.native_observability, |observability| {
                observability.observe_dropped_raw(&payload, "normalization_failed");
            });
            eprintln!(
                "clawhip native hook dropped: provider={} event={} reason=normalization_failed error={}",
                raw_native_field(
                    &payload,
                    &["/provider", "/source/provider", "/context/provider"],
                ),
                raw_native_field(
                    &payload,
                    &[
                        "/event_name",
                        "/event",
                        "/hook_event_name",
                        "/hookEventName",
                    ],
                ),
                error
            );
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": error.to_string()})),
            )
                .into_response();
        }
    };

    with_native_observability(&state.native_observability, |observability| {
        observability.observe_normalized(&event);
    });

    if raw_non_git || native_hook_should_drop(&event) {
        telemetry::emit(event_record(
            telemetry::event_name::EVENT_DROPPED,
            telemetry::reason::DROP_NON_GIT_NATIVE_HOOK,
            &event,
            json!({"dropped": true, "source": "native_hook"}),
        ));
        with_native_observability(&state.native_observability, |observability| {
            observability.observe_dropped(&event, NATIVE_NON_GIT_OUTCOME);
        });
        eprintln!(
            "clawhip native hook dropped: {} reason={}",
            native_event_telemetry_fields(&event),
            NATIVE_NON_GIT_OUTCOME
        );
        return (
            StatusCode::ACCEPTED,
            Json(json!({
                "ok": true,
                "type": event.kind,
                "dropped": true,
                "reason": "non_git",
            })),
        )
            .into_response();
    }

    if let Some(defer) = stale_native_replay_defer(&event, &payload) {
        with_native_observability(&state.native_observability, |observability| {
            observability.observe_deferred(&event, defer.reason);
        });
        eprintln!(
            "clawhip native hook deferred: {} reason={} age_secs={}",
            native_event_telemetry_fields(&event),
            defer.reason,
            defer.age.as_secs()
        );
        return stale_replay_defer_response(&event.kind, &defer);
    }

    accept_event(&state, event).await
}

/// Ingress for authoritative GJC SDK state snapshots (#324).
///
/// Push-only: sibling transport/control/reconcile tracks deliver one typed
/// snapshot per observation; the process-wide bridge reduces transitions and
/// the emitted events flow through `accept_event` (ledger, router, sinks).
/// No polling loop or durable lane ownership lives here.
///
/// Fail-closed like the rest of the GJC control plane: the route is absent
/// when `[gjc] enabled = false`, and live ingress requires the local-control
/// header plus a loopback peer/Host/Origin (`SubscriptionControlRequest` and
/// `LoopbackLanePeer`). Unauthenticated or remote snapshot forgery is rejected.
async fn post_gjc_bridge(
    _control: SubscriptionControlRequest,
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> axum::response::Response {
    if !state.config.gjc.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut snapshot = match snapshot_from_response_payload(&payload) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": error})),
            )
                .into_response();
        }
    };
    let session_id = snapshot.session_id.trim().to_string();
    let _ingress_guard = gjc_bridge_ingress().lock().await;
    let mut push_lane_id = None;
    if state.config.gjc_lanes.enabled {
        let Some(store) = &state.gjc_store else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "error": "gjc lane reconciliation is disabled"})),
            )
                .into_response();
        };
        if store.record_for_session(&session_id).is_none_or(|record| {
            record.watch_removed_at.is_some()
                || record.terminal_disposition.is_some()
                || record
                    .worktree
                    .as_deref()
                    .is_none_or(|worktree| worktree.trim().is_empty())
        }) {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "error": "gjc session is not enrolled"})),
            )
                .into_response();
        }
        let record = store
            .record_for_session(&session_id)
            .expect("membership checked");
        push_lane_id = Some(record.lane_id.clone());
        if snapshot.revision <= record.sdk_revision {
            return (
                StatusCode::CONFLICT,
                Json(json!({"ok": false, "error": "stale or non-authoritative bridge revision"})),
            )
                .into_response();
        }
        snapshot.repo_name = record.pr.as_ref().map(|pr| pr.repo.clone());
        snapshot.repo_path = record.worktree.clone();
        snapshot.worktree_path = record.worktree.clone();
        snapshot.branch = record.branch.clone();
    }
    let revision = snapshot.revision;
    let outcome = {
        let Ok(bridge) = gjc_bridge_slot().lock() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "error": "gjc_bridge_unavailable"})),
            )
                .into_response();
        };
        let mut candidate = bridge.clone();
        candidate
            .observe(&snapshot)
            .map(|outcome| (candidate, outcome))
    };
    let (candidate, outcome) = match outcome {
        Ok(result) => result,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": error})),
            )
                .into_response();
        }
    };

    let mut events = outcome.events;
    let failure_event = events
        .iter()
        .find(|event| event.kind == "session.failed")
        .cloned();
    let staged_event = failure_event.as_ref().map(|event| {
        json!({
            "type": event.kind,
            "event_id": event.payload.get("event_id").and_then(Value::as_str).unwrap_or_default(),
            "staged": true,
        })
    });
    let has_failure = staged_event.is_some();
    let staged_failure = if has_failure && let Some(lane_id) = push_lane_id.as_deref() {
        let Some(store) = state.gjc_store.as_ref() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "error": "gjc lane store unavailable"})),
            )
                .into_response();
        };
        let Some(current) = store.record(lane_id) else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "error": "gjc lane record unavailable"})),
            )
                .into_response();
        };
        if store
            .stage_bridge_failure(
                lane_id,
                current.revision,
                failure_event.as_ref().expect("failure event checked"),
                &crate::gjc_lane::now_rfc3339(),
            )
            .is_err()
        {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "error": "gjc failure staging unavailable"})),
            )
                .into_response();
        }
        true
    } else {
        false
    };
    if staged_failure {
        events.retain(|event| event.kind != "session.failed");
    }
    let mut emitted = staged_event.into_iter().collect::<Vec<_>>();
    let mut rejected = Vec::new();
    for event in events {
        let kind = event.kind.clone();
        let event_id = event
            .payload
            .get("event_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let response = accept_event(&state, normalize_event(event)).await;
        if response.status().is_success() {
            emitted.push(json!({"type": kind, "event_id": event_id}));
        } else {
            rejected.push(json!({"type": kind, "event_id": event_id}));
        }
    }
    let mut record = telemetry::record(
        "gjc_bridge_snapshot",
        if rejected.is_empty() {
            "gjc_bridge_accepted"
        } else {
            "gjc_bridge_partial"
        },
        format!("gjc-{session_id}"),
    );
    record.insert(
        "details".to_string(),
        json!({
            "session_id": session_id,
            "revision": revision,
            "emitted": emitted.len(),
            "rejected": rejected.len(),
            "duplicate": outcome.duplicate,
            "stale": outcome.stale,
        }),
    );
    telemetry::emit(record);

    let response_status = if rejected.is_empty() {
        if !staged_failure
            && let Some(lane_id) = push_lane_id.as_deref()
            && let Some(store) = &state.gjc_store
            && let Some(current) = store.record(lane_id)
            && store
                .set_sdk_revision_if(
                    lane_id,
                    current.sdk_revision,
                    revision,
                    &crate::gjc_lane::now_rfc3339(),
                )
                .is_err()
        {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "error": "gjc bridge watermark conflict"})),
            )
                .into_response();
        }
        if let Ok(mut bridge) = gjc_bridge_slot().lock() {
            *bridge = candidate;
        } else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "error": "gjc_bridge_unavailable"})),
            )
                .into_response();
        }
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let totals = gjc_bridge_slot()
        .lock()
        .map(|bridge| bridge.stats())
        .unwrap_or_default();
    (
        response_status,
        Json(json!({
            "ok": rejected.is_empty(),
            "session_id": session_id,
            "revision": revision,
            "duplicate": outcome.duplicate,
            "stale": outcome.stale,
            "emitted": emitted,
            "rejected": rejected,
            "totals": totals,
        })),
    )
        .into_response()
}

fn native_payload_is_non_git(payload: &Value) -> bool {
    payload
        .get(NATIVE_NORMALIZATION_OUTCOME_FIELD)
        .and_then(Value::as_str)
        == Some(NATIVE_NON_GIT_OUTCOME)
        || payload
            .get("event_payload")
            .and_then(|payload| payload.get(NATIVE_NORMALIZATION_OUTCOME_FIELD))
            .and_then(Value::as_str)
            == Some(NATIVE_NON_GIT_OUTCOME)
        || payload
            .get("payload")
            .and_then(|payload| payload.get(NATIVE_NORMALIZATION_OUTCOME_FIELD))
            .and_then(Value::as_str)
            == Some(NATIVE_NON_GIT_OUTCOME)
}

fn raw_native_field(payload: &Value, pointers: &[&str]) -> String {
    pointers
        .iter()
        .find_map(|pointer| payload.pointer(pointer).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

fn native_hook_should_drop(event: &IncomingEvent) -> bool {
    if event
        .payload
        .get(NATIVE_NORMALIZATION_OUTCOME_FIELD)
        .and_then(Value::as_str)
        == Some(NATIVE_NON_GIT_OUTCOME)
    {
        return true;
    }

    event
        .payload
        .get("payload")
        .and_then(|payload| payload.get(NATIVE_NORMALIZATION_OUTCOME_FIELD))
        .and_then(Value::as_str)
        == Some(NATIVE_NON_GIT_OUTCOME)
}

#[derive(Debug, Clone)]
struct NativeReplayDefer {
    reason: &'static str,
    timestamp: String,
    age: Duration,
}

fn stale_native_replay_defer(
    event: &IncomingEvent,
    raw_payload: &Value,
) -> Option<NativeReplayDefer> {
    stale_replay_defer(
        event.canonical_kind(),
        raw_payload,
        NATIVE_REPLAY_TIMESTAMP_POINTERS,
    )
}

fn stale_replay_defer(
    kind: &str,
    raw_payload: &Value,
    timestamp_pointers: &[&str],
) -> Option<NativeReplayDefer> {
    if !is_replay_sensitive_native_kind(kind) {
        return None;
    }

    let timestamp = replay_timestamp(raw_payload, timestamp_pointers)?;
    let observed_at = parse_native_replay_timestamp(&timestamp)?;
    let now = OffsetDateTime::now_utc();
    let age = now - observed_at;
    let age = age.try_into().ok()?;

    (age > STALE_NATIVE_REPLAY_GRACE).then_some(NativeReplayDefer {
        reason: STALE_NATIVE_REPLAY_REASON,
        timestamp,
        age,
    })
}

fn is_replay_sensitive_native_kind(kind: &str) -> bool {
    matches!(
        kind,
        "tool.pre" | "tool.post" | "session.prompt-submitted" | "session.stopped"
    )
}

fn replay_timestamp(raw_payload: &Value, pointers: &[&str]) -> Option<String> {
    pointers
        .iter()
        .find_map(|pointer| timestamp_string(raw_payload.pointer(pointer)))
}

fn stale_replay_defer_response(kind: &str, defer: &NativeReplayDefer) -> axum::response::Response {
    eprintln!(
        "clawhip deferred stale replay: type={} reason={} timestamp={} age_secs={}",
        kind,
        defer.reason,
        defer.timestamp,
        defer.age.as_secs()
    );
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "type": kind,
            "deferred": true,
            "quarantined": true,
            "reason": defer.reason,
            "timestamp": defer.timestamp,
            "age_secs": defer.age.as_secs(),
        })),
    )
        .into_response()
}

fn timestamp_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) => {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn parse_native_replay_timestamp(value: &str) -> Option<OffsetDateTime> {
    if let Ok(parsed) = OffsetDateTime::parse(value, &Rfc3339) {
        return Some(parsed);
    }

    let integer = value.trim().parse::<i64>().ok()?;
    let unix_seconds = if integer.unsigned_abs() >= 10_000_000_000 {
        integer / 1000
    } else {
        integer
    };
    OffsetDateTime::from_unix_timestamp(unix_seconds).ok()
}
async fn accept_event(state: &AppState, event: IncomingEvent) -> axum::response::Response {
    let envelope = match from_incoming_event(&event) {
        Ok(envelope) => envelope,
        Err(error) => {
            if is_native_hook_event(&event) {
                with_native_observability(&state.native_observability, |observability| {
                    observability.observe_dropped(&event, "validation_error");
                });
            }
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": error.to_string()})),
            )
                .into_response();
        }
    };

    if event.canonical_kind() == "discord.message-create" {
        if let Err(error) = handle_discord_watch(state, &event).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": error.to_string()})),
            )
                .into_response();
        }
        return local_only_event_response(&event, &envelope);
    }

    if event.canonical_kind() == "discord-watch.nudge-intent" {
        return local_only_event_response(&event, &envelope);
    }

    if let Some(handler_event) = run_matching_gajae_handler(state, &event).await {
        return enqueue_accepted_event(state, handler_event).await;
    }

    enqueue_accepted_event(state, event).await
}

async fn enqueue_accepted_event(
    state: &AppState,
    event: IncomingEvent,
) -> axum::response::Response {
    let envelope = match from_incoming_event(&event) {
        Ok(envelope) => envelope,
        Err(error) => {
            if is_native_hook_event(&event) {
                with_native_observability(&state.native_observability, |observability| {
                    observability.observe_dropped(&event, "validation_error");
                });
            }
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": error.to_string()})),
            )
                .into_response();
        }
    };

    match enqueue_event(&state.tx, event.clone()).await {
        Ok(()) => {
            expire_terminal_tmux_registration(state, &event).await;
            telemetry::emit(event_record(
                telemetry::event_name::EVENT_ACCEPTED,
                telemetry::reason::ACCEPT_ENQUEUED,
                &event,
                json!({"event_id": envelope.id.to_string()}),
            ));
            (
                StatusCode::ACCEPTED,
                Json(json!({
                    "ok": true,
                    "type": event.kind,
                    "event_id": envelope.id.to_string(),
                })),
            )
                .into_response()
        }
        Err(error) => {
            if is_native_hook_event(&event) {
                with_native_observability(&state.native_observability, |observability| {
                    observability.observe_dropped(&event, "queue_unavailable");
                });
            }
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "error": error.to_string()})),
            )
                .into_response()
        }
    }
}

fn local_only_event_response(
    event: &IncomingEvent,
    envelope: &crate::event::EventEnvelope,
) -> axum::response::Response {
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "type": event.kind,
            "event_id": envelope.id.to_string(),
            "local_only": true,
        })),
    )
        .into_response()
}

async fn run_matching_gajae_handler(
    state: &AppState,
    event: &IncomingEvent,
) -> Option<IncomingEvent> {
    if !state.config.gajae.handlers_enabled {
        return None;
    }
    if event.canonical_kind().starts_with("gajae.handler.") {
        return None;
    }

    let route = matching_gajae_route(&state.config, event)?;
    let action = handler_action(route.gajae.as_ref()?);
    let event_json = handler_event_json(event);
    let limits = HandlerLimits {
        timeout: Duration::from_millis(state.config.gajae.handler_timeout_ms),
        max_output_bytes: state.config.gajae.handler_max_output_bytes,
    };

    let outcome = match crate::gajae::run_handler(&action, &event_json, limits).await {
        Ok(outcome) => outcome,
        Err(error) => HandlerOutcome::Failed {
            code: None,
            stdout: String::new(),
            stderr: bounded_handler_text(&error.to_string()),
        },
    };

    Some(handler_outcome_event(event, &action, outcome))
}

fn matching_gajae_route<'a>(config: &'a AppConfig, event: &IncomingEvent) -> Option<&'a RouteRule> {
    let context = event.template_context();
    config
        .routes
        .iter()
        .filter(|route| route.gajae.is_some())
        .filter(|route| route_matches_event(route, event.canonical_kind(), &context))
        .max_by_key(|route| route_specificity(route, &context))
}

fn route_matches_event(
    route: &RouteRule,
    canonical_kind: &str,
    context: &std::collections::BTreeMap<String, String>,
) -> bool {
    route_event_candidates(canonical_kind)
        .iter()
        .any(|candidate| crate::router::glob_match(&route.event, candidate))
        && route.filter.iter().all(|(key, expected)| {
            context
                .get(key)
                .map(|actual| crate::router::glob_match(expected, actual))
                .unwrap_or(false)
        })
}

fn route_event_candidates(canonical_kind: &str) -> [&str; 2] {
    let suffix = canonical_kind
        .split_once('.')
        .map(|(_, suffix)| suffix)
        .unwrap_or(canonical_kind);
    [canonical_kind, suffix]
}

fn route_specificity(
    route: &RouteRule,
    context: &std::collections::BTreeMap<String, String>,
) -> usize {
    let path_rank = if route.filter.contains_key("worktree_path")
        && context
            .get("worktree_path")
            .is_some_and(|value| !value.trim().is_empty())
    {
        3
    } else if route.filter.contains_key("repo_path")
        && context
            .get("repo_path")
            .is_some_and(|value| !value.trim().is_empty())
    {
        2
    } else if route.filter.contains_key("repo_name")
        && context
            .get("repo_name")
            .is_some_and(|value| !value.trim().is_empty())
    {
        1
    } else {
        0
    };

    (path_rank * 100) + route.filter.len()
}

fn handler_action(config: &GajaeRouteAction) -> HandlerAction {
    HandlerAction {
        subcommand: config.subcommand.clone(),
        args: config.args.clone(),
        requires_approval: config.requires_approval,
    }
}

fn handler_event_json(event: &IncomingEvent) -> Value {
    json!({
        "type": event.canonical_kind(),
        "payload": event.payload,
        "channel": event.channel,
        "mention": event.mention,
        "format": event.format.as_ref().map(|format| format.as_str()),
        "template": event.template,
    })
}

fn handler_outcome_event(
    source: &IncomingEvent,
    action: &HandlerAction,
    outcome: HandlerOutcome,
) -> IncomingEvent {
    let (kind, payload) = match outcome {
        HandlerOutcome::Completed(output) => (
            "gajae.handler.completed",
            json!({
                "source_event": source.canonical_kind(),
                "subcommand": action.subcommand,
                "output": output,
            }),
        ),
        HandlerOutcome::ApprovalRequired(output) => (
            "gajae.handler.approval-required",
            json!({
                "source_event": source.canonical_kind(),
                "subcommand": action.subcommand,
                "output": output,
                "approval_required": true,
            }),
        ),
        HandlerOutcome::Failed {
            code,
            stdout,
            stderr,
        } => (
            "gajae.handler.failed",
            json!({
                "source_event": source.canonical_kind(),
                "subcommand": action.subcommand,
                "exit_code": code,
                "stdout": bounded_handler_text(&stdout),
                "stderr": bounded_handler_text(&stderr),
            }),
        ),
        HandlerOutcome::TimedOut => (
            "gajae.handler.timeout",
            json!({
                "source_event": source.canonical_kind(),
                "subcommand": action.subcommand,
                "timeout": true,
            }),
        ),
    };

    IncomingEvent {
        kind: kind.to_string(),
        channel: source.channel.clone(),
        mention: None,
        format: Some(MessageFormat::Compact),
        template: None,
        payload,
    }
}

fn bounded_handler_text(value: &str) -> String {
    value.chars().take(512).collect()
}

async fn handle_discord_watch(state: &AppState, event: &IncomingEvent) -> Result<()> {
    let now_ms = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
    let _guard = state.discord_watch_lock.lock().await;
    crate::discord_watch::handle_local_intent_event(
        &state.config.discord_watch,
        &state.cron_state_path,
        event,
        now_ms as i64,
    )?;
    Ok(())
}

async fn expire_terminal_tmux_registration(state: &AppState, event: &IncomingEvent) {
    if !is_terminal_session_event(event.canonical_kind()) {
        return;
    }

    let candidate_sessions = terminal_session_candidates(&event.payload);
    if candidate_sessions.is_empty() {
        return;
    }

    let observed_candidates = {
        let snapshot = state.tmux_registry.read().await;
        candidate_sessions
            .iter()
            .filter_map(|session| {
                snapshot
                    .get(session)
                    .filter(|registration| {
                        registration.lane.is_none()
                            && registration.parent_process.is_none()
                            && !registration.active_wrapper_monitor
                    })
                    .map(|registration| AbsentRegistrationCandidate {
                        session: session.clone(),
                        registration_generation: registration.registration_generation,
                    })
            })
            .collect::<Vec<_>>()
    };
    let mut absent_candidates = Vec::new();
    for candidate in observed_candidates {
        match session_exists(&candidate.session).await {
            Ok(false) => absent_candidates.push(candidate),
            Ok(true) => {}
            Err(error) => {
                eprintln!(
                    "clawhip tmux terminal expiry liveness probe failed for {}: {error}",
                    candidate.session
                );
                return;
            }
        }
    }
    if absent_candidates.is_empty() {
        return;
    }

    let registry_state_path = default_registry_state_path(&state.cron_state_path);
    match prune_absent_dynamic_registrations(
        &state.tmux_registry,
        &registry_state_path,
        &absent_candidates,
    )
    .await
    {
        Ok(removed) => {
            if removed > 0 {
                telemetry::emit(tmux_terminal_expiry_record(removed));
            }
        }

        Err(error) => {
            eprintln!("clawhip tmux registry expiry save failed: {error}");
        }
    }
}

fn is_terminal_session_event(kind: &str) -> bool {
    matches!(
        kind,
        "session.finished" | "session.stopped" | "session.pr-created"
    )
}

fn tmux_terminal_expiry_record(removed_count: usize) -> serde_json::Map<String, Value> {
    let mut record = telemetry::record(
        telemetry::event_name::SOURCE_INVENTORY,
        "terminal_session_expired",
        "source:tmux:terminal",
    );
    record.insert("source".to_string(), json!("tmux"));
    record.insert("removed_count".to_string(), json!(removed_count));
    record
}

fn terminal_session_candidates(payload: &Value) -> Vec<String> {
    let mut candidates = Vec::new();
    for key in ["session", "session_name", "session_id", "agent_name"] {
        if let Some(value) = payload.get(key).and_then(Value::as_str) {
            let value = value.trim();
            if !value.is_empty() && !candidates.iter().any(|candidate| candidate == value) {
                candidates.push(value.to_string());
            }
        }
    }
    candidates
}

async fn register_tmux(
    State(state): State<AppState>,
    Json(registration): Json<RegisteredTmuxSession>,
) -> impl IntoResponse {
    let session = registration.session.clone();
    let registry_state_path = default_registry_state_path(&state.cron_state_path);
    match register_runtime_tmux_registration(
        &state.tmux_registry,
        &registry_state_path,
        registration,
    )
    .await
    {
        Ok(_) => (
            StatusCode::ACCEPTED,
            Json(json!({"ok": true, "session": session})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": error.to_string()})),
        )
            .into_response(),
    }
}

async fn list_tmux(State(state): State<AppState>) -> impl IntoResponse {
    match list_active_tmux_registrations(
        state.config.as_ref(),
        &state.tmux_registry,
        &default_registry_state_path(&state.cron_state_path),
    )
    .await
    {
        Ok(registrations) => (StatusCode::OK, Json(json!(registrations))).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": error.to_string()})),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct LaneClaimDto {
    session: String,
    generation_id: String,
    executor_id: String,
    expected_revision: u64,
}
#[derive(serde::Deserialize)]
struct LaneEvidenceDto {
    session: String,
    generation_id: String,
    launch_operation_id: String,
    expected_revision: u64,
    launch_state: LaneLaunchState,
    #[serde(default)]
    failure_category: Option<String>,
    executor_id: String,
    worker_effect_kind: crate::source::tmux::WorkerEffectKind,
}
#[derive(serde::Deserialize)]
struct LaneWorkflowDto {
    session: String,
    expected_revision: u64,
    workflow: LaneWorkflow,
    #[serde(default)]
    quiesced: bool,
    generation_id: String,
}

fn local_control_error() -> (StatusCode, Json<Value>) {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"ok": false, "reason": LOCAL_CONTROL_REJECTED})),
    )
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>().is_ok_and(|ip| {
        ip.is_loopback()
            || matches!(ip, std::net::IpAddr::V6(ip) if ip.to_ipv4().is_some_and(|ip| ip.is_loopback()))
    })
}

fn request_host_is_loopback(headers: &HeaderMap) -> bool {
    let Some(host) = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    reqwest::Url::parse(&format!("http://{host}"))
        .ok()
        .and_then(|url| url.host_str().map(is_loopback_host))
        .unwrap_or(false)
}

fn origin_is_loopback(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(axum::http::header::ORIGIN) else {
        return true;
    };
    origin
        .to_str()
        .ok()
        .and_then(|origin| reqwest::Url::parse(origin).ok())
        .and_then(|url| url.host_str().map(is_loopback_host))
        .unwrap_or(false)
}

#[derive(Debug)]
struct SubscriptionControlRequest;

impl<S: Send + Sync> FromRequestParts<S> for SubscriptionControlRequest {
    type Rejection = (StatusCode, Json<Value>);

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        let peer_is_loopback = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .is_some_and(|peer| {
                peer.0.ip().is_loopback()
                    || matches!(peer.0.ip(), std::net::IpAddr::V6(ip) if ip.to_ipv4().is_some_and(|ip| ip.is_loopback()))
            });
        let has_control_header = parts
            .headers
            .get(LOCAL_CONTROL_HEADER)
            .is_some_and(|value| value.as_bytes() == LOCAL_CONTROL_HEADER_VALUE.as_bytes());
        if peer_is_loopback
            && has_control_header
            && request_host_is_loopback(&parts.headers)
            && origin_is_loopback(&parts.headers)
        {
            Ok(Self)
        } else {
            Err(local_control_error())
        }
    }
}

struct LoopbackLanePeer;
impl<S: Send + Sync> FromRequestParts<S> for LoopbackLanePeer {
    type Rejection = (StatusCode, Json<Value>);
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        if parts.uri.path().starts_with("/api/gjc/") {
            return SubscriptionControlRequest::from_request_parts(parts, _state)
                .await
                .map(|_| Self);
        }
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|peer| peer.0);
        if peer.is_some_and(|peer| {
            peer.ip().is_loopback() || peer.ip().to_string().starts_with("::ffff:127.")
        }) {
            Ok(Self)
        } else {
            Err((
                StatusCode::FORBIDDEN,
                Json(json!({"ok": false, "error": "lane endpoints require a loopback peer"})),
            ))
        }
    }
}
fn lane_error(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if message == "lane runtime remains active" {
        return (
            StatusCode::CONFLICT,
            Json(
                json!({"ok": false, "error_code": "runtime-active", "error": "lane runtime remains active; quiesce it before retirement"}),
            ),
        );
    }
    let status = if message.contains("not found") {
        StatusCode::NOT_FOUND
    } else if message.contains("conflict")
        || message.contains("revision")
        || message.contains("transition")
        || message.contains("retained")
        || message.contains("active")
    {
        StatusCode::CONFLICT
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        Json(json!({"ok": false, "error": "lane request rejected"})),
    )
}

async fn list_lanes(_peer: LoopbackLanePeer, State(state): State<AppState>) -> impl IntoResponse {
    Json(list_lane_snapshots(&state.tmux_registry, None).await).into_response()
}
async fn claim_lane_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Json(request): Json<LaneClaimDto>,
) -> impl IntoResponse {
    let path = default_registry_state_path(&state.cron_state_path);
    match claim_lane(
        &state.tmux_registry,
        &path,
        &request.session,
        &request.generation_id,
        &request.executor_id,
        request.expected_revision,
    )
    .await
    {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => lane_error(error).into_response(),
    }
}
async fn update_lane_evidence_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Json(request): Json<LaneEvidenceDto>,
) -> impl IntoResponse {
    let path = default_registry_state_path(&state.cron_state_path);
    match update_lane_evidence(
        &state.tmux_registry,
        &path,
        LaneEvidenceMutation {
            session: request.session,
            expected_revision: request.expected_revision,
            generation_id: request.generation_id,
            launch_operation_id: request.launch_operation_id,
            launch_state: request.launch_state,
            executor_id: request.executor_id,
            worker_effect_kind: request.worker_effect_kind,
            failure_category: request.failure_category.map(BoundedCategory::new),
        },
    )
    .await
    {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => lane_error(error).into_response(),
    }
}
async fn update_lane_workflow_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Json(request): Json<LaneWorkflowDto>,
) -> impl IntoResponse {
    let path = default_registry_state_path(&state.cron_state_path);
    match update_lane_workflow(
        &state.tmux_registry,
        &path,
        LaneWorkflowMutation {
            session: request.session,
            generation_id: request.generation_id,
            expected_revision: request.expected_revision,
            workflow: request.workflow,
            quiesced: request.quiesced,
        },
    )
    .await
    {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => lane_error(error).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct LaneVerificationDto {
    session: String,
    expected_revision: u64,
    checked_at: String,
    outcome: String,
    #[serde(default)]
    reason: Option<String>,
    visibility: LaneVisibility,
    generation_id: String,
}
#[derive(serde::Deserialize)]
struct LaneDeliveryDto {
    session: String,
    expected_revision: u64,
    #[serde(default)]
    workflow: Option<LaneWorkflow>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    delivered_at: Option<String>,
    visibility: LaneVisibility,
    #[serde(default)]
    error_category: Option<String>,
    #[serde(default)]
    disposition: Option<String>,
    generation_id: String,
    #[serde(default)]
    initial_kickoff: bool,
    #[serde(default)]
    kickoff_operation_id: Option<String>,
}
#[derive(serde::Deserialize)]
struct LaneRetireDto {
    session: String,
    generation_id: String,
    expected_revision: u64,
}
async fn lane_detail_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    axum::extract::Path(session): axum::extract::Path<String>,
) -> impl IntoResponse {
    match lane_detail_for_session(&state.tmux_registry, &session).await {
        Ok(detail) => Json(detail).into_response(),
        Err(error) => lane_error(error).into_response(),
    }
}
async fn register_lane_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Json(input): Json<LaneRegistrationInput>,
) -> impl IntoResponse {
    match register_lane_registration(
        &state.tmux_registry,
        &default_registry_state_path(&state.cron_state_path),
        input,
    )
    .await
    {
        Ok(detail) => Json(detail).into_response(),
        Err(error) => lane_error(error).into_response(),
    }
}
async fn record_lane_verification_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Json(request): Json<LaneVerificationDto>,
) -> impl IntoResponse {
    match record_lane_verification(
        &state.tmux_registry,
        &default_registry_state_path(&state.cron_state_path),
        LaneVerificationMutation {
            session: request.session,
            expected_revision: request.expected_revision,
            checked_at: request.checked_at,
            outcome: request.outcome,
            reason: request.reason.map(BoundedReason::new),
            visibility: request.visibility,
            generation_id: request.generation_id,
        },
    )
    .await
    {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => lane_error(error).into_response(),
    }
}
async fn record_lane_delivery_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Json(request): Json<LaneDeliveryDto>,
) -> impl IntoResponse {
    match record_lane_delivery(
        &state.tmux_registry,
        &default_registry_state_path(&state.cron_state_path),
        LaneDeliveryMutation {
            session: request.session,
            expected_revision: request.expected_revision,
            workflow: request.workflow,
            message_id: request.message_id,
            kind: request.kind,
            delivered_at: request.delivered_at,
            visibility: request.visibility,
            error_category: request.error_category.map(BoundedCategory::new),
            disposition: request.disposition,
            generation_id: request.generation_id,
            initial_kickoff: request.initial_kickoff,
            kickoff_operation_id: request.kickoff_operation_id,
        },
    )
    .await
    {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => lane_error(error).into_response(),
    }
}
async fn retire_lane_handler(
    _peer: LoopbackLanePeer,
    State(state): State<AppState>,
    Json(request): Json<LaneRetireDto>,
) -> impl IntoResponse {
    match retire_lane_if_absent(
        &state.tmux_registry,
        &default_registry_state_path(&state.cron_state_path),
        LaneRetirementMutation {
            session: request.session,
            generation_id: request.generation_id,
            expected_revision: request.expected_revision,
        },
    )
    .await
    {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(error) => lane_error(error).into_response(),
    }
}

fn gajae_hold_target(config: &AppConfig, repo: &str) -> Option<String> {
    config
        .routes
        .iter()
        .filter(|route| {
            matches!(
                route.event.as_str(),
                "gajae.release.hold" | "gajae.merge.hold" | "gajae.*"
            )
        })
        .find(|route| {
            route.filter.is_empty()
                || route
                    .filter
                    .get("repo")
                    .or_else(|| route.filter.get("repo_name"))
                    .is_some_and(|expected| crate::router::glob_match(expected, repo))
        })
        .and_then(|route| route.channel.clone().or_else(|| route.thread.clone()))
        .or_else(|| config.gajae.hold_target_channel.clone())
}

async fn post_github(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if !github_json_content_type(&headers) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let verified = if let Some(env_name) = &state.config.providers.github.webhook_secret_env {
        let secret = std::env::var(env_name)
            .ok()
            .filter(|value| !value.is_empty());
        let Some(secret) = secret else {
            state.github_webhook.missing_secret_logged.get_or_init(|| {
                eprintln!("clawhip GitHub webhook rejected: configured secret environment variable {env_name} is missing or empty");
            });
            return StatusCode::UNAUTHORIZED.into_response();
        };
        if !github_signature_valid(&headers, &body, secret.as_bytes()) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        true
    } else {
        false
    };

    let payload = match serde_json::from_slice::<Value>(&body) {
        Ok(payload) => payload,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    // Serialize verified deliveries through enqueue, and remember only deliveries
    // that enqueued an event: a queue failure must remain retryable, and ignored
    // deliveries (ping, unsupported actions) must not evict accepted ones. Unsigned
    // legacy requests cannot poison the authenticated delivery cache.
    let mut deliveries = if verified {
        Some(state.github_webhook.deliveries.lock().await)
    } else {
        None
    };
    let delivery = headers
        .get("x-github-delivery")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty());
    if let (Some(deliveries), Some(delivery)) = (&deliveries, delivery)
        && deliveries.seen.contains(delivery)
    {
        return (
            StatusCode::ACCEPTED,
            Json(json!({"ok": true, "ignored": true, "reason": "duplicate delivery"})),
        )
            .into_response();
    }

    let response = github_webhook_event(&state, &headers, payload, verified).await;
    if response.status().is_success()
        && response
            .extensions()
            .get::<GitHubWebhookIgnored>()
            .is_none()
        && let (Some(deliveries), Some(delivery)) = (&mut deliveries, delivery)
    {
        deliveries.record(delivery);
    }
    response
}

/// Marks a successful `/github` response that enqueued nothing.
#[derive(Clone, Copy)]
struct GitHubWebhookIgnored;

/// Mirrors axum's `Json` extractor media-type check, which this handler replaced
/// with raw `Bytes` so the signature covers the exact body.
fn github_json_content_type(headers: &HeaderMap) -> bool {
    let Some(content_type) = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence == "application/json"
        || essence
            .strip_prefix("application/")
            .is_some_and(|subtype| subtype.ends_with("+json"))
}

fn github_signature_valid(headers: &HeaderMap, body: &[u8], secret: &[u8]) -> bool {
    let Some(signature) = headers
        .get("x-hub-signature-256")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("sha256="))
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
    else {
        return false;
    };
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        let Ok(value) = u8::from_str_radix(&signature[index * 2..index * 2 + 2], 16) else {
            return false;
        };
        *byte = value;
    }
    hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, secret), body, &bytes).is_ok()
}

async fn github_webhook_event(
    state: &AppState,
    headers: &HeaderMap,
    payload: Value,
    verified: bool,
) -> axum::response::Response {
    let event_name = headers
        .get("x-github-event")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let event = match event_name {
        "issue_comment" if verified && action == "created" => {
            let issue = &payload["issue"];
            let repo = github_webhook_text(&payload, "/repository/full_name");
            let number = issue["number"].as_u64().unwrap_or_default();
            let title = github_webhook_text(issue, "/title");
            if issue.get("pull_request").is_some() {
                Some(IncomingEvent::github_pr_commented(
                    github_webhook_comment(&payload, issue, repo, number, title),
                    None,
                ))
            } else {
                Some(IncomingEvent::github_issue_commented(
                    repo,
                    number,
                    title,
                    issue["comments"].as_u64().unwrap_or_default(),
                    None,
                ))
            }
        }
        "pull_request_review" if verified && action == "submitted" => {
            let review_state = github_webhook_text(&payload, "/review/state").to_ascii_lowercase();
            if matches!(
                review_state.as_str(),
                "approved" | "changes_requested" | "commented"
            ) {
                Some(IncomingEvent::github_pr_reviewed(
                    GitHubPRReviewEvent {
                        repo: github_webhook_text(&payload, "/repository/full_name"),
                        number: payload["pull_request"]["number"]
                            .as_u64()
                            .unwrap_or_default(),
                        title: github_webhook_text(&payload, "/pull_request/title"),
                        author: github_webhook_text(&payload, "/review/user/login"),
                        pr_author: github_webhook_text(&payload, "/pull_request/user/login"),
                        url: github_webhook_text(&payload, "/review/html_url"),
                        review_id: payload["review"]["id"].as_u64().unwrap_or_default(),
                        state: review_state,
                    },
                    None,
                ))
            } else {
                None
            }
        }
        "pull_request_review_comment" if verified && action == "created" => {
            let pr = &payload["pull_request"];
            Some(IncomingEvent::github_pr_review_commented(
                GitHubPRReviewCommentEvent {
                    comment: github_webhook_comment(
                        &payload,
                        pr,
                        github_webhook_text(&payload, "/repository/full_name"),
                        pr["number"].as_u64().unwrap_or_default(),
                        github_webhook_text(pr, "/title"),
                    ),
                    path: github_webhook_text(&payload, "/comment/path"),
                },
                None,
            ))
        }
        "issues" if action == "opened" => {
            Some(normalize_event(IncomingEvent::github_issue_opened(
                payload
                    .pointer("/repository/full_name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown/unknown")
                    .to_string(),
                payload
                    .pointer("/issue/number")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
                payload
                    .pointer("/issue/title")
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled issue")
                    .to_string(),
                None,
            )))
        }
        "release" if matches!(action, "published" | "released" | "prereleased" | "edited") => {
            let repo = payload
                .pointer("/repository/full_name")
                .and_then(Value::as_str)
                .unwrap_or("unknown/unknown")
                .to_string();
            let tag = payload
                .pointer("/release/tag_name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let name = payload
                .pointer("/release/name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let is_prerelease = payload
                .pointer("/release/prerelease")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let url = payload
                .pointer("/release/html_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let actor = payload
                .pointer("/sender/login")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            if let Some(target) = gajae_hold_target(&state.config, &repo) {
                return enqueue_accepted_event(
                    state,
                    IncomingEvent::gajae_release_hold(
                        repo,
                        target,
                        action.to_string(),
                        tag,
                        format!("publish or retag release {action}"),
                        "release and retag boundaries require owner/maintainer approval; autonomous execution cannot create, edit, publish, or retag releases".to_string(),
                        actor,
                    ),
                )
                .await;
            }

            Some(normalize_event(IncomingEvent::github_release(
                action,
                repo,
                tag,
                name,
                is_prerelease,
                url,
                actor,
                None,
            )))
        }
        "pull_request" => {
            let repo = payload
                .pointer("/repository/full_name")
                .and_then(Value::as_str)
                .unwrap_or("unknown/unknown")
                .to_string();
            let number = payload
                .pointer("/pull_request/number")
                .or_else(|| payload.pointer("/number"))
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let title = payload
                .pointer("/pull_request/title")
                .and_then(Value::as_str)
                .unwrap_or("Untitled pull request")
                .to_string();
            let url = payload
                .pointer("/pull_request/html_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let merged = payload
                .pointer("/pull_request/merged")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let base_ref = payload
                .pointer("/pull_request/base/ref")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let merge_sha = payload
                .pointer("/pull_request/merge_commit_sha")
                .and_then(Value::as_str)
                .or_else(|| {
                    payload
                        .pointer("/pull_request/head/sha")
                        .and_then(Value::as_str)
                })
                .unwrap_or_default()
                .to_string();
            let actor = payload
                .pointer("/sender/login")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            if action == "closed"
                && merged
                && matches!(base_ref, "main" | "master")
                && let Some(target) = gajae_hold_target(&state.config, &repo)
            {
                return enqueue_accepted_event(
                    state,
                    IncomingEvent::gajae_merge_hold(
                        repo,
                        target,
                        "merge-to-main".to_string(),
                        merge_sha,
                        format!("merge pull request #{number} into {base_ref}"),
                        "main branch merge boundaries require owner/maintainer approval; autonomous execution cannot merge directly to main".to_string(),
                        actor,
                    ),
                )
                .await;
            }
            match action {
                "opened" => Some(normalize_event(IncomingEvent::github_pr_status_changed(
                    repo,
                    number,
                    title,
                    "unknown".to_string(),
                    "opened".to_string(),
                    url,
                    None,
                ))),
                "closed" => Some(normalize_event(IncomingEvent::github_pr_status_changed(
                    repo,
                    number,
                    title,
                    "open".to_string(),
                    "closed".to_string(),
                    url,
                    None,
                ))),
                _ => None,
            }
        }
        _ => None,
    };

    let Some(event) = event else {
        let reason = if event_name == "pull_request" {
            "unsupported pull_request action"
        } else {
            "unsupported event"
        };
        let mut response = (
            StatusCode::ACCEPTED,
            Json(json!({"ok": true, "ignored": true, "reason": reason})),
        )
            .into_response();
        response.extensions_mut().insert(GitHubWebhookIgnored);
        return response;
    };

    if let Err(error) = from_incoming_event(&event) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": error.to_string()})),
        )
            .into_response();
    }

    match enqueue_event(&state.tx, event).await {
        Ok(()) => (StatusCode::ACCEPTED, Json(json!({"ok": true}))).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": error.to_string()})),
        )
            .into_response(),
    }
}

fn github_webhook_text(payload: &Value, pointer: &str) -> String {
    payload
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn github_webhook_comment(
    payload: &Value,
    subject: &Value,
    repo: String,
    number: u64,
    title: String,
) -> GitHubPRCommentEvent {
    GitHubPRCommentEvent {
        repo,
        number,
        title,
        author: github_webhook_text(payload, "/comment/user/login"),
        pr_author: github_webhook_text(subject, "/user/login"),
        url: github_webhook_text(payload, "/comment/html_url"),
        comment_id: payload["comment"]["id"].as_u64().unwrap_or_default(),
    }
}

async fn update_status(State(state): State<AppState>) -> impl IntoResponse {
    let pending = state.pending_update.read().await;
    match pending.as_ref() {
        Some(update) => (
            StatusCode::OK,
            Json(json!({
                "pending": true,
                "current_version": update.current_version,
                "latest_version": update.latest_version,
                "release_url": update.release_url,
                "detected_at": update.detected_at,
            })),
        )
            .into_response(),
        None => (
            StatusCode::OK,
            Json(json!({
                "pending": false,
                "current_version": VERSION,
            })),
        )
            .into_response(),
    }
}

async fn approve_update(State(state): State<AppState>) -> impl IntoResponse {
    match update::approve_update(&state.pending_update, &state.config, &state.tx).await {
        Ok(update) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "updated_to": update.latest_version,
            })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": error.to_string()})),
        )
            .into_response(),
    }
}

async fn dismiss_update(State(state): State<AppState>) -> impl IntoResponse {
    match update::dismiss_update(&state.pending_update).await {
        Ok(update) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "dismissed_version": update.latest_version,
            })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": error.to_string()})),
        )
            .into_response(),
    }
}

async fn enqueue_event(tx: &mpsc::Sender<IncomingEvent>, event: IncomingEvent) -> Result<()> {
    tx.send(event)
        .await
        .map_err(|error| format!("event queue unavailable: {error}").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_gjc_plane() -> crate::gjc::control::GjcControlPlane {
        crate::gjc::control::GjcControlPlane::unavailable(
            crate::gjc::control::new_shared_command_registry(),
        )
    }
    use crate::config::AppConfig;
    use crate::config::{CronJob, CronJobKind};
    use crate::events::{MessageFormat, RoutingMetadata};
    use crate::router::Router;
    use crate::sink::SinkTarget;
    use crate::source::tmux::{ParentProcessInfo, RegistrationSource};
    use axum::body::to_bytes;
    use futures_util::{SinkExt, StreamExt};
    use serial_test::serial;

    use std::fs;
    use tempfile::tempdir;

    use tokio::time::{Duration, timeout};

    fn native_hook_test_state() -> (AppState, mpsc::Receiver<IncomingEvent>) {
        let (tx, rx) = mpsc::channel(8);
        (
            AppState {
                config: Arc::new(AppConfig::default()),
                port: 25294,
                tx,
                tmux_registry: Arc::new(RwLock::new(HashMap::new())),
                pending_update: update::new_shared_pending_update(),
                native_observability: new_shared_native_hook_observability(),
                cron_state_path: PathBuf::from("cron-state.json"),
                discord_watch_lock: Arc::new(Mutex::new(())),
                github_webhook: Arc::default(),
                subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
                git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
                gjc: test_gjc_plane(),
                gjc_store: None,
                gjc_reconciler: None,
            },
            rx,
        )
    }

    #[tokio::test]
    async fn loopback_lane_peer_accepts_loopbacks_and_rejects_remote_or_missing_peer() {
        for address in ["127.0.0.1:1", "[::1]:1", "[::ffff:127.0.0.1]:1"] {
            let mut parts = axum::http::Request::new(()).into_parts().0;
            parts
                .extensions
                .insert(ConnectInfo(address.parse::<SocketAddr>().unwrap()));
            parts
                .headers
                .insert(axum::http::header::HOST, "127.0.0.1:25294".parse().unwrap());
            parts.headers.insert(
                axum::http::header::ORIGIN,
                "http://127.0.0.1:25294".parse().unwrap(),
            );
            parts
                .headers
                .insert(LOCAL_CONTROL_HEADER, "1".parse().unwrap());
            assert!(
                LoopbackLanePeer::from_request_parts(&mut parts, &())
                    .await
                    .is_ok()
            );
        }
        let mut remote = axum::http::Request::new(()).into_parts().0;
        remote
            .extensions
            .insert(ConnectInfo("192.0.2.1:1".parse::<SocketAddr>().unwrap()));
        assert!(
            LoopbackLanePeer::from_request_parts(&mut remote, &())
                .await
                .is_err()
        );
        let mut missing = axum::http::Request::new(()).into_parts().0;
        assert!(
            LoopbackLanePeer::from_request_parts(&mut missing, &())
                .await
                .is_err()
        );
    }

    fn subscription_control_parts(
        peer: Option<&str>,
        host: Option<&str>,
        origin: Option<&str>,
        control_header: Option<&str>,
    ) -> axum::http::request::Parts {
        let mut parts = axum::http::Request::new(()).into_parts().0;
        if let Some(peer) = peer {
            parts
                .extensions
                .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        }
        if let Some(host) = host {
            parts
                .headers
                .insert(axum::http::header::HOST, host.parse().unwrap());
        }
        if let Some(origin) = origin {
            parts
                .headers
                .insert(axum::http::header::ORIGIN, origin.parse().unwrap());
        }
        if let Some(value) = control_header {
            parts
                .headers
                .insert(LOCAL_CONTROL_HEADER, value.parse().unwrap());
        }
        parts
    }

    #[tokio::test]
    async fn subscription_control_requires_loopback_peer_header_host_and_origin() {
        for (peer, host, origin, header) in [
            (
                Some("192.0.2.1:1"),
                Some("127.0.0.1:25294"),
                None,
                Some("1"),
            ),
            (None, Some("127.0.0.1:25294"), None, Some("1")),
            (Some("127.0.0.1:1"), Some("127.0.0.1:25294"), None, None),
            (
                Some("127.0.0.1:1"),
                Some("example.invalid:25294"),
                None,
                Some("1"),
            ),
            (
                Some("127.0.0.1:1"),
                Some("127.0.0.1:25294"),
                Some("https://example.invalid"),
                Some("1"),
            ),
        ] {
            let mut parts = subscription_control_parts(peer, host, origin, header);
            let rejection = SubscriptionControlRequest::from_request_parts(&mut parts, &())
                .await
                .unwrap_err();
            assert_eq!(rejection.0, StatusCode::FORBIDDEN);
            assert_eq!(
                (rejection.1).0["reason"],
                Value::String(LOCAL_CONTROL_REJECTED.into())
            );
        }

        let mut valid = subscription_control_parts(
            Some("127.0.0.1:1"),
            Some("127.0.0.1:25294"),
            Some("http://127.0.0.1:3000"),
            Some("1"),
        );
        assert!(
            SubscriptionControlRequest::from_request_parts(&mut valid, &())
                .await
                .is_ok()
        );
    }

    #[test]
    fn bare_lane_registration_payload_matches_client_wire_schema() {
        let input = LaneRegistrationInput {
            registration: tmux_registration("lane"),
            generation_id: "g".into(),
            kickoff_operation_id: "k".into(),
            launch_operation_id: "l".into(),
            executor_id: "e".into(),
            worker_effect_kind: crate::source::tmux::WorkerEffectKind::CommandSubmission,
            thread_id: None,
            expect_absent_or_retired: true,
        };
        let parsed: LaneRegistrationInput =
            serde_json::from_value(serde_json::to_value(&input).unwrap()).unwrap();
        assert_eq!(parsed.generation_id, "g");
        assert_eq!(parsed.registration.session, "lane");
    }

    fn app_state_with_config(config: AppConfig) -> (AppState, mpsc::Receiver<IncomingEvent>) {
        let (tx, rx) = mpsc::channel(8);
        (
            AppState {
                config: Arc::new(config),
                port: 25294,
                tx,
                tmux_registry: Arc::new(RwLock::new(HashMap::new())),
                pending_update: update::new_shared_pending_update(),
                native_observability: new_shared_native_hook_observability(),
                cron_state_path: PathBuf::from("cron-state.json"),
                discord_watch_lock: Arc::new(Mutex::new(())),
                github_webhook: Arc::default(),
                subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
                git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
                gjc: test_gjc_plane(),
                gjc_store: None,
                gjc_reconciler: None,
            },
            rx,
        )
    }

    fn hold_config() -> AppConfig {
        AppConfig {
            gajae: crate::config::GajaeConfig {
                hold_target_channel: Some("owner-maintainer".into()),
                ..crate::config::GajaeConfig::default()
            },
            defaults: crate::config::DefaultsConfig {
                channel: Some("general-zero-backlog".into()),
                ..crate::config::DefaultsConfig::default()
            },
            routes: vec![RouteRule {
                event: "gajae.*".into(),
                filter: std::collections::BTreeMap::from([(
                    "repo".into(),
                    "Yeachan-Heo/clawhip".into(),
                )]),
                channel: Some("owner-maintainer".into()),
                ..RouteRule::default()
            }],
            ..AppConfig::default()
        }
    }

    fn tmux_registration(session: &str) -> RegisteredTmuxSession {
        RegisteredTmuxSession {
            session: session.into(),
            channel: Some("alerts".into()),
            mention: Some("<@123>".into()),
            routing: RoutingMetadata::default(),
            keywords: vec!["error".into()],
            keyword_window_secs: 30,
            stale_minutes: 15,
            format: None,
            registered_at: "2026-04-02T00:00:00Z".into(),
            registration_source: RegistrationSource::CliWatch,
            parent_process: Some(ParentProcessInfo {
                pid: 4242,
                name: Some("codex".into()),
            }),
            registration_generation: 0,
            active_wrapper_monitor: true,
            lane: None,
        }
    }

    fn ownerless_tmux_registration(session: &str) -> RegisteredTmuxSession {
        let mut registration = tmux_registration(session);
        registration.parent_process = None;
        registration.active_wrapper_monitor = false;
        registration
    }

    fn gajae_test_event() -> IncomingEvent {
        IncomingEvent {
            kind: "github.pr.opened".into(),
            channel: Some("ops".into()),
            mention: None,
            format: None,
            template: None,
            payload: json!({"repo": "clawhip", "number": 250}),
        }
    }

    #[test]
    fn gajae_handler_completed_event_is_typed_and_bounded_to_data_output() {
        let action = HandlerAction {
            subcommand: "handle-event".into(),
            args: Vec::new(),
            requires_approval: false,
        };
        let event = handler_outcome_event(
            &gajae_test_event(),
            &action,
            HandlerOutcome::Completed(json!({"summary": "ok"})),
        );

        assert_eq!(event.kind, "gajae.handler.completed");
        assert_eq!(event.payload["source_event"], json!("github.pr.opened"));
        assert_eq!(event.payload["output"]["summary"], json!("ok"));
    }

    #[test]
    fn gajae_handler_timeout_event_is_bounded() {
        let action = HandlerAction {
            subcommand: "handle-event".into(),
            args: vec!["--profile".into(), "safe".into()],
            requires_approval: false,
        };
        let event = handler_outcome_event(&gajae_test_event(), &action, HandlerOutcome::TimedOut);

        assert_eq!(event.kind, "gajae.handler.timeout");
        assert_eq!(event.payload["timeout"], json!(true));
        assert!(event.payload.get("stdout").is_none());
        assert!(event.payload.get("stderr").is_none());
    }

    #[test]
    fn gajae_handler_failed_event_bounds_diagnostics_without_raw_dump() {
        let action = HandlerAction {
            subcommand: "handle-event".into(),
            args: Vec::new(),
            requires_approval: false,
        };
        let raw = "x".repeat(2_000);
        let event = handler_outcome_event(
            &gajae_test_event(),
            &action,
            HandlerOutcome::Failed {
                code: Some(17),
                stdout: raw.clone(),
                stderr: raw,
            },
        );

        assert_eq!(event.kind, "gajae.handler.failed");
        assert_eq!(event.payload["exit_code"], json!(17));
        assert!(event.payload["stdout"].as_str().unwrap().len() <= 512);
        assert!(event.payload["stderr"].as_str().unwrap().len() <= 512);
    }

    #[test]
    fn gajae_handler_mutating_output_requires_approval_event() {
        let action = HandlerAction {
            subcommand: "handle-event".into(),
            args: Vec::new(),
            requires_approval: false,
        };
        let event = handler_outcome_event(
            &gajae_test_event(),
            &action,
            HandlerOutcome::ApprovalRequired(json!({"mutation_requested": true})),
        );

        assert_eq!(event.kind, "gajae.handler.approval-required");
        assert_eq!(event.payload["approval_required"], json!(true));
    }

    fn git_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let git = std::process::Command::new("git")
            .args(["init"])
            .current_dir(dir.path())
            .output()
            .expect("git init");
        assert!(
            git.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&git.stderr)
        );
        dir
    }

    fn stale_rfc3339() -> String {
        (OffsetDateTime::now_utc() - time::Duration::hours(1))
            .format(&Rfc3339)
            .expect("format stale timestamp")
    }

    fn fresh_rfc3339() -> String {
        OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .expect("format fresh timestamp")
    }

    fn native_payload(repo: &std::path::Path, event_name: &str) -> Value {
        json!({
            "provider": "codex",
            "event_name": event_name,
            "directory": repo,
            "cwd": repo,
            "event_payload": {
                "session_id": "sess-213",
                "tool_name": "Bash",
                "cwd": repo
            }
        })
    }

    async fn post_native_payload(payload: Value) -> (Value, mpsc::Receiver<IncomingEvent>) {
        let (state, rx) = native_hook_test_state();
        let response = post_native_hook(State(state), Json(payload))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let response_json: Value = serde_json::from_slice(&body).unwrap();
        (response_json, rx)
    }

    #[tokio::test]
    async fn github_release_retag_routes_to_gajae_hold_without_release_event() {
        let (state, mut rx) = app_state_with_config(hold_config());
        let mut headers = HeaderMap::new();
        headers.insert("x-github-event", "release".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        let payload = json!({
            "action": "edited",
            "repository": {"full_name": "Yeachan-Heo/clawhip"},
            "release": {
                "tag_name": "v0.6.9",
                "name": "clawhip 0.6.9",
                "prerelease": false,
                "html_url": "https://github.com/Yeachan-Heo/clawhip/releases/tag/v0.6.9"
            },
            "sender": {"login": "maintainer"}
        });

        let response = post_github(
            State(state),
            headers,
            Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let queued = rx.recv().await.expect("queued hold");

        assert_eq!(queued.kind, "gajae.release.hold");
        assert_eq!(queued.channel.as_deref(), Some("owner-maintainer"));
        assert_ne!(queued.channel.as_deref(), Some("general-zero-backlog"));
        assert_eq!(queued.payload["repo"], json!("Yeachan-Heo/clawhip"));
        assert_eq!(queued.payload["target"], json!("owner-maintainer"));
        assert_eq!(queued.payload["action"], json!("edited"));
        assert_eq!(queued.payload["version"], json!("v0.6.9"));
        assert_eq!(
            queued.payload["dedupe_key"],
            json!("Yeachan-Heo/clawhip:owner-maintainer:edited:v0.6.9")
        );
        assert_eq!(queued.payload["autonomous_execution_allowed"], json!(false));
        assert_eq!(queued.payload["held_action_executed"], json!(false));
        assert!(
            queued.payload["disallowed_action"]
                .as_str()
                .unwrap()
                .contains("release")
        );
        assert!(
            queued.payload["why_autonomous_disallowed"]
                .as_str()
                .unwrap()
                .contains("approval")
        );
        assert!(queued.payload.get("raw").is_none());
    }

    #[tokio::test]
    async fn github_main_merge_routes_to_gajae_hold_without_merge_event() {
        let (state, mut rx) = app_state_with_config(hold_config());
        let mut headers = HeaderMap::new();
        headers.insert("x-github-event", "pull_request".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        let payload = json!({
            "action": "closed",
            "repository": {"full_name": "Yeachan-Heo/clawhip"},
            "number": 252,
            "pull_request": {
                "number": 252,
                "title": "approval hold events",
                "html_url": "https://github.com/Yeachan-Heo/clawhip/pull/252",
                "merged": true,
                "merge_commit_sha": "0123456789abcdef0123456789abcdef01234567",
                "base": {"ref": "main"},
                "head": {"sha": "abcdef0123456789abcdef0123456789abcdef01"}
            },
            "sender": {"login": "maintainer"}
        });

        let response = post_github(
            State(state),
            headers,
            Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let queued = rx.recv().await.expect("queued hold");

        assert_eq!(queued.kind, "gajae.merge.hold");
        assert_eq!(queued.channel.as_deref(), Some("owner-maintainer"));
        assert_eq!(queued.payload["repo"], json!("Yeachan-Heo/clawhip"));
        assert_eq!(queued.payload["target"], json!("owner-maintainer"));
        assert_eq!(queued.payload["action"], json!("merge-to-main"));
        assert_eq!(
            queued.payload["sha"],
            json!("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(
            queued.payload["dedupe_key"],
            json!(
                "Yeachan-Heo/clawhip:owner-maintainer:merge-to-main:0123456789abcdef0123456789abcdef01234567"
            )
        );
        assert_eq!(queued.payload["autonomous_execution_allowed"], json!(false));
        assert_eq!(queued.payload["held_action_executed"], json!(false));
        assert!(
            queued.payload["disallowed_action"]
                .as_str()
                .unwrap()
                .contains("merge pull request #252 into main")
        );
        assert!(
            queued.payload["why_autonomous_disallowed"]
                .as_str()
                .unwrap()
                .contains("approval")
        );
        assert!(queued.payload.get("raw").is_none());
    }

    fn insert_timestamp_at_path(payload: &mut Value, path: &[&str], value: String) {
        let mut current = payload;
        for key in &path[..path.len() - 1] {
            current = current
                .as_object_mut()
                .expect("object")
                .entry((*key).to_string())
                .or_insert_with(|| json!({}));
        }
        current
            .as_object_mut()
            .expect("object")
            .insert(path[path.len() - 1].to_string(), Value::String(value));
    }

    struct GitHubWebhookTest {
        url: String,
        client: reqwest::Client,
        rx: mpsc::Receiver<IncomingEvent>,
        state: AppState,
        server: tokio::task::JoinHandle<()>,
    }

    impl GitHubWebhookTest {
        async fn new(secret_env: Option<&str>) -> Self {
            let mut config = AppConfig::default();
            config.providers.github.webhook_secret_env = secret_env.map(str::to_string);
            let (state, rx) = app_state_with_config(config);
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let url = format!("http://{}/github", listener.local_addr().unwrap());
            let app = AxumRouter::new()
                .route("/github", post(post_github))
                .with_state(state.clone());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                url,
                client: reqwest::Client::new(),
                rx,
                state,
                server,
            }
        }

        async fn post_raw(
            &self,
            event: &str,
            body: Vec<u8>,
            signature: Option<&str>,
            delivery: Option<&str>,
        ) -> reqwest::Response {
            let mut request = self
                .client
                .post(&self.url)
                .header("x-github-event", event)
                .header("content-type", "application/json")
                .body(body);
            if let Some(signature) = signature {
                request = request.header("x-hub-signature-256", signature);
            }
            if let Some(delivery) = delivery {
                request = request.header("x-github-delivery", delivery);
            }
            request.send().await.unwrap()
        }

        async fn post(
            &self,
            event: &str,
            payload: &Value,
            signed: bool,
            delivery: Option<&str>,
        ) -> reqwest::Response {
            let body = serde_json::to_vec(payload).unwrap();
            let signature = signed.then(|| github_test_signature(&body));
            self.post_raw(event, body, signature.as_deref(), delivery)
                .await
        }

        fn assert_empty(&mut self) {
            assert!(self.rx.try_recv().is_err(), "unexpected queued event");
        }
    }

    impl Drop for GitHubWebhookTest {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    // Use an existing non-secret environment value as a test HMAC key instead
    // of mutating process-global environment variables in concurrent tests.
    const GITHUB_TEST_SECRET_ENV: &str = "PATH";

    fn github_test_signature(body: &[u8]) -> String {
        use std::fmt::Write;
        let secret = std::env::var(GITHUB_TEST_SECRET_ENV).unwrap();
        assert!(!secret.is_empty());
        let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()), body);
        let mut signature = String::from("sha256=");
        for byte in tag.as_ref() {
            write!(&mut signature, "{byte:02x}").unwrap();
        }
        signature
    }

    fn github_activity_payload() -> Value {
        json!({
            "action": "created",
            "repository": {"full_name": "owner/repo"},
            "issue": {"number": 42, "title": "A title", "comments": 7, "user": {"login": "pr-owner"}},
            "pull_request": {"number": 42, "title": "A title", "user": {"login": "pr-owner"}},
            "comment": {"id": 123, "user": {"login": "commenter"}, "html_url": "https://github.com/owner/repo/pull/42#comment-123", "path": "src/main.rs", "body": "PRIVATE COMMENT BODY"},
            "review": {"id": 456, "user": {"login": "reviewer"}, "html_url": "https://github.com/owner/repo/pull/42#review-456", "state": "approved", "body": "PRIVATE REVIEW BODY"}
        })
    }

    #[test]
    fn github_webhook_signature_requires_strict_hex_and_matches_rfc4231() {
        let mut headers = HeaderMap::new();
        let signature = "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";
        headers.insert("x-hub-signature-256", signature.parse().unwrap());
        assert!(github_signature_valid(
            &headers,
            b"what do ya want for nothing?",
            b"Jefe"
        ));
        // from_str_radix accepts a leading '+', but GitHub signatures must be hex.
        headers.insert(
            "x-hub-signature-256",
            signature.replacen("04", "+4", 1).parse().unwrap(),
        );
        assert!(!github_signature_valid(
            &headers,
            b"what do ya want for nothing?",
            b"Jefe"
        ));
    }

    #[tokio::test]
    async fn github_webhook_signed_comments_emit_public_safe_issue_and_pr_payloads() {
        let mut fixture = GitHubWebhookTest::new(Some(GITHUB_TEST_SECRET_ENV)).await;
        let mut payload = github_activity_payload();
        assert_eq!(
            fixture
                .post("issue_comment", &payload, true, Some("issue-comment"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        let event = fixture.rx.try_recv().unwrap();
        assert_eq!(event.kind, "github.issue-commented");
        assert_eq!(
            event.payload,
            json!({"repo": "owner/repo", "number": 42, "title": "A title", "comments": 7})
        );
        fixture.assert_empty();

        payload["issue"]["pull_request"] =
            json!({"url": "https://api.github.com/repos/owner/repo/pulls/42"});
        assert_eq!(
            fixture
                .post("issue_comment", &payload, true, Some("pr-comment"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        let event = fixture.rx.try_recv().unwrap();
        assert_eq!(event.kind, "github.pr-commented");
        assert_eq!(
            event.payload,
            json!({"repo": "owner/repo", "number": 42, "title": "A title", "author": "commenter", "pr_author": "pr-owner", "url": payload["comment"]["html_url"], "comment_id": 123})
        );
        fixture.assert_empty();
    }

    #[tokio::test]
    async fn github_webhook_signed_reviews_emit_supported_lowercase_states_without_bodies() {
        let mut fixture = GitHubWebhookTest::new(Some(GITHUB_TEST_SECRET_ENV)).await;
        for state in ["APPROVED", "changes_requested", "commented"] {
            let mut payload = github_activity_payload();
            payload["action"] = json!("submitted");
            payload["review"]["state"] = json!(state);
            assert_eq!(
                fixture
                    .post("pull_request_review", &payload, true, Some(state))
                    .await
                    .status(),
                StatusCode::ACCEPTED
            );
            let event = fixture.rx.try_recv().unwrap();
            assert_eq!(event.kind, "github.pr-reviewed");
            assert_eq!(
                event.payload,
                json!({"repo": "owner/repo", "number": 42, "title": "A title", "author": "reviewer", "pr_author": "pr-owner", "url": payload["review"]["html_url"], "review_id": 456, "state": state.to_ascii_lowercase()})
            );
            fixture.assert_empty();
        }
    }

    #[tokio::test]
    async fn github_webhook_signed_review_comment_emits_path_without_body() {
        let mut fixture = GitHubWebhookTest::new(Some(GITHUB_TEST_SECRET_ENV)).await;
        let payload = github_activity_payload();
        assert_eq!(
            fixture
                .post("pull_request_review_comment", &payload, true, None)
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        let event = fixture.rx.try_recv().unwrap();
        assert_eq!(event.kind, "github.pr-review-commented");
        assert_eq!(
            event.payload,
            json!({"repo": "owner/repo", "number": 42, "title": "A title", "author": "commenter", "pr_author": "pr-owner", "url": payload["comment"]["html_url"], "comment_id": 123, "path": "src/main.rs"})
        );
        fixture.assert_empty();
    }

    #[tokio::test]
    async fn github_webhook_requires_valid_signature_for_old_and_new_events_when_configured() {
        let mut fixture = GitHubWebhookTest::new(Some(GITHUB_TEST_SECRET_ENV)).await;
        for event in [
            "issues",
            "release",
            "pull_request",
            "issue_comment",
            "pull_request_review",
            "pull_request_review_comment",
        ] {
            let mut payload = github_activity_payload();
            payload["action"] = json!(match event {
                "issues" | "pull_request" => "opened",
                "release" => "published",
                "pull_request_review" => "submitted",
                _ => "created",
            });
            let body = serde_json::to_vec(&payload).unwrap();
            for signature in [
                None,
                Some("sha256=0000000000000000000000000000000000000000000000000000000000000000"),
                Some("sha1=bad"),
                Some("sha256=short"),
                Some("sha256=zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"),
            ] {
                assert_eq!(
                    fixture
                        .post_raw(event, body.clone(), signature, Some("untrusted"))
                        .await
                        .status(),
                    StatusCode::UNAUTHORIZED
                );
                fixture.assert_empty();
            }
        }
        // Rejected attempts must not poison a later authenticated delivery ID.
        let mut payload = github_activity_payload();
        payload["action"] = json!("opened");
        assert_eq!(
            fixture
                .post("issues", &payload, true, Some("untrusted"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(fixture.rx.try_recv().unwrap().kind, "github.issue-opened");
        fixture.assert_empty();
    }

    #[tokio::test]
    async fn github_webhook_legacy_events_work_with_or_without_a_secret() {
        for secret_env in [None, Some(GITHUB_TEST_SECRET_ENV)] {
            let mut fixture = GitHubWebhookTest::new(secret_env).await;
            for (event, action, kind) in [
                ("issues", "opened", "github.issue-opened"),
                ("release", "published", "github.release-published"),
                ("pull_request", "opened", "github.pr-status-changed"),
                ("pull_request", "closed", "github.pr-status-changed"),
            ] {
                let mut payload = github_activity_payload();
                payload["action"] = json!(action);
                payload["release"] = json!({"tag_name": "v1.0.0", "name": "Release", "prerelease": false, "html_url": "https://github.com/owner/repo/releases/tag/v1.0.0"});
                payload["pull_request"]["html_url"] =
                    json!("https://github.com/owner/repo/pull/42");
                assert_eq!(
                    fixture
                        .post(event, &payload, secret_env.is_some(), None)
                        .await
                        .status(),
                    StatusCode::ACCEPTED
                );
                assert_eq!(fixture.rx.try_recv().unwrap().kind, kind);
                fixture.assert_empty();
            }
        }
    }

    #[tokio::test]
    async fn github_webhook_without_secret_ignores_new_events_regardless_of_signature() {
        let mut fixture = GitHubWebhookTest::new(None).await;
        for event in [
            "issue_comment",
            "pull_request_review",
            "pull_request_review_comment",
        ] {
            let mut payload = github_activity_payload();
            if event == "pull_request_review" {
                payload["action"] = json!("submitted");
            }
            for signature in [
                None,
                Some("invalid"),
                Some(github_test_signature(
                    &serde_json::to_vec(&payload).unwrap(),
                ))
                .as_deref(),
            ] {
                assert_eq!(
                    fixture
                        .post_raw(
                            event,
                            serde_json::to_vec(&payload).unwrap(),
                            signature,
                            Some("unsigned")
                        )
                        .await
                        .status(),
                    StatusCode::ACCEPTED
                );
                fixture.assert_empty();
            }
        }
        // Legacy events still ignore signature headers and do not dedupe.
        let mut payload = github_activity_payload();
        payload["action"] = json!("opened");
        for signature in [
            None,
            Some("invalid"),
            Some(github_test_signature(
                &serde_json::to_vec(&payload).unwrap(),
            ))
            .as_deref(),
        ] {
            assert_eq!(
                fixture
                    .post_raw(
                        "issues",
                        serde_json::to_vec(&payload).unwrap(),
                        signature,
                        Some("unsigned")
                    )
                    .await
                    .status(),
                StatusCode::ACCEPTED
            );
            assert_eq!(fixture.rx.try_recv().unwrap().kind, "github.issue-opened");
            fixture.assert_empty();
        }
    }

    #[tokio::test]
    async fn github_webhook_missing_runtime_secret_fails_closed() {
        let missing_env = format!("CLAWHIP_MISSING_SECRET_{}", uuid::Uuid::new_v4().simple());
        let mut fixture = GitHubWebhookTest::new(Some(&missing_env)).await;
        for (event, action) in [("issues", "opened"), ("issue_comment", "created")] {
            let mut payload = github_activity_payload();
            payload["action"] = json!(action);
            for signed in [false, true] {
                assert_eq!(
                    fixture.post(event, &payload, signed, None).await.status(),
                    StatusCode::UNAUTHORIZED
                );
                fixture.assert_empty();
            }
        }
        assert!(
            fixture
                .state
                .github_webhook
                .missing_secret_logged
                .get()
                .is_some()
        );
    }

    #[tokio::test]
    async fn github_webhook_duplicate_and_concurrent_delivery_emit_once() {
        let mut fixture = GitHubWebhookTest::new(Some(GITHUB_TEST_SECRET_ENV)).await;
        let payload = github_activity_payload();
        let (first, second) = tokio::join!(
            fixture.post("issue_comment", &payload, true, Some("same-id")),
            fixture.post("issue_comment", &payload, true, Some("same-id"))
        );
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        assert_eq!(second.status(), StatusCode::ACCEPTED);
        assert_eq!(
            fixture.rx.try_recv().unwrap().kind,
            "github.issue-commented"
        );
        fixture.assert_empty();
        assert_eq!(
            fixture
                .post("issue_comment", &payload, true, Some("same-id"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        fixture.assert_empty();
        assert_eq!(
            fixture
                .post("issue_comment", &payload, false, Some("same-id"))
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        fixture.assert_empty();
    }

    #[tokio::test]
    async fn github_webhook_delivery_cache_is_bounded_fifo() {
        let mut fixture = GitHubWebhookTest::new(Some(GITHUB_TEST_SECRET_ENV)).await;
        let payload = github_activity_payload();
        assert_eq!(
            fixture
                .post("issue_comment", &payload, true, Some("oldest"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        fixture.rx.try_recv().unwrap();
        for index in 0..GITHUB_DELIVERY_CAPACITY {
            assert_eq!(
                fixture
                    .post(
                        "issue_comment",
                        &payload,
                        true,
                        Some(&format!("accepted-{index}"))
                    )
                    .await
                    .status(),
                StatusCode::ACCEPTED
            );
            fixture.rx.try_recv().unwrap();
        }
        {
            let deliveries = fixture.state.github_webhook.deliveries.lock().await;
            assert_eq!(deliveries.seen.len(), GITHUB_DELIVERY_CAPACITY);
            assert_eq!(deliveries.order.len(), GITHUB_DELIVERY_CAPACITY);
            assert!(!deliveries.seen.contains("oldest"));
        }
        assert_eq!(
            fixture
                .post("issue_comment", &payload, true, Some("oldest"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        fixture.rx.try_recv().unwrap();
        fixture.assert_empty();
    }

    #[tokio::test]
    async fn github_webhook_ignored_deliveries_neither_consume_nor_evict_cache() {
        let mut fixture = GitHubWebhookTest::new(Some(GITHUB_TEST_SECRET_ENV)).await;
        let payload = github_activity_payload();
        assert_eq!(
            fixture
                .post("issue_comment", &payload, true, Some("accepted"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        fixture.rx.try_recv().unwrap();
        let mut edited = payload.clone();
        edited["action"] = json!("edited");
        for index in 0..GITHUB_DELIVERY_CAPACITY {
            let delivery = format!("ignored-{index}");
            let (event, body) = if index % 2 == 0 {
                ("ping", json!({}))
            } else {
                ("issue_comment", edited.clone())
            };
            assert_eq!(
                fixture
                    .post(event, &body, true, Some(&delivery))
                    .await
                    .status(),
                StatusCode::ACCEPTED
            );
            fixture.assert_empty();
        }
        {
            let deliveries = fixture.state.github_webhook.deliveries.lock().await;
            assert_eq!(deliveries.seen.len(), 1);
            assert!(deliveries.seen.contains("accepted"));
        }
        // Still deduplicated after 1,000 ignored deliveries.
        assert_eq!(
            fixture
                .post("issue_comment", &payload, true, Some("accepted"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        fixture.assert_empty();
        // A delivery ID first seen on an ignored event still enqueues its real event.
        assert_eq!(
            fixture
                .post("ping", &payload, true, Some("reused"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        fixture.assert_empty();
        assert_eq!(
            fixture
                .post("issue_comment", &payload, true, Some("reused"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(
            fixture.rx.try_recv().unwrap().kind,
            "github.issue-commented"
        );
        fixture.assert_empty();
    }

    #[tokio::test]
    async fn github_webhook_requires_json_media_type_like_the_json_extractor() {
        for secret in [None, Some(GITHUB_TEST_SECRET_ENV)] {
            let mut fixture = GitHubWebhookTest::new(secret).await;
            let mut payload = github_activity_payload();
            payload["action"] = json!("opened");
            let body = serde_json::to_vec(&payload).unwrap();
            let signature = github_test_signature(&body);
            for content_type in [
                None,
                Some("text/plain"),
                Some("application/x-www-form-urlencoded"),
            ] {
                let mut request = fixture
                    .client
                    .post(&fixture.url)
                    .header("x-github-event", "issues")
                    .header("x-hub-signature-256", &signature)
                    .body(body.clone());
                if let Some(content_type) = content_type {
                    request = request.header("content-type", content_type);
                }
                assert_eq!(
                    request.send().await.unwrap().status(),
                    StatusCode::UNSUPPORTED_MEDIA_TYPE
                );
                fixture.assert_empty();
            }
            for content_type in [
                "application/json; charset=utf-8",
                "application/vnd.github+json",
            ] {
                let response = fixture
                    .client
                    .post(&fixture.url)
                    .header("x-github-event", "issues")
                    .header("x-hub-signature-256", &signature)
                    .header("content-type", content_type)
                    .body(body.clone())
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::ACCEPTED);
                assert_eq!(fixture.rx.try_recv().unwrap().kind, "github.issue-opened");
            }
        }
    }

    #[tokio::test]
    async fn github_webhook_ignores_edited_deleted_comments_and_unsupported_reviews() {
        let mut fixture = GitHubWebhookTest::new(Some(GITHUB_TEST_SECRET_ENV)).await;
        for event in [
            "issue_comment",
            "pull_request_review_comment",
            "pull_request_review",
        ] {
            for action in ["edited", "deleted", "dismissed"] {
                let mut payload = github_activity_payload();
                payload["action"] = json!(action);
                assert_eq!(
                    fixture.post(event, &payload, true, None).await.status(),
                    StatusCode::ACCEPTED
                );
                fixture.assert_empty();
            }
        }
        for state in [
            json!("pending"),
            json!("dismissed"),
            json!("unknown"),
            Value::Null,
        ] {
            let mut payload = github_activity_payload();
            payload["action"] = json!("submitted");
            payload["review"]["state"] = state;
            assert_eq!(
                fixture
                    .post("pull_request_review", &payload, true, None)
                    .await
                    .status(),
                StatusCode::ACCEPTED
            );
            fixture.assert_empty();
        }
    }

    #[tokio::test]
    async fn github_webhook_verifies_exact_raw_body_and_preserves_body_limit() {
        let mut fixture = GitHubWebhookTest::new(Some(GITHUB_TEST_SECRET_ENV)).await;
        let body = b"{ \"action\": \"created\", \"repository\": {\"full_name\": \"owner/repo\"}, \"issue\": {\"number\": 42, \"title\": \"Title\", \"comments\": 1} }".to_vec();
        let signature = github_test_signature(&body);
        assert_eq!(
            fixture
                .post_raw("issue_comment", body.clone(), Some(&signature), None)
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        fixture.rx.try_recv().unwrap();
        let mut tampered = body;
        tampered.push(b' ');
        assert_eq!(
            fixture
                .post_raw("issue_comment", tampered, Some(&signature), None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let oversized = vec![b' '; 2 * 1024 * 1024 + 1];
        assert_eq!(
            fixture
                .post_raw("issue_comment", oversized, None, None)
                .await
                .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        fixture.assert_empty();
    }

    #[tokio::test]
    #[serial]
    async fn github_webhook_empty_runtime_secret_fails_closed() {
        let env_name = format!("CLAWHIP_EMPTY_SECRET_{}", uuid::Uuid::new_v4().simple());
        // This test owns a unique environment key; serialize environment mutation
        // with the existing daemon environment tests.
        unsafe { std::env::set_var(&env_name, "") };
        let mut fixture = GitHubWebhookTest::new(Some(&env_name)).await;
        let mut payload = github_activity_payload();
        let activity_status = fixture
            .post("issue_comment", &payload, true, None)
            .await
            .status();
        payload["action"] = json!("opened");
        let legacy_status = fixture.post("issues", &payload, false, None).await.status();
        unsafe { std::env::remove_var(&env_name) };
        assert_eq!(activity_status, StatusCode::UNAUTHORIZED);
        assert_eq!(legacy_status, StatusCode::UNAUTHORIZED);
        fixture.assert_empty();
    }

    #[tokio::test]
    async fn github_webhook_bad_json_and_enqueue_failures_do_not_cache_delivery() {
        let mut fixture = GitHubWebhookTest::new(Some(GITHUB_TEST_SECRET_ENV)).await;
        let body = b"not json".to_vec();
        let signature = github_test_signature(&body);
        assert_eq!(
            fixture
                .post_raw("issue_comment", body, Some(&signature), Some("retryable"))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        let payload = github_activity_payload();
        assert_eq!(
            fixture
                .post("issue_comment", &payload, true, Some("retryable"))
                .await
                .status(),
            StatusCode::ACCEPTED
        );
        fixture.rx.try_recv().unwrap();
        fixture.rx.close();
        for _ in 0..2 {
            assert_eq!(
                fixture
                    .post("issue_comment", &payload, true, Some("queue-failed"))
                    .await
                    .status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        assert!(
            !fixture
                .state
                .github_webhook
                .deliveries
                .lock()
                .await
                .seen
                .contains("queue-failed")
        );
    }

    #[cfg(unix)]
    async fn assert_terminal_event_registry_presence(
        tmux_bin: &std::path::Path,
        expected_present: bool,
    ) {
        let (tx, mut rx) = mpsc::channel(1);
        let registry: SharedTmuxRegistry = Arc::new(RwLock::new(HashMap::new()));
        registry
            .write()
            .await
            .insert("issue-221".into(), ownerless_tmux_registration("issue-221"));
        registry
            .write()
            .await
            .insert("still-active".into(), tmux_registration("still-active"));
        let dir = tempdir().expect("tempdir");
        let prior_tmux_bin = std::env::var("CLAWHIP_TMUX_BIN").ok();
        unsafe {
            std::env::set_var("CLAWHIP_TMUX_BIN", tmux_bin);
        }
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: registry.clone(),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: dir.path().join("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = accept_event(
            &state,
            IncomingEvent {
                kind: "session.finished".into(),
                channel: None,
                mention: None,
                format: None,
                template: None,
                payload: json!({
                    "agent_name": "issue-221",
                    "session": "issue-221",
                    "session_id": "issue-221",
                    "status": "finished"
                }),
            },
        )
        .await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(
            rx.recv().await.expect("queued event").kind,
            "session.finished"
        );
        {
            let registry = registry.read().await;
            assert_eq!(registry.contains_key("issue-221"), expected_present);
            assert!(registry.contains_key("still-active"));
        }
        unsafe {
            match prior_tmux_bin {
                Some(value) => std::env::set_var("CLAWHIP_TMUX_BIN", value),
                None => std::env::remove_var("CLAWHIP_TMUX_BIN"),
            }
        }
    }

    #[cfg(unix)]
    #[serial]
    #[tokio::test]
    async fn accepted_terminal_session_event_expires_matching_tmux_registration() {
        let dir = tempdir().expect("tempdir");
        let stub = dir.path().join("tmux-expiry-stub.sh");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"has-session\" ]; then echo \"can't find session: issue-221\" >&2; exit 1; fi\nexit 1\n",

        )
        .expect("write tmux expiry stub");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))
            .expect("chmod tmux expiry stub");
        assert_terminal_event_registry_presence(&stub, false).await;
    }

    #[cfg(unix)]
    #[serial]
    #[tokio::test]
    async fn accepted_terminal_session_event_preserves_live_tmux_registration() {
        let dir = tempdir().expect("tempdir");
        let stub = dir.path().join("tmux-live-stub.sh");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"has-session\" ]; then exit 0; fi\nexit 0\n",
        )
        .expect("write tmux live stub");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))
            .expect("chmod tmux live stub");
        assert_terminal_event_registry_presence(&stub, true).await;
    }

    #[cfg(unix)]
    #[serial]
    #[tokio::test]
    async fn accepted_terminal_session_event_preserves_registration_on_probe_error() {
        let dir = tempdir().expect("tempdir");
        let missing_tmux = dir.path().join("missing-tmux");
        assert_terminal_event_registry_presence(&missing_tmux, true).await;
    }

    #[cfg(unix)]
    #[serial]
    #[tokio::test]
    async fn accepted_terminal_session_event_preserves_registration_on_unknown_probe_status() {
        let dir = tempdir().expect("tempdir");
        let stub = dir.path().join("tmux-unknown-stub.sh");
        fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"has-session\" ]; then echo \"tmux server unavailable\" >&2; exit 1; fi\nexit 1\n",
        )
        .expect("write tmux unknown stub");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))
            .expect("chmod tmux unknown stub");
        assert_terminal_event_registry_presence(&stub, true).await;
    }

    #[tokio::test]
    async fn accepted_non_terminal_session_event_preserves_tmux_registration() {
        let (tx, mut rx) = mpsc::channel(1);
        let registry: SharedTmuxRegistry = Arc::new(RwLock::new(HashMap::new()));
        registry
            .write()
            .await
            .insert("issue-221".into(), tmux_registration("issue-221"));
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: registry.clone(),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = accept_event(
            &state,
            IncomingEvent {
                kind: "session.blocked".into(),
                channel: None,
                mention: None,
                format: None,
                template: None,
                payload: json!({
                    "agent_name": "issue-221",
                    "session": "issue-221",
                    "status": "blocked"
                }),
            },
        )
        .await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(
            rx.recv().await.expect("queued event").kind,
            "session.blocked"
        );
        assert!(registry.read().await.contains_key("issue-221"));
    }

    #[test]
    fn health_payload_includes_version_and_token_source() {
        let mut config = AppConfig::default();
        config.providers.discord.bot_token = Some("config-token".into());
        config.monitors.git.repos.push(Default::default());
        config.monitors.tmux.sessions.push(Default::default());
        config.monitors.workspace.push(Default::default());

        let payload = health_payload(
            &config,
            25294,
            3,
            snapshot_shared(&new_shared_native_hook_observability()),
            json!({}),
            &[],
            GitMonitorLifecycleCounts {
                active: 1,
                ..GitMonitorLifecycleCounts::default()
            },
        );

        assert_eq!(payload["ok"], Value::Bool(true));
        assert_eq!(payload["version"], Value::String(VERSION.to_string()));
        assert_eq!(payload["token_source"], Value::String("config".to_string()));
        assert_eq!(payload["port"], Value::from(25294));
        assert_eq!(payload["configured_git_monitors"], Value::from(1));
        assert_eq!(payload["git_monitors"]["active"], Value::from(1));
        assert_eq!(payload["configured_tmux_monitors"], Value::from(1));
        assert_eq!(payload["configured_workspace_monitors"], Value::from(1));
        assert_eq!(payload["registered_tmux_sessions"], Value::from(3));
        assert_eq!(payload["tmux"]["configured_monitor_count"], Value::from(1));
        assert_eq!(
            payload["tmux"]["registry_registration_count"],
            Value::from(3)
        );
        assert!(payload["native_hooks"]["totals"]["received"].is_number());
        assert_eq!(payload["token_precedence_warning"], Value::Null);
        assert_eq!(payload["http_routes_configured"], Value::Bool(false));
        assert_eq!(payload["expected_discord_bot_id"], Value::Null);

        // Deployment drift is only detectable if the running binary reports
        // which revision it was built from, not just the crate version.
        let build = &payload["build"];
        assert_eq!(build["version"], Value::String(VERSION.to_string()));
        assert!(build["dirty"].is_boolean());
        assert!(
            matches!(
                build["commit_source"].as_str(),
                Some("git" | "environment" | "unavailable")
            ),
            "unexpected build commit source: {build}"
        );
        assert_eq!(
            build["commit"].is_null(),
            build["short_commit"].is_null(),
            "build revision fields must agree: {build}"
        );
        if let Some(commit) = build["commit"].as_str() {
            assert!(commit.chars().all(|c| c.is_ascii_hexdigit()));
            assert!(commit.starts_with(build["short_commit"].as_str().unwrap()));
        }
        // The stamp must stay public-safe: no paths, branches, or hostnames.
        let rendered = build.to_string();
        assert!(!rendered.contains('/'), "build stamp leaked a path");
    }

    #[test]
    fn health_payload_surfaces_expected_discord_bot_id_when_configured() {
        let mut config = AppConfig::default();
        config.providers.discord.bot_token = Some("config-token".into());
        config.providers.discord.expected_bot_id = Some("900000000000000101".into());

        let payload = health_payload(
            &config,
            25294,
            0,
            snapshot_shared(&new_shared_native_hook_observability()),
            json!({}),
            &[],
            GitMonitorLifecycleCounts::default(),
        );

        // The health payload exposes only the public-safe expected bot ID —
        // never the token. `ok` semantics stay unchanged: identity
        // verification itself is the fail-closed CLI preflight's job.
        assert_eq!(
            payload["expected_discord_bot_id"],
            Value::String("900000000000000101".to_string())
        );
        let rendered = serde_json::to_string(&payload).unwrap();
        assert!(
            !rendered.contains("config-token"),
            "token leaked: {rendered}"
        );
        assert_eq!(payload["ok"], Value::Bool(true));
    }

    #[test]
    fn tmux_watch_coverage_diagnostics_do_not_degrade_daemon_health() {
        let payload = health_payload(
            &AppConfig::default(),
            25294,
            1,
            snapshot_shared(&new_shared_native_hook_observability()),
            json!({
                "watch_coverage": {
                    "live_lane_count": 2,
                    "registered_live_lane_count": 1,
                    "unregistered_live_lane_count": 1,
                    "unregistered_live_lane_sample": ["gc-pr-5280-lane"]
                }
            }),
            &[],
            GitMonitorLifecycleCounts::default(),
        );

        assert_eq!(payload["ok"], Value::Bool(true));
        assert_eq!(
            payload["tmux"]["watch_coverage"]["unregistered_live_lane_count"],
            Value::from(1)
        );
        assert_eq!(
            payload["tmux"]["watch_coverage"]["unregistered_live_lane_sample"],
            json!(["gc-pr-5280-lane"])
        );
    }

    #[test]
    fn health_payload_surfaces_gjc_state_without_endpoints_or_tokens() {
        let mut config = AppConfig::default();
        config.gjc.enabled = true;

        let payload = health_payload(
            &config,
            25294,
            0,
            snapshot_shared(&new_shared_native_hook_observability()),
            json!({}),
            &[],
            GitMonitorLifecycleCounts::default(),
        );

        assert_eq!(payload["gjc"]["enabled"], Value::Bool(true));
        assert_eq!(payload["gjc"]["question_subscription"], Value::Bool(false));

        // Redaction assertions: the health surface carries flags only — the
        // SDK endpoint URL and token live in the 0600 worktree metadata file
        // (landed #322 transport) and must never reach health output.
        assert_eq!(
            payload["gjc"],
            json!({"enabled": true, "question_subscription": false})
        );
    }

    #[test]
    fn health_payload_reports_http_routes_without_exposing_endpoint() {
        let mut config = AppConfig::default();
        config.providers.http.endpoint =
            Some("https://controller.example/webhooks/clawhip-controller?token=secret".into());
        config.providers.http.hmac_secret_env = Some("HERMES_CLAWHIP_HMAC_SECRET".into());
        config.routes.push(RouteRule {
            event: "*".into(),
            sink: "http".into(),
            ..RouteRule::default()
        });

        let payload = health_payload(
            &config,
            25294,
            0,
            snapshot_shared(&new_shared_native_hook_observability()),
            json!({}),
            &[],
            GitMonitorLifecycleCounts::default(),
        );
        let rendered = serde_json::to_string(&payload).unwrap();

        assert_eq!(payload["http_routes_configured"], Value::Bool(true));
        assert!(!rendered.contains("controller.example"));
        assert!(!rendered.contains("clawhip-controller"));
        assert!(!rendered.contains("secret"));
    }

    #[tokio::test]
    async fn subscription_errors_are_safe_and_health_degrades_only_for_enabled_exhaustion() {
        let response = subscription_error(StatusCode::NOT_FOUND, "unknown_subscription");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"ok": false, "reason": "unknown_subscription"})
        );

        let mut config = AppConfig::default();
        config.providers.discord.bot_token = Some("secret-token".into());
        let snapshot = SubscriptionSnapshot {
            schema: "clawhip.subscription.v1",
            name: "workflow-gate".into(),
            enabled: true,
            state: SubscriptionState::Exhausted,
            desired_running: true,
            started_at: Some("2026-01-01T00:00:00Z".into()),
            last_connected_at: None,
            last_event_enqueued_at: None,
            last_state_transition_at: "2026-01-01T00:00:00Z".into(),
            connection_attempts_total: 1,
            connection_failures_total: 1,
            reconnects_total: 0,
            frames_received_total: 0,
            frames_rejected_total: 0,
            frames_matched_total: 0,
            adapters_started_total: 0,
            adapters_rejected_total: 0,
            events_enqueued_total: 0,
            last_reason_code: "retry_exhausted",
        };
        let payload = health_payload(
            &config,
            25294,
            0,
            json!({}),
            json!({}),
            &[snapshot],
            GitMonitorLifecycleCounts::default(),
        );
        assert_eq!(payload["ok"], Value::Bool(false));
        assert_eq!(payload["subscriptions"]["degraded"], Value::Bool(true));
        assert!(!payload.to_string().contains("secret-token"));
    }

    #[test]
    fn health_payload_reports_each_git_monitor_lifecycle_independently() {
        let cases = [
            (
                GitMonitorLifecycleCounts {
                    active: 2,
                    ..GitMonitorLifecycleCounts::default()
                },
                true,
            ),
            (
                GitMonitorLifecycleCounts {
                    degraded: 1,
                    ..GitMonitorLifecycleCounts::default()
                },
                false,
            ),
            (
                GitMonitorLifecycleCounts {
                    quarantined: 3,
                    ..GitMonitorLifecycleCounts::default()
                },
                false,
            ),
            (
                GitMonitorLifecycleCounts {
                    retired: 4,
                    ..GitMonitorLifecycleCounts::default()
                },
                true,
            ),
        ];

        for (counts, expected_ok) in cases {
            let payload = health_payload(
                &AppConfig::default(),
                25294,
                0,
                json!({}),
                json!({}),
                &[],
                counts,
            );

            assert_eq!(payload["ok"], Value::Bool(expected_ok));
            assert_eq!(payload["git_monitors"]["active"], counts.active);
            assert_eq!(payload["git_monitors"]["degraded"], counts.degraded);
            assert_eq!(payload["git_monitors"]["quarantined"], counts.quarantined);
            assert_eq!(payload["git_monitors"]["retired"], counts.retired);
        }
    }

    fn subscription_test_config() -> crate::config::SubscriptionConfig {
        crate::config::SubscriptionConfig {
            name: "workflow-gate".into(),
            enabled: true,
            setup_owned: false,
            kind: "websocket".into(),
            endpoint_env: "!".into(),
            max_frame_bytes: 65_536,
            max_json_depth: 16,
            filter: crate::config::SubscriptionFilterConfig {
                discriminator_pointer: "/type".into(),
                discriminator_equals: "workflow_gate".into(),
                predicates: vec![],
            },
            projection: [("workflow_id".into(), "/workflow/id".into())]
                .into_iter()
                .collect(),
            adapter: crate::config::SubscriptionAdapterConfig {
                program: "/bin/true".into(),
                args: vec![],
                timeout_ms: 5_000,
                max_stdin_bytes: 16_384,
                max_stdout_bytes: 16_384,
                max_stderr_bytes: 4_096,
            },
            reconnect: crate::config::SubscriptionReconnectConfig::default(),
            routing: crate::config::SubscriptionRoutingConfig::default(),
        }
    }

    #[tokio::test]
    async fn subscription_handlers_use_the_real_registry_and_keep_responses_redacted() {
        let (state, _rx) = native_hook_test_state();
        let enabled = Arc::new(subscription_test_config());
        let enabled_snapshot = Arc::new(Mutex::new(SubscriptionSnapshot::new(&enabled)));
        let (enabled_cancel, _) = watch::channel(false);
        let mut disabled_config = subscription_test_config();
        disabled_config.name = "disabled-gate".into();
        disabled_config.enabled = false;
        let disabled = Arc::new(disabled_config);
        let disabled_snapshot = Arc::new(Mutex::new(SubscriptionSnapshot::new(&disabled)));
        let (disabled_cancel, _) = watch::channel(false);
        let registry = state.subscription_registry();
        let mut entries = registry.write().await;
        entries.insert(
            enabled.name.clone(),
            SubscriptionEntry {
                config: enabled,
                snapshot: enabled_snapshot,
                cancel: enabled_cancel,
                worker: None,
            },
        );
        entries.insert(
            disabled.name.clone(),
            SubscriptionEntry {
                config: disabled,
                snapshot: disabled_snapshot,
                cancel: disabled_cancel,
                worker: None,
            },
        );
        drop(entries);

        let list = list_subscriptions(LoopbackLanePeer, State(state.clone())).await;
        let list_body = to_bytes(list.into_body(), usize::MAX).await.unwrap();
        let list_json: Value = serde_json::from_slice(&list_body).unwrap();
        assert_eq!(list_json["subscriptions"].as_array().unwrap().len(), 2);
        assert!(!list_json.to_string().contains("endpoint_env"));
        assert!(!list_json.to_string().contains("/bin/true"));

        let detail = subscription_detail(
            LoopbackLanePeer,
            State(state.clone()),
            axum::extract::Path("workflow-gate".into()),
        )
        .await;
        assert_eq!(detail.status(), StatusCode::OK);
        let unknown = subscription_detail(
            LoopbackLanePeer,
            State(state.clone()),
            axum::extract::Path("missing".into()),
        )
        .await;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

        let disabled_start = start_subscription(
            SubscriptionControlRequest,
            LoopbackLanePeer,
            State(state.clone()),
            axum::extract::Path("disabled-gate".into()),
        )
        .await;
        assert_eq!(disabled_start.status(), StatusCode::CONFLICT);
        let unknown_stop = stop_subscription(
            SubscriptionControlRequest,
            LoopbackLanePeer,
            State(state),
            axum::extract::Path("missing".into()),
        )
        .await;
        assert_eq!(unknown_stop.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn subscription_worker_preserves_exhaustion_and_degrades_health() {
        let config = Arc::new(subscription_test_config());
        let snapshot = Arc::new(Mutex::new(SubscriptionSnapshot::new(&config)));
        let (_cancel, receiver) = watch::channel(false);
        let (tx, _rx) = mpsc::channel(1);

        spawn_subscription_worker(config.clone(), snapshot.clone(), receiver, tx)
            .await
            .expect("worker joins");

        let status = snapshot.lock().await.clone();
        assert_eq!(status.state, SubscriptionState::Exhausted);
        assert_eq!(status.last_reason_code, "endpoint_unavailable");
        assert!(status.desired_running);
        let payload = health_payload(
            &AppConfig::default(),
            25294,
            0,
            json!({}),
            json!({}),
            &[status],
            GitMonitorLifecycleCounts::default(),
        );
        assert_eq!(payload["ok"], Value::Bool(false));
        assert_eq!(payload["subscriptions"]["degraded"], Value::Bool(true));
    }

    #[tokio::test]
    async fn stopping_an_already_finished_subscription_worker_is_stable() {
        let config = Arc::new(subscription_test_config());
        let snapshot = Arc::new(Mutex::new(SubscriptionSnapshot::new(&config)));
        let (cancel, _receiver) = watch::channel(false);
        snapshot
            .lock()
            .await
            .transition(SubscriptionState::Exhausted, "retry_exhausted");
        let worker = tokio::spawn(async {});
        tokio::task::yield_now().await;
        assert!(worker.is_finished());
        let registry: SharedSubscriptionRegistry = Arc::new(RwLock::new(BTreeMap::new()));
        registry.write().await.insert(
            config.name.clone(),
            SubscriptionEntry {
                config,
                snapshot: snapshot.clone(),
                cancel,
                worker: Some(worker),
            },
        );

        assert_eq!(
            stop_subscription_entry(&registry, "workflow-gate")
                .await
                .expect("stop succeeds"),
            "stopped"
        );
        let status = snapshot.lock().await.clone();
        assert_eq!(status.state, SubscriptionState::Stopped);
        assert!(!status.desired_running);
        assert_eq!(status.last_reason_code, "stopped");
        assert_eq!(
            stop_subscription_entry(&registry, "workflow-gate")
                .await
                .expect("second stop succeeds"),
            "already_stopped"
        );
    }

    #[test]
    fn discord_token_shadow_warning_names_env_var_without_leaking_value() {
        let warning = discord_token_shadow_warning("CLAWHIP_DISCORD_BOT_TOKEN");

        assert!(warning.contains("CLAWHIP_DISCORD_BOT_TOKEN"));
        assert!(warning.contains("token_source: env"));
        // The diagnostic must describe precedence only, never the secret value.
        assert!(!warning.to_lowercase().contains("config-token"));
        assert!(!warning.to_lowercase().contains("env-token"));
    }

    #[tokio::test]
    async fn source_failure_alert_defaults_to_alert_format_and_default_channel_routing() {
        let event =
            source_failure_alert_event("cron", "EOF while parsing a value at line 1 column 0");

        assert_eq!(event.kind, "custom");
        assert_eq!(event.channel, None);
        assert_eq!(event.format, Some(MessageFormat::Alert));
        assert_eq!(event.payload["source_name"], Value::from("cron"));
        assert_eq!(event.payload["health_status"], Value::from("degraded"));
        assert!(
            event.payload["message"]
                .as_str()
                .is_some_and(|message| message.contains("source 'cron' stopped"))
        );

        let mut config = AppConfig::default();
        config.defaults.channel = Some("default-alerts".into());
        let router = Router::new(Arc::new(config));
        let delivery = router.preview_delivery(&event).await.expect("delivery");

        assert_eq!(
            delivery.target,
            SinkTarget::DiscordChannel("default-alerts".into())
        );
    }

    #[tokio::test]
    async fn spawn_source_allows_cron_source_to_start_with_empty_state_and_emit_job_event() {
        let dir = tempdir().expect("tempdir");
        let state_path = dir.path().join("cron-state.json");
        fs::write(&state_path, "").expect("write invalid cron state");

        let mut config = AppConfig::default();
        config.defaults.channel = Some("default-alerts".into());
        config.cron.jobs.push(CronJob {
            id: "dev-followup".into(),
            schedule: "* * * * *".into(),
            timezone: "UTC".into(),
            enabled: true,
            channel: Some("ops".into()),
            mention: None,
            format: Some(MessageFormat::Alert),
            state_file: None,
            zero_backlog_suppression_ttl_secs: 60 * 60,
            kind: CronJobKind::CustomMessage {
                message: "check open PRs".into(),
            },
        });

        let (tx, mut rx) = mpsc::channel(4);
        spawn_source(CronSource::new(Arc::new(config.clone()), state_path), tx);

        let event = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for cron job event")
            .expect("cron job event");

        assert_eq!(event.kind, "custom");
        assert_eq!(event.channel, Some("ops".into()));
        assert_eq!(event.format, Some(MessageFormat::Alert));
        assert_eq!(event.payload["cron_job_id"], Value::from("dev-followup"));
        assert_eq!(event.payload["cron_timezone"], Value::from("UTC"));

        let router = Router::new(Arc::new(config));
        let delivery = router.preview_delivery(&event).await.expect("delivery");
        assert_eq!(delivery.target, SinkTarget::DiscordChannel("ops".into()));

        let rendered = router
            .render_delivery(&event, &delivery, &crate::render::DefaultRenderer)
            .await
            .expect("rendered event");
        assert!(rendered.contains("check open PRs"));
    }

    #[tokio::test]
    async fn post_event_defers_stale_tool_replay_before_normalization_and_enqueue() {
        let (tx, mut rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };
        let event = IncomingEvent {
            kind: "tool.post".into(),
            channel: None,
            mention: None,
            format: None,
            template: None,
            payload: json!({
                "first_seen_at": stale_rfc3339(),
                "tool": "codex",
                "summary": "old replay"
            }),
        };

        let response = post_event(State(state), Json(event)).await.into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let response_json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(response_json["ok"], json!(true));
        assert_eq!(response_json["type"], json!("tool.post"));
        assert_eq!(response_json["deferred"], json!(true));
        assert_eq!(response_json["quarantined"], json!(true));
        assert_eq!(response_json["reason"], json!(STALE_NATIVE_REPLAY_REASON));
        assert!(rx.try_recv().is_err(), "stale replay should not enqueue");
    }

    #[tokio::test]
    async fn post_event_preserves_fresh_tool_payload_with_first_seen_at() {
        let (tx, mut rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };
        let event = IncomingEvent {
            kind: "tool.post".into(),
            channel: None,
            mention: None,
            format: None,
            template: None,
            payload: json!({
                "first_seen_at": fresh_rfc3339(),
                "tool": "codex",
                "summary": "fresh"
            }),
        };

        let response = post_event(State(state), Json(event)).await.into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let queued = rx.recv().await.expect("queued event");
        assert_eq!(queued.kind, "tool.post");
    }

    #[tokio::test]
    async fn post_event_returns_event_id_and_preserves_normalized_metadata() {
        let (tx, mut rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };
        let event = IncomingEvent::agent_started(
            "worker-1".into(),
            Some("sess-123".into()),
            Some("my-repo".into()),
            None,
            Some("booted".into()),
            None,
            None,
        );

        let response = post_event(State(state), Json(event)).await.into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let response_json: Value = serde_json::from_slice(&body).unwrap();
        let event_id = response_json["event_id"].as_str().unwrap();
        assert!(!event_id.is_empty());
        assert_eq!(response_json["type"], Value::from("agent.started"));

        let queued = rx.recv().await.unwrap();
        assert_eq!(queued.payload["event_id"], Value::from(event_id));
        assert_eq!(queued.payload["correlation_id"], Value::from("sess-123"));
        assert!(
            queued
                .payload
                .get("first_seen_at")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
        );
    }

    #[tokio::test]
    async fn discord_watch_nudge_intent_ingress_is_local_only_without_enqueueing() {
        let (tx, mut rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = accept_event(
            &state,
            IncomingEvent {
                kind: "discord-watch.nudge-intent".into(),
                channel: Some("must-not-route".into()),
                mention: None,
                format: None,
                template: None,
                payload: json!({
                    "id": "intent-1",
                    "created_at_ms": 1000,
                    "reasons": ["t3-channel-backlog"],
                    "source_channel_id": "fixture-general",
                    "source_channel_name": "general",
                    "nudge_target_channel_id": "fixture-nudge-target",
                    "content": "UltraWorkers: <#fixture-general> / general 스윕하라.",
                    "local_only": true
                }),
            },
        )
        .await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(
            timeout(Duration::from_millis(25), rx.recv()).await.is_err(),
            "local nudge intents must not enter generic Discord dispatch routing"
        );
    }

    #[tokio::test]
    async fn discord_watch_message_create_writes_local_intent_without_enqueueing() {
        let (tx, mut rx) = mpsc::channel(1);
        let dir = tempdir().expect("tempdir");
        let intents = dir.path().join("discord-watch-intents.jsonl");
        let mut config = AppConfig::default();
        config.discord_watch.enabled = true;
        config.discord_watch.gaebal_gajae_user_id = "fixture-gaebal".into();
        config.discord_watch.watched_channels = vec![crate::config::DiscordWatchChannel {
            id: "fixture-general".into(),
            name: "general".into(),
        }];
        config.discord_watch.owner_user_ids = vec!["owner".into()];
        config.discord_watch.state_file = Some(dir.path().join("discord-watch-state.json"));
        config.discord_watch.intent_file = Some(intents.clone());
        let state = AppState {
            config: Arc::new(config),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: dir.path().join("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = accept_event(
            &state,
            IncomingEvent {
                kind: "discord.message-create".into(),
                channel: Some("dm".into()),
                mention: None,
                format: None,
                template: None,
                payload: json!({
                    "message_id": "dm1",
                    "channel_id": "dm",
                    "channel_name": "owner-dm",
                    "author_id": "owner",
                    "content": "please sweep",
                    "mentions": [],
                    "direct_message": true,
                    "author_is_owner": false,
                    "timestamp_ms": 1000
                }),
            },
        )
        .await;

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(
            timeout(Duration::from_millis(25), rx.recv()).await.is_err(),
            "discord watch ingress must not enqueue for live dispatch"
        );
        let jsonl = fs::read_to_string(intents).expect("intent jsonl");
        assert!(
            jsonl.contains("\"local_only\":true"),
            "intent must be persisted as local-only JSONL"
        );
    }

    #[tokio::test]
    async fn discord_watch_local_intent_write_failure_rejects_without_enqueueing() {
        let (tx, mut rx) = mpsc::channel(1);
        let dir = tempdir().expect("tempdir");
        let mut config = AppConfig::default();
        config.discord_watch.enabled = true;
        config.discord_watch.gaebal_gajae_user_id = "fixture-gaebal".into();
        config.discord_watch.watched_channels = vec![crate::config::DiscordWatchChannel {
            id: "fixture-general".into(),
            name: "general".into(),
        }];
        config.discord_watch.owner_user_ids = vec!["owner".into()];
        config.discord_watch.state_file = Some(dir.path().join("discord-watch-state.json"));
        config.discord_watch.intent_file = Some(dir.path().to_path_buf());
        let state = AppState {
            config: Arc::new(config),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: dir.path().join("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = accept_event(
            &state,
            IncomingEvent {
                kind: "discord.message-create".into(),
                channel: Some("dm".into()),
                mention: None,
                format: None,
                template: None,
                payload: json!({
                    "message_id": "dm1",
                    "channel_id": "dm",
                    "channel_name": "owner-dm",
                    "author_id": "owner",
                    "content": "please sweep",
                    "mentions": [],
                    "direct_message": true,
                    "author_is_owner": false,
                    "timestamp_ms": 1000
                }),
            },
        )
        .await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            timeout(Duration::from_millis(25), rx.recv()).await.is_err(),
            "failed local intent writes must not fall through to dispatch"
        );
    }

    #[tokio::test]
    async fn discord_watch_serializes_concurrent_threshold_updates() {
        let (tx, mut rx) = mpsc::channel(5);
        let dir = tempdir().expect("tempdir");
        let intents = dir.path().join("discord-watch-intents.jsonl");
        let mut config = AppConfig::default();
        config.discord_watch.enabled = true;
        config.discord_watch.gaebal_gajae_user_id = "fixture-gaebal".into();
        config.discord_watch.watched_channels = vec![crate::config::DiscordWatchChannel {
            id: "fixture-general".into(),
            name: "general".into(),
        }];
        config.discord_watch.global_cooldown_ms = 0;
        config.discord_watch.channel_cooldown_ms = 0;
        config.discord_watch.state_file = Some(dir.path().join("discord-watch-state.json"));
        config.discord_watch.intent_file = Some(intents.clone());
        let gaebal = config.discord_watch.gaebal_gajae_user_id.clone();
        let state = AppState {
            config: Arc::new(config),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: dir.path().join("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let event = |id: &str| IncomingEvent {
            kind: "discord.message-create".into(),
            channel: Some("fixture-general".into()),
            mention: None,
            format: None,
            template: None,
            payload: json!({
                "message_id": id,
                "channel_id": "fixture-general",
                "channel_name": "general",
                "author_id": "user",
                "content": format!("<@{gaebal}>"),
                "mentions": [gaebal.as_str()],
                "direct_message": false,
                "author_is_owner": false,
                "timestamp_ms": 1000
            }),
        };

        let (r1, r2, r3, r4, r5) = tokio::join!(
            accept_event(&state, event("m1")),
            accept_event(&state, event("m2")),
            accept_event(&state, event("m3")),
            accept_event(&state, event("m4")),
            accept_event(&state, event("m5")),
        );
        for response in [r1, r2, r3, r4, r5] {
            assert_eq!(response.status(), StatusCode::ACCEPTED);
        }

        assert!(
            timeout(Duration::from_millis(25), rx.recv()).await.is_err(),
            "discord watch ingress must remain local-only under concurrency"
        );
        let jsonl = fs::read_to_string(intents).expect("intent jsonl");
        assert_eq!(jsonl.lines().count(), 1);
        assert!(jsonl.contains("t1-pending-mentions"));
    }

    #[tokio::test]
    async fn post_native_hook_observability_counts_accepted_event() {
        let repo = git_repo();
        let payload = native_payload(repo.path(), "SessionStart");
        let (tx, mut rx) = mpsc::channel(1);
        let observability = new_shared_native_hook_observability();
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: observability.clone(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = post_native_hook(State(state), Json(payload))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let queued = rx.recv().await.expect("queued event");
        assert_eq!(queued.kind, "session.started");

        let snapshot = snapshot_shared(&observability);
        assert_eq!(snapshot["totals"]["received"], json!(1));
        assert_eq!(snapshot["totals"]["normalized"], json!(1));
        assert_eq!(snapshot["recent_groups"][0]["provider"], json!("codex"));
    }

    #[tokio::test]
    async fn post_native_hook_observability_counts_rejected_event() {
        let (tx, _rx) = mpsc::channel(1);
        let observability = new_shared_native_hook_observability();
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: observability.clone(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };
        let payload = json!({"provider": "codex", "event_name": "Bogus"});

        let response = post_native_hook(State(state), Json(payload))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let snapshot = snapshot_shared(&observability);
        assert_eq!(snapshot["totals"]["received"], json!(1));
        assert_eq!(snapshot["totals"]["dropped"], json!(1));
        assert_eq!(snapshot["reasons"]["normalization_failed"], json!(1));
    }

    #[tokio::test]
    async fn post_native_hook_observability_counts_non_git_drop() {
        let (tx, mut rx) = mpsc::channel(1);
        let observability = new_shared_native_hook_observability();
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: observability.clone(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };
        let dir = tempdir().expect("tempdir");
        let payload = json!({
            "provider": "codex",
            "event_name": "SessionStart",
            "directory": dir.path(),
            "event_payload": {}
        });

        let response = post_native_hook(State(state), Json(payload))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(rx.try_recv().is_err());

        let snapshot = snapshot_shared(&observability);
        assert_eq!(snapshot["totals"]["received"], json!(1));
        assert_eq!(snapshot["totals"]["normalized"], json!(1));
        assert_eq!(snapshot["totals"]["dropped"], json!(1));
        assert_eq!(snapshot["reasons"]["non_git"], json!(1));
    }

    #[tokio::test]
    async fn post_native_hook_observability_counts_stale_defer() {
        let repo = git_repo();
        let mut payload = native_payload(repo.path(), "PostToolUse");
        payload
            .as_object_mut()
            .unwrap()
            .insert("timestamp".into(), Value::String(stale_rfc3339()));
        let (tx, mut rx) = mpsc::channel(1);
        let observability = new_shared_native_hook_observability();
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: observability.clone(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = post_native_hook(State(state), Json(payload))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(rx.try_recv().is_err());

        let snapshot = snapshot_shared(&observability);
        assert_eq!(snapshot["totals"]["received"], json!(1));
        assert_eq!(snapshot["totals"]["normalized"], json!(1));
        assert_eq!(snapshot["totals"]["deferred"], json!(1));
        assert_eq!(snapshot["reasons"]["stale_replay"], json!(1));
    }

    #[tokio::test]
    async fn post_native_hook_accepts_codex_payload_and_queues_normalized_event() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("clawhip");
        std::fs::create_dir_all(&repo).expect("create repo");
        let git = std::process::Command::new("git")
            .args(["init"])
            .current_dir(&repo)
            .output()
            .expect("git init");
        assert!(
            git.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&git.stderr)
        );
        let (tx, mut rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };
        let payload = json!({
            "provider": "codex",
            "event_name": "SessionStart",
            "directory": repo,
            "cwd": repo,
            "event_payload": {
                "session_id": "sess-65",
                "cwd": repo
            }
        });

        let response = post_native_hook(State(state), Json(payload))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let response_json: Value = serde_json::from_slice(&body).unwrap();
        let event_id = response_json["event_id"].as_str().unwrap();
        assert!(!event_id.is_empty());
        assert_eq!(response_json["type"], Value::from("session.started"));

        let queued = rx.recv().await.unwrap();
        assert_eq!(queued.kind, "session.started");
        assert_eq!(queued.payload["tool"], Value::from("codex"));
        assert_eq!(queued.payload["session_id"], Value::from("sess-65"));
        assert_eq!(queued.payload["event_id"], Value::from(event_id));
    }

    #[tokio::test]
    async fn post_native_hook_queues_ask_tool_as_session_blocked() {
        let repo = git_repo();
        let mut payload = native_payload(repo.path(), "PreToolUse");
        payload["provider"] = json!("claude-code");
        payload["event_payload"]["tool_name"] = json!("askuserquestion");
        payload["event_payload"]["tool_input"] = json!({
            "question": "Need operator approval?\nDo not dump the full transcript."
        });

        let (response_json, mut rx) = post_native_payload(payload).await;
        assert_eq!(response_json["ok"], json!(true));
        assert_eq!(response_json["type"], json!("session.blocked"));

        let queued = rx.recv().await.expect("queued event");
        assert_eq!(queued.kind, "session.blocked");
        assert_eq!(queued.payload["tool"], json!("claude-code"));
        assert_eq!(queued.payload["agent_name"], json!("claude-code"));
        assert_eq!(queued.payload["route_key"], json!("question.requested"));
        assert_eq!(
            queued.payload["summary"],
            json!("Need operator approval? Do not dump the full transcript.")
        );
        assert_eq!(queued.payload["event_payload"]["redacted"], json!(true));
        assert!(queued.payload["event_payload"].get("tool_input").is_none());
    }

    #[tokio::test]
    async fn post_native_hook_rejects_unsupported_event() {
        let (tx, _rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };
        let payload = json!({
            "provider": "claude-code",
            "event_name": "Notification",
            "directory": "/repo/clawhip",
            "event_payload": {}
        });

        let response = post_native_hook(State(state), Json(payload))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let response_json: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            response_json["error"]
                .as_str()
                .is_some_and(|error| error.contains("unsupported native hook event"))
        );
    }

    #[tokio::test]
    async fn post_native_hook_defers_stale_payloads_from_all_trusted_timestamp_paths() {
        let repo = git_repo();
        let cases = [
            vec!["event_timestamp"],
            vec!["timestamp"],
            vec!["observed_at"],
            vec!["created_at"],
            vec!["event_payload", "event_timestamp"],
            vec!["event_payload", "timestamp"],
        ];

        for path in cases {
            let mut payload = native_payload(repo.path(), "PostToolUse");
            insert_timestamp_at_path(&mut payload, &path, stale_rfc3339());

            let (response_json, mut rx) = post_native_payload(payload).await;
            assert_eq!(response_json["ok"], json!(true));
            assert_eq!(response_json["type"], json!("tool.post"));
            assert_eq!(response_json["deferred"], json!(true));
            assert_eq!(response_json["quarantined"], json!(true));
            assert_eq!(response_json["reason"], json!(STALE_NATIVE_REPLAY_REASON));
            assert!(
                rx.try_recv().is_err(),
                "stale payload at {path:?} should not enqueue"
            );
        }
    }

    #[tokio::test]
    async fn post_native_hook_defers_all_replay_sensitive_native_kinds() {
        let repo = git_repo();
        let cases = [
            ("PreToolUse", "tool.pre"),
            ("PostToolUse", "tool.post"),
            ("UserPromptSubmit", "session.prompt-submitted"),
            ("Stop", "session.stopped"),
        ];

        for (event_name, expected_kind) in cases {
            let mut payload = native_payload(repo.path(), event_name);
            payload
                .as_object_mut()
                .unwrap()
                .insert("timestamp".into(), Value::String(stale_rfc3339()));

            let (response_json, mut rx) = post_native_payload(payload).await;
            assert_eq!(response_json["type"], json!(expected_kind));
            assert_eq!(response_json["deferred"], json!(true));
            assert!(
                rx.try_recv().is_err(),
                "{expected_kind} stale replay should not enqueue"
            );
        }
    }

    #[tokio::test]
    async fn post_native_hook_stale_session_started_still_enqueues() {
        let repo = git_repo();
        let mut payload = native_payload(repo.path(), "SessionStart");
        payload
            .as_object_mut()
            .unwrap()
            .insert("timestamp".into(), Value::String(stale_rfc3339()));

        let (response_json, mut rx) = post_native_payload(payload).await;
        assert_eq!(response_json["type"], json!("session.started"));
        assert!(response_json.get("deferred").is_none());
        let queued = rx.recv().await.expect("queued event");
        assert_eq!(queued.kind, "session.started");
    }

    #[tokio::test]
    async fn post_native_hook_preserves_fresh_timestamped_tool_post() {
        let repo = git_repo();
        let mut payload = native_payload(repo.path(), "PostToolUse");
        payload
            .as_object_mut()
            .unwrap()
            .insert("timestamp".into(), Value::String(fresh_rfc3339()));

        let (response_json, mut rx) = post_native_payload(payload).await;
        assert_eq!(response_json["type"], json!("tool.post"));
        assert!(response_json["event_id"].as_str().is_some());
        let queued = rx.recv().await.expect("queued event");
        assert_eq!(queued.kind, "tool.post");
    }

    #[tokio::test]
    async fn post_native_hook_preserves_timestampless_tool_post() {
        let repo = git_repo();
        let payload = native_payload(repo.path(), "PostToolUse");

        let (response_json, mut rx) = post_native_payload(payload).await;
        assert_eq!(response_json["type"], json!("tool.post"));
        assert!(response_json["event_id"].as_str().is_some());
        let queued = rx.recv().await.expect("queued event");
        assert_eq!(queued.kind, "tool.post");
    }

    #[tokio::test]
    async fn post_native_hook_invalid_timestamp_enqueues() {
        let repo = git_repo();
        let mut payload = native_payload(repo.path(), "PostToolUse");
        payload
            .as_object_mut()
            .unwrap()
            .insert("timestamp".into(), Value::String("not-a-time".into()));

        let (response_json, mut rx) = post_native_payload(payload).await;
        assert_eq!(response_json["type"], json!("tool.post"));
        assert!(response_json.get("deferred").is_none());
        let queued = rx.recv().await.expect("queued event");
        assert_eq!(queued.kind, "tool.post");
    }

    #[tokio::test]
    async fn post_native_hook_does_not_treat_stop_context_last_prompt_at_as_event_timestamp() {
        let repo = git_repo();
        let mut payload = native_payload(repo.path(), "Stop");
        payload.as_object_mut().unwrap().insert(
            "stop_context".into(),
            json!({ "last_prompt_at": stale_rfc3339() }),
        );

        let (response_json, mut rx) = post_native_payload(payload).await;
        assert_eq!(response_json["type"], json!("session.stopped"));
        assert!(response_json.get("deferred").is_none());
        let queued = rx.recv().await.expect("queued event");
        assert_eq!(queued.kind, "session.stopped");
    }

    #[tokio::test]
    async fn post_native_hook_accepts_but_drops_non_git_payloads_before_enqueue() {
        let (tx, mut rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };
        let dir = tempdir().expect("tempdir");
        let payload = json!({
            "provider": "codex",
            "event_name": "SessionStart",
            "directory": dir.path(),
            "event_payload": {},
            "normalization_outcome": NATIVE_NON_GIT_OUTCOME
        });

        let response = post_native_hook(State(state), Json(payload))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let response_json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(response_json["ok"], json!(true));
        assert_eq!(response_json["dropped"], json!(true));
        assert_eq!(response_json["reason"], json!(NATIVE_NON_GIT_OUTCOME));
        assert!(rx.try_recv().is_err(), "non-git payload should not enqueue");
    }

    #[serial]
    #[tokio::test]
    async fn list_tmux_returns_registered_sessions_with_metadata() {
        // Use a stub tmux binary that reports issue-105 as a live session so
        // the registration is not pruned by the orphaned-dynamic-cleanup path.
        let stub = std::env::temp_dir().join(format!(
            "clawhip-test-tmux-stub-list-{}",
            std::process::id()
        ));
        tokio::fs::write(
            &stub,
            "#!/bin/sh\nif [ \"$1\" = \"list-sessions\" ]; then echo 'issue-105'; exit 0; fi\nif [ \"$1\" = \"has-session\" ]; then exit 0; fi\nexit 0\n",
        )
        .await
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))
                .await
                .unwrap();
        }
        // Safety: set_var/remove_var are safe in single-threaded test context.
        let prior_tmux_bin = std::env::var("CLAWHIP_TMUX_BIN").ok();
        unsafe {
            std::env::set_var("CLAWHIP_TMUX_BIN", &stub);
        }
        let (tx, _rx) = mpsc::channel(1);
        let registry: SharedTmuxRegistry = Arc::new(RwLock::new(HashMap::new()));
        registry.write().await.insert(
            "issue-105".into(),
            RegisteredTmuxSession {
                session: "issue-105".into(),
                channel: Some("alerts".into()),
                mention: Some("<@123>".into()),
                routing: RoutingMetadata::default(),
                keywords: vec!["error".into()],
                keyword_window_secs: 30,
                stale_minutes: 15,
                format: None,
                registered_at: "2026-04-02T00:00:00Z".into(),
                registration_source: RegistrationSource::CliWatch,
                parent_process: Some(ParentProcessInfo {
                    pid: 4242,
                    name: Some("codex".into()),
                }),
                registration_generation: 0,
                active_wrapper_monitor: false,
                lane: None,
            },
        );
        registry.write().await.insert(
            "stale-wrapper".into(),
            ownerless_tmux_registration("stale-wrapper"),
        );

        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: registry.clone(),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = list_tmux(State(state)).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let response_json: Value = serde_json::from_slice(&body).unwrap();
        let registrations = response_json.as_array().unwrap();
        assert_eq!(registrations.len(), 1);
        assert_eq!(registrations[0]["session"], Value::from("issue-105"));
        assert_eq!(
            registrations[0]["registration_source"],
            Value::from("cli-watch")
        );
        assert_eq!(
            registrations[0]["registered_at"],
            Value::from("2026-04-02T00:00:00Z")
        );
        assert_eq!(registrations[0]["parent_process"]["pid"], Value::from(4242));
        assert_eq!(
            registrations[0]["parent_process"]["name"],
            Value::from("codex")
        );
        assert!(!registry.read().await.contains_key("stale-wrapper"));
        // Safety: single-threaded test context; restore prior env state.
        unsafe {
            match &prior_tmux_bin {
                Some(v) => std::env::set_var("CLAWHIP_TMUX_BIN", v),
                None => std::env::remove_var("CLAWHIP_TMUX_BIN"),
            }
        }
        let _ = tokio::fs::remove_file(&stub).await;
    }

    #[tokio::test]
    async fn update_status_returns_no_pending_when_empty() {
        let (tx, _rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = update_status(State(state)).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["pending"], Value::Bool(false));
        assert_eq!(json["current_version"], Value::String(VERSION.to_string()));
    }

    #[tokio::test]
    async fn update_status_returns_pending_when_set() {
        let (tx, _rx) = mpsc::channel(1);
        let pending = update::new_shared_pending_update();
        *pending.write().await = Some(update::PendingUpdate {
            current_version: "0.5.4".into(),
            latest_version: "0.6.0".into(),
            release_url: "https://github.com/Yeachan-Heo/clawhip/releases/tag/v0.6.0".into(),
            detected_at: "2026-04-07T00:00:00Z".into(),
        });

        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: pending,
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = update_status(State(state)).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["pending"], Value::Bool(true));
        assert_eq!(json["latest_version"], Value::from("0.6.0"));
        assert_eq!(json["current_version"], Value::from("0.5.4"));
    }

    #[tokio::test]
    async fn approve_returns_error_when_no_pending_update() {
        let (tx, _rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = approve_update(State(state)).await.into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ok"], Value::Bool(false));
        assert!(
            json["error"]
                .as_str()
                .unwrap()
                .contains("no pending update")
        );
    }

    #[tokio::test]
    async fn dismiss_clears_pending_update() {
        let (tx, _rx) = mpsc::channel(1);
        let pending = update::new_shared_pending_update();
        *pending.write().await = Some(update::PendingUpdate {
            current_version: "0.5.4".into(),
            latest_version: "0.6.0".into(),
            release_url: "https://example.com".into(),
            detected_at: "2026-04-07T00:00:00Z".into(),
        });

        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: pending.clone(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = dismiss_update(State(state)).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ok"], Value::Bool(true));
        assert_eq!(json["dismissed_version"], Value::from("0.6.0"));
        assert!(pending.read().await.is_none());
    }

    #[tokio::test]
    async fn dismiss_returns_error_when_no_pending_update() {
        let (tx, _rx) = mpsc::channel(1);
        let state = AppState {
            config: Arc::new(AppConfig::default()),
            port: 25294,
            tx,
            tmux_registry: Arc::new(RwLock::new(HashMap::new())),
            pending_update: update::new_shared_pending_update(),
            native_observability: new_shared_native_hook_observability(),
            cron_state_path: PathBuf::from("cron-state.json"),
            discord_watch_lock: Arc::new(Mutex::new(())),
            github_webhook: Arc::default(),
            subscriptions: Arc::new(RwLock::new(BTreeMap::new())),
            git_monitor_diagnostics: new_shared_git_monitor_diagnostics(),
            gjc: test_gjc_plane(),
            gjc_store: None,
            gjc_reconciler: None,
        };

        let response = dismiss_update(State(state)).await.into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ok"], Value::Bool(false));
    }

    #[tokio::test]
    async fn gjc_handlers_fail_closed_and_validate_before_transport() {
        let (state, _rx) = native_hook_test_state();

        // Capabilities surface is honest about the missing transport.
        let response = gjc_capabilities(
            SubscriptionControlRequest,
            State(state.clone()),
            Query(std::collections::HashMap::new()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body["transport_implemented"], Value::Bool(false));
        assert_eq!(body["capabilities"], json!([]));

        // Legacy configurations without lane reconciliation retain the
        // daemon-CWD control boundary; this test plane has no transport.
        let response = gjc_session_query(
            SubscriptionControlRequest,
            State(state.clone()),
            axum::extract::Path("sess-1".into()),
            Query(std::collections::HashMap::new()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body["error_code"], "transport_unavailable");

        // Local validation runs before the transport check.
        let invalid = crate::gjc::api::PromptDto {
            base: crate::gjc::api::MutationDto {
                session: "sess-1".into(),
                idempotency_key: "short".into(),
                expected_session: None,
                timeout_ms: None,
            },
            prompt: "hello".into(),
        };
        let response = gjc_prompt(
            SubscriptionControlRequest,
            State(state.clone()),
            Json(invalid),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body["error_code"], "invalid_request");

        // Well-formed mutations still fail closed when the session is not
        // enrolled; no daemon-CWD transport is consulted.
        let valid = crate::gjc::api::PromptDto {
            base: crate::gjc::api::MutationDto {
                session: "sess-1".into(),
                idempotency_key: "idem-key-e2e1".into(),
                expected_session: Some("sess-1".into()),
                timeout_ms: None,
            },
            prompt: "hello".into(),
        };
        let response = gjc_prompt(
            SubscriptionControlRequest,
            State(state.clone()),
            Json(valid),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);

        // Receipt lookups require a session before key resolution.
        let response = gjc_command_receipt(
            SubscriptionControlRequest,
            State(state.clone()),
            axum::extract::Path("idem-key-missing".into()),
            Query(std::collections::HashMap::new()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = gjc_command_receipt(
            SubscriptionControlRequest,
            State(state),
            axum::extract::Path("bad key!".into()),
            Query(std::collections::HashMap::new()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn gjc_session_query_uses_enrolled_external_worktree() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (mut sink, mut stream) = websocket.split();
            sink.send(tokio_tungstenite::tungstenite::Message::text(
                r#"{"type":"hello","connectionId":"external-query"}"#,
            ))
            .await
            .unwrap();
            let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(request))) =
                stream.next().await
            else {
                return;
            };
            let request: Value = serde_json::from_str(request.as_ref()).unwrap();
            sink.send(tokio_tungstenite::tungstenite::Message::text(
                json!({
                    "type": "query_response",
                    "id": request["id"],
                    "ok": true,
                    "result": {
                        "metadata": {
                            "session_id": "external-session",
                            "title": "external lane"
                        }
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();
        });

        let worktree = tempdir().unwrap();
        let sdk_dir = worktree.path().join(".gjc").join("state").join("sdk");
        fs::create_dir_all(&sdk_dir).unwrap();
        let metadata = sdk_dir.join("external-session.json");
        fs::write(
            &metadata,
            json!({
                "version": 1,
                "sessionId": "external-session",
                "url": format!("ws://{address}/"),
                "token": "external-token"
            })
            .to_string(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&metadata, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let lane_state = tempdir().unwrap();
        let store = Arc::new(GjcLaneStore::open(&lane_state.path().join("lanes.json")).unwrap());
        store
            .register_lane(
                &GjcLaneRegistrationRequest {
                    sdk_session_id: "external-session".into(),
                    worktree: Some(worktree.path().display().to_string()),
                    endpoint_generation: None,
                    owner_id: None,
                    pr: None,
                },
                "2026-08-29T00:00:00Z",
            )
            .unwrap();
        let (mut state, _rx) = native_hook_test_state();
        state.gjc_store = Some(store);

        let response = gjc_session_query(
            SubscriptionControlRequest,
            State(state),
            axum::extract::Path("external-session".into()),
            Query(std::collections::HashMap::from([(
                "sections".into(),
                "metadata".into(),
            )])),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body["metadata"]["title"], "external lane");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn gjc_handlers_reject_unbound_and_retired_sessions() {
        let lane_state = tempdir().unwrap();
        let store = Arc::new(GjcLaneStore::open(&lane_state.path().join("lanes.json")).unwrap());
        store
            .register_lane(
                &GjcLaneRegistrationRequest {
                    sdk_session_id: "unbound-session".into(),
                    worktree: None,
                    endpoint_generation: None,
                    owner_id: None,
                    pr: None,
                },
                "2026-08-29T00:00:00Z",
            )
            .unwrap();
        let retired = store
            .register_lane(
                &GjcLaneRegistrationRequest {
                    sdk_session_id: "retired-session".into(),
                    worktree: Some("/tmp/retired-worktree".into()),
                    endpoint_generation: None,
                    owner_id: None,
                    pr: None,
                },
                "2026-08-29T00:00:00Z",
            )
            .unwrap();
        store
            .retire_lane(
                &retired.lane_id,
                retired.revision,
                "test retirement",
                "2026-08-29T00:00:01Z",
            )
            .unwrap();

        let (mut state, _rx) = native_hook_test_state();
        state.gjc_store = Some(store);
        for session in ["unbound-session", "retired-session"] {
            let response = gjc_prompt(
                SubscriptionControlRequest,
                State(state.clone()),
                Json(crate::gjc::api::PromptDto {
                    base: crate::gjc::api::MutationDto {
                        session: session.into(),
                        idempotency_key: format!("idem-{session}-0001"),
                        expected_session: None,
                        timeout_ms: None,
                    },
                    prompt: "hello".into(),
                }),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(body["error_code"], "session_not_found");
        }
    }
}
