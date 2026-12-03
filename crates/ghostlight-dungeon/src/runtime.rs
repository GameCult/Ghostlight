//! One-process runtime: admission, shared inference, the catalog and the
//! timeline registry, served over one router.

use crate::{
    api,
    app_session::AppSessionOwner,
    auth_guard::AuthGuard,
    begin::{Scale, Vaults},
    catalog::Catalog,
    heimdall::{HeimdallClient, HeimdallPort},
    idunn_health::{
        IDUNN_RUNTIME_CANDIDATE_BIND_ENVIRONMENT, ProcessWriteLeaseGuard, RuntimePresencePublisher,
        TARGET as GHOSTLIGHT_TARGET,
    },
    session_refresh::run_refresh_loop,
    state_layout::{admitted_runtime_root, prepare_admitted_state_layout},
    timelines::{Shared, Timelines},
};
use anyhow::{Context, bail, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;
use cultnet_rs::{
    CultNetMessage, CultNetWireContract, GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA,
    decode_cultnet_message_from_slice, encode_cultnet_message_to_vec,
};
use ghostlight::{
    ConnectorBinding, ControllerModels, ControllerWorkCustody, InferencePort, open_inference,
};
use serde_json::{Value, json};
use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore, mpsc};
use tracing_subscriber::EnvFilter;

const CULTNET_SNAPSHOT_BODY_LIMIT: usize = 16 * 1024;
const PROXY_HEADERS: [&str; 5] = [
    "x-real-ip",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "forwarded",
];
const CONNECTOR_ADDRESS_ENVIRONMENT: &str = "GHOSTLIGHT_CONNECTOR_ADDR";
/// The credential path Idunn hands the workload: the operator binding's
/// `[workload.secret_files]` entry of this name becomes a systemd credential
/// and this variable holds the path of the loaded file, never its bytes.
const CONNECTOR_KEY_FILE_ENVIRONMENT: &str = "GHOSTLIGHT_CONNECTOR_KEY_FILE";
const CONNECTOR_CALLER: &str = "ghostlight";

#[derive(Clone)]
pub(crate) struct RuntimeHealthOwner {
    publisher: Arc<Mutex<RuntimePresencePublisher>>,
    write_lease: Arc<ProcessWriteLeaseGuard>,
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) catalog: Arc<Mutex<Catalog>>,
    pub(crate) timelines: Arc<Timelines>,
    pub(crate) vaults: Arc<dyn Vaults>,
    pub(crate) scale: Arc<Scale>,
    pub(crate) sessions: Arc<Mutex<AppSessionOwner>>,
    pub(crate) heimdall: Arc<dyn HeimdallPort>,
    pub(crate) auth: Arc<AuthGuard>,
    pub(crate) runtime_id: String,
    pub(crate) runtime_health: Option<RuntimeHealthOwner>,
    pub(crate) fatal: mpsc::UnboundedSender<String>,
}

struct ProductionAdmission {
    health: RuntimePresencePublisher,
    write_lease: ProcessWriteLeaseGuard,
}

/// The connector binding the Dungeon opens its one inference port with. Only
/// the path of the key's credential file is read here; the one connector port
/// opens the file.
fn connector_binding() -> anyhow::Result<ConnectorBinding> {
    let endpoint = std::env::var(CONNECTOR_ADDRESS_ENVIRONMENT)
        .with_context(|| format!("{CONNECTOR_ADDRESS_ENVIRONMENT} is required"))?
        .parse()
        .with_context(|| format!("{CONNECTOR_ADDRESS_ENVIRONMENT} is not a socket address"))?;
    let key_path = std::env::var_os(CONNECTOR_KEY_FILE_ENVIRONMENT)
        .map(PathBuf::from)
        .with_context(|| format!("{CONNECTOR_KEY_FILE_ENVIRONMENT} is required"))?;
    ensure!(
        key_path.is_absolute(),
        "{CONNECTOR_KEY_FILE_ENVIRONMENT} is not an absolute path"
    );
    Ok(ConnectorBinding {
        endpoint,
        key_path,
        caller_runtime_id: CONNECTOR_CALLER.into(),
    })
}

/// The model each lane runs on, from env over the defaults the rulings set
/// (dungeon-models-dm-opus): Opus for the play table (the DM) and the narrator (the projector),
/// Sonnet for the NPC Personas and the elaborator (which also
/// seeds), Haiku for the interpreter and the operational agent.
fn lane_models() -> (ControllerModels, String) {
    lane_models_from(|name| std::env::var(name).ok())
}

fn lane_models_from(read: impl Fn(&str) -> Option<String>) -> (ControllerModels, String) {
    let lane = |name: &str, default: &str| read(name).unwrap_or_else(|| default.into());
    (
        ControllerModels {
            projector: lane("GHOSTLIGHT_CONTROLLER_PROJECTOR_MODEL", "claude-opus-5-5"),
            persona: lane("GHOSTLIGHT_CONTROLLER_PERSONA_MODEL", "claude-sonnet-5-5"),
            interpreter: lane("GHOSTLIGHT_CONTROLLER_INTERPRETER_MODEL", "claude-haiku-5-5"),
            operational_agent: lane("GHOSTLIGHT_CONTROLLER_OPERATIONAL_MODEL", "claude-haiku-5-5"),
            elaborator: lane("GHOSTLIGHT_CONTROLLER_ELABORATOR_MODEL", "claude-sonnet-5-5"),
        },
        lane("GHOSTLIGHT_PLAY_MODEL", "claude-opus-5-5"),
    )
}

/// The one routed inference port every timeline and lane shares.
fn open_shared() -> anyhow::Result<Shared> {
    let (models, play_model) = lane_models();
    let mut all: Vec<&str> = models.each().to_vec();
    all.push(&play_model);
    let inference: Arc<dyn InferencePort> =
        open_inference(Some(connector_binding()?), None, None, None, &all)?;
    Ok(Shared {
        inference,
        models,
        play_model,
        permits: Arc::new(Semaphore::new(configured_controller_concurrency())),
    })
}

/// Sized to the connector's per-caller quota. `Capacity` and `InFlight`
/// refusals are retryable faults, so a pool above that quota degrades to retry.
fn configured_controller_concurrency() -> usize {
    std::env::var("GHOSTLIGHT_CONTROLLER_MAX_CONCURRENT")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value >= 1)
        .unwrap_or(4)
}

pub(crate) fn service_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route(
            "/cultnet/snapshot",
            post(cultnet_snapshot).layer(DefaultBodyLimit::max(CULTNET_SNAPSHOT_BODY_LIMIT)),
        )
        .merge(api::router())
        .merge(crate::page::router())
        .with_state(state)
}

pub(crate) async fn run(state_root_binding: Option<PathBuf>) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();
    let runtime_root = admitted_runtime_root(state_root_binding)?;
    let service_root = runtime_root.join("service");
    // The bound socket is service observation, not configuration. Retain it
    // unopened to application traffic while Warming waits for Idunn's lease.
    let requested_address = candidate_bind()?;
    let listener = tokio::net::TcpListener::bind(requested_address).await?;
    let bound_address = listener.local_addr()?;
    let (fatal, mut fatal_events) = mpsc::unbounded_channel();
    let production_admission = initialize_production_admission(bound_address).await?;
    let dependency_bindings = production_admission
        .as_ref()
        .map(|admission| admission.health.dependency_bindings().clone());
    let runtime_id = match &production_admission {
        Some(admission) => admission.health.runtime_id().to_owned(),
        None => std::env::var("GHOSTLIGHT_RUNTIME_ID")
            .context("GHOSTLIGHT_RUNTIME_ID is required outside managed runtime")?,
    };
    if runtime_id.is_empty() || runtime_id.trim() != runtime_id {
        bail!("GHOSTLIGHT_RUNTIME_ID must be a canonical non-empty identity");
    }

    // Production may bind but not serve its candidate socket, then publish
    // Warming. Catalog, session and timeline state stay unopened until Idunn
    // grants the lease bound to that exact observed process.
    let mut write_lease_guard = None;
    let mut idunn_health = match production_admission {
        Some(ProductionAdmission { health, write_lease }) => {
            write_lease.require_current()?;
            write_lease_guard = Some(write_lease);
            Some(health)
        }
        None => None,
    };

    tokio::task::yield_now().await;
    require_no_runtime_custody_failure(&mut fatal_events)?;
    require_current_write_lease(write_lease_guard.as_ref())?;
    if write_lease_guard.is_none() {
        fs::create_dir_all(&runtime_root)?;
    }
    prepare_admitted_state_layout(&runtime_root)?;
    require_current_write_lease(write_lease_guard.as_ref())?;
    let mut catalog = Catalog::open(runtime_root.join("catalog.cc"))?;
    // A seed runs only in the process that claimed it; any still Seeding was cut off.
    let interrupted = catalog.fail_interrupted_seeds()?;
    if interrupted > 0 {
        tracing::warn!(interrupted, "seeds interrupted by the last shutdown were marked failed");
    }
    let shared = open_shared()?;
    require_no_runtime_custody_failure(&mut fatal_events)?;
    let wrapping_key = std::env::var_os("GHOSTLIGHT_SESSION_WRAPPING_KEY_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| runtime_root.join("secrets/session-wrapping.key"));
    let sessions = AppSessionOwner::open(service_root.join("app-sessions-v2.cc"), wrapping_key)?;
    let odin_endpoint = dependency_bindings
        .as_ref()
        .map(|bindings| bindings.odin_rudp)
        .map(Ok)
        .unwrap_or_else(configured_odin_endpoint)?;
    // Heimdall is discovered through Odin at use and is not an Idunn
    // dependency; loopback-only, non-secret-bearing, app-bound envelopes are
    // enforced regardless.
    let heimdall = Arc::new(HeimdallClient::from_env(&runtime_id, odin_endpoint, None)?);
    require_no_runtime_custody_failure(&mut fatal_events)?;
    let mut state = AppState {
        catalog: Arc::new(Mutex::new(catalog)),
        timelines: Arc::new(Timelines::new(runtime_root.clone(), shared, fatal.clone())),
        vaults: Arc::new(crate::vaults::SnapshotVaults::new(&runtime_root)),
        scale: Arc::new(Scale::from_env()),
        sessions: Arc::new(Mutex::new(sessions)),
        heimdall,
        auth: Arc::default(),
        runtime_id,
        runtime_health: None,
        fatal,
    };
    require_no_runtime_custody_failure(&mut fatal_events)?;
    require_current_write_lease(write_lease_guard.as_ref())?;
    canonical_readiness(&state)
        .await
        .context("runtime is not ready for active signed health")?;
    if let Some(publisher) = idunn_health.as_mut() {
        let write_lease = write_lease_guard
            .as_ref()
            .context("production runtime lost its process write lease")?;
        // Odin refuses Active until it has correlated the lease Idunn just
        // granted; each call is a fresh sequenced message.
        retry_until_deadline(
            || publisher.publish_active(write_lease),
            INITIAL_PRESENCE_RETRY_CADENCE,
            Instant::now() + WRITE_LEASE_WAIT_TIMEOUT,
            "publishing initial active runtime presence",
            Instant::now,
            |duration| tokio::time::sleep(duration),
        )
        .await?;
    }
    require_current_write_lease(write_lease_guard.as_ref())?;
    state.runtime_health = match (idunn_health, write_lease_guard) {
        (Some(publisher), Some(write_lease)) => Some(RuntimeHealthOwner {
            publisher: Arc::new(Mutex::new(publisher)),
            write_lease: Arc::new(write_lease),
        }),
        (None, None) => None,
        _ => bail!("managed runtime health authority is partial"),
    };
    let invite_socket = crate::invite::bind(&crate::invite::socket_path(&runtime_root))?;
    let app = service_router(state.clone());
    tracing::info!(address = %bound_address, "Ghostlight Dungeon serving");
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    );
    tokio::select! {
        result = server => result.context("Ghostlight HTTP server stopped"),
        result = crate::invite::serve(invite_socket, state.catalog.clone()) => {
            result?;
            bail!("invite socket owner stopped while the daemon was serving")
        }
        result = maintain_runtime_health(state.clone()) => {
            result?;
            bail!("runtime readiness owner stopped while the daemon was serving")
        }
        result = run_refresh_loop(&state.sessions, state.heimdall.as_ref()) => {
            result?;
            bail!("app-session refresh owner stopped while the daemon was serving")
        }
        detail = fatal_events.recv() => {
            bail!(
                "runtime custody failed: {}",
                detail.unwrap_or_else(|| "fatal signal channel closed".into())
            )
        }
    }
}

async fn cultnet_snapshot(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Idunn's route observation reaches this daemon straight over loopback and
    // carries no proxy header. nginx sets `X-Real-IP` on every request it
    // forwards, so a request that carries any of these came from the public
    // side and finds no route here, whatever its peer address says.
    if !peer.ip().is_loopback() || PROXY_HEADERS.iter().any(|name| headers.contains_key(*name)) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if headers.get(header::CONTENT_TYPE) != Some(&HeaderValue::from_static("application/msgpack")) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let message_id = match exact_route_observation_message_id(&body) {
        Ok(message_id) => message_id,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let Some(owner) = state.runtime_health.clone() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };

    // Hold the one publisher across readiness observation and signing so a
    // periodic publication cannot age the checked state before this challenge
    // is bound into the signed record.
    let write_lease = owner.write_lease.clone();
    let mut publisher = owner.publisher.clone().lock_owned().await;
    let ready = canonical_readiness(&state).await.is_ok();
    let response = tokio::task::spawn_blocking(move || {
        let response = publisher.route_observation(&message_id, ready, &write_lease)?;
        encode_cultnet_message_to_vec(&response, CultNetWireContract::CultNetSchemaV0)
    })
    .await;
    let Ok(Ok(response)) = response else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/msgpack")],
        response,
    )
        .into_response()
}

fn exact_route_observation_message_id(body: &[u8]) -> anyhow::Result<String> {
    let request = decode_cultnet_message_from_slice(body, CultNetWireContract::CultNetSchemaV0)
        .context("decoding route-observation request")?;
    ensure!(
        encode_cultnet_message_to_vec(&request, CultNetWireContract::CultNetSchemaV0)? == body,
        "route-observation request is not canonical MessagePack"
    );
    let CultNetMessage::SnapshotRequest {
        message_id,
        schema_ids,
        record_keys,
    } = request
    else {
        bail!("route-observation request is not a snapshot request");
    };
    ensure!(
        !message_id.is_empty(),
        "route-observation message id is empty"
    );
    ensure!(
        matches!(
            schema_ids.as_deref(),
            Some([schema_id]) if schema_id == GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA
        ) && matches!(
            record_keys.as_deref(),
            Some([record_key]) if record_key == GHOSTLIGHT_TARGET
        ),
        "route-observation request is not the exact Ghostlight presence record"
    );
    let detail = format!("route-observation:{message_id}");
    ensure!(
        detail.len() <= 512 && !detail.chars().any(char::is_control),
        "route-observation message id cannot be signed canonically"
    );
    Ok(message_id)
}

async fn health(State(state): State<AppState>) -> Response {
    match runtime_readiness(&state).await {
        Ok(health) => Json(health).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"failed","message":error.to_string()})),
        )
            .into_response(),
    }
}

/// The custody every response rests on: the catalog and the session store.
async fn canonical_readiness(state: &AppState) -> anyhow::Result<Value> {
    state
        .catalog
        .lock()
        .await
        .validate_custody()
        .context("catalog is not ready")?;
    state
        .sessions
        .lock()
        .await
        .validate_custody()
        .context("app-session owner is not ready")?;
    Ok(json!({
        "schema":"ghostlight.service_health.v3",
        "status":"ok",
        "updatedAtUtc":Utc::now().to_rfc3339(),
        "runtime":state.runtime_id,
        "commit":option_env!("GHOSTLIGHT_BUILD_COMMIT").unwrap_or("development"),
    }))
}

async fn runtime_readiness(state: &AppState) -> anyhow::Result<Value> {
    let mut health = canonical_readiness(state).await?;
    let opened = state.timelines.opened().await;
    let mut controller_status = "ok";
    let mut play_status = "ok".to_owned();
    for (id, host) in &opened {
        match tokio::time::timeout(Duration::from_millis(100), host.controllers.custody_probe())
            .await
        {
            Ok(Ok(ControllerWorkCustody::Owned { .. })) => {}
            Ok(Ok(ControllerWorkCustody::Uncertain { .. })) | Ok(Err(_)) => {
                controller_status = "degraded";
            }
            Err(_) => controller_status = "busy",
        }
        // A retired unreadable play row is reported, not hidden.
        if let Some(sidecar) = host.play.retired_row_sidecar() {
            play_status = format!("a play-turn row of {id} was retired to {}", sidecar.display());
        }
    }
    if state.timelines.shared().permits.available_permits() == 0 && controller_status == "ok" {
        controller_status = "active";
    }
    health["openTimelines"] = json!(opened.len());
    health["controllerStatus"] = Value::String(controller_status.into());
    health["playStatus"] = Value::String(play_status);
    Ok(health)
}

/// Idunn publishes Expected and starts the unit before it observes the
/// running process on a later tick and publishes the activation. Until then,
/// Odin refuses every Warming presence this daemon publishes. This is the
/// bound both the initial Warming publish retries against and
/// `wait_for_write_lease`'s own timeout.
const WRITE_LEASE_WAIT_TIMEOUT: Duration = Duration::from_secs(120);

/// Matches Muninn's own Warming re-publish cadence while tolerating the same
/// activation-publication gap.
const INITIAL_PRESENCE_RETRY_CADENCE: Duration = Duration::from_secs(2);

/// Retries `attempt` at `cadence` until it returns `Ok` or `deadline` passes,
/// returning the last error once the deadline is reached. `sleep` and `now`
/// are seams so the bounded-retry policy is provable without waiting.
async fn retry_until_deadline<T, Attempt, Sleep, SleepFut>(
    mut attempt: Attempt,
    cadence: Duration,
    deadline: Instant,
    what: &str,
    mut now: impl FnMut() -> Instant,
    mut sleep: Sleep,
) -> anyhow::Result<T>
where
    Attempt: FnMut() -> anyhow::Result<T>,
    Sleep: FnMut(Duration) -> SleepFut,
    SleepFut: std::future::Future<Output = ()>,
{
    loop {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) => {
                tracing::warn!(%error, "{what} failed; retrying");
                if now() >= deadline {
                    return Err(error).context(format!("{what} timed out"));
                }
                sleep(cadence).await;
            }
        }
    }
}

async fn initialize_production_admission(
    bound_endpoint: SocketAddr,
) -> anyhow::Result<Option<ProductionAdmission>> {
    let Some(mut publisher) = RuntimePresencePublisher::from_environment(bound_endpoint)? else {
        return Ok(None);
    };
    // Each `publish_warming()` mints a fresh sequence and timestamp, so a
    // retried publish is a new message Odin evaluates, never a duplicate.
    let warming = retry_until_deadline(
        || publisher.publish_warming(),
        INITIAL_PRESENCE_RETRY_CADENCE,
        Instant::now() + WRITE_LEASE_WAIT_TIMEOUT,
        "publishing initial Warming runtime presence",
        Instant::now,
        |duration| tokio::time::sleep(duration),
    )
    .await?;
    let write_lease = publisher
        .wait_for_write_lease(&warming, WRITE_LEASE_WAIT_TIMEOUT)
        .await
        .with_context(|| {
            format!(
                "waiting for process lease bound to Warming {}",
                warming.canonical_sha256()
            )
        })?;
    Ok(Some(ProductionAdmission {
        health: publisher,
        write_lease,
    }))
}

async fn maintain_runtime_health(state: AppState) -> anyhow::Result<()> {
    let mut interval = tokio::time::interval(Duration::from_secs(10));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        canonical_readiness(&state)
            .await
            .context("runtime is not ready for signed health")?;
        let Some(owner) = state.runtime_health.clone() else {
            continue;
        };
        owner
            .write_lease
            .require_current()
            .context("runtime process write lease is not current")?;
        let mut publisher = owner.publisher.clone().lock_owned().await;
        let published = tokio::task::spawn_blocking(move || {
            publisher.republish_active()?;
            Ok::<(), anyhow::Error>(())
        })
        .await;
        let Ok(result) = published else {
            tracing::warn!("runtime-presence worker panicked; publication will retry");
            continue;
        };
        if let Err(error) = result {
            tracing::warn!(%error, "signed runtime-presence publication failed");
        }
    }
}

fn candidate_bind() -> anyhow::Result<SocketAddr> {
    match std::env::var(IDUNN_RUNTIME_CANDIDATE_BIND_ENVIRONMENT) {
        Ok(value) => value
            .parse()
            .context("Idunn candidate bind is not a socket address"),
        Err(_) => {
            #[cfg(target_os = "linux")]
            bail!("{IDUNN_RUNTIME_CANDIDATE_BIND_ENVIRONMENT} is mandatory on Linux");
            #[cfg(not(target_os = "linux"))]
            return Ok("127.0.0.1:8831".parse()?);
        }
    }
}

fn configured_odin_endpoint() -> anyhow::Result<SocketAddr> {
    std::env::var("GHOSTLIGHT_ODIN_RUDP")
        .context("GHOSTLIGHT_ODIN_RUDP is required")?
        .parse()
        .context("GHOSTLIGHT_ODIN_RUDP is not a socket address")
}

fn require_current_write_lease(lease: Option<&ProcessWriteLeaseGuard>) -> anyhow::Result<()> {
    match lease {
        Some(lease) => lease.require_current(),
        None => Ok(()),
    }
}

fn require_no_runtime_custody_failure(
    failures: &mut mpsc::UnboundedReceiver<String>,
) -> anyhow::Result<()> {
    match failures.try_recv() {
        Ok(detail) => bail!("runtime custody failed before serving: {detail}"),
        Err(mpsc::error::TryRecvError::Empty) => Ok(()),
        Err(mpsc::error::TryRecvError::Disconnected) => {
            bail!("runtime custody signal channel closed before serving")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counts every call and the usage the connector reports, around the real
    /// port, for the live check.
    struct CountingPort {
        inner: Arc<dyn InferencePort>,
        calls: std::sync::atomic::AtomicU64,
        usage: std::sync::Mutex<(u64, u64)>,
    }

    #[async_trait::async_trait]
    impl InferencePort for CountingPort {
        fn prepare(
            &self,
            request: ghostlight::InferenceRequest,
        ) -> Result<ghostlight::PreparedInference, ghostlight::InferenceFault> {
            self.inner.prepare(request)
        }

        async fn infer(
            &self,
            request: ghostlight::PreparedInference,
        ) -> Result<ghostlight::InferenceOutput, ghostlight::InferenceFault> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let output = self.inner.infer(request).await?;
            let seen = serde_json::to_value(&output).unwrap_or_default();
            let mut usage = self.usage.lock().unwrap();
            usage.0 += seen["usage"]["prompt"].as_u64().unwrap_or(0);
            usage.1 += seen["usage"]["completion"].as_u64().unwrap_or(0);
            Ok(output)
        }
    }

    /// Live: Begin on an imported snapshot through the real connector.
    /// `GHOSTLIGHT_LIVE_STATE_ROOT` holds `snapshots/` from `import-vault`,
    /// `GHOSTLIGHT_LIVE_PROFILE` names the profile, and the connector address
    /// and key credential are the daemon's own (`GHOSTLIGHT_CONNECTOR_ADDR`,
    /// `$CREDENTIALS_DIRECTORY/connector-key`). Spends real credit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "live: spends connector credit; run on Yggdrasil under a unit that loads the connector key"]
    async fn live_seeded_begin_reaches_ready_with_a_place_and_people() {
        use crate::{
            begin::{BeginRequest, Scale, begin, tests::principal}, catalog::SeedStatus,
            catalog::Catalog,
            state_layout::prepare_admitted_state_layout,
            timelines::{Shared, Timelines},
        };
        let root = PathBuf::from(std::env::var("GHOSTLIGHT_LIVE_STATE_ROOT").unwrap());
        let profile = std::env::var("GHOSTLIGHT_LIVE_PROFILE").unwrap();
        prepare_admitted_state_layout(&root).unwrap();
        let shared = open_shared().unwrap();
        let counting = Arc::new(CountingPort {
            inner: shared.inference.clone(),
            calls: Default::default(),
            usage: Default::default(),
        });
        let shared = Shared { inference: counting.clone(), ..shared };
        let (fatal, _fatal_events) = mpsc::unbounded_channel();
        let timelines = Timelines::new(root.clone(), shared, fatal);
        let catalog = Arc::new(Mutex::new(Catalog::open(root.join("catalog.cc")).unwrap()));
        let vaults = crate::vaults::SnapshotVaults::new(&root);
        let scale = Arc::new(Scale::from_env());

        let started = Instant::now();
        let begun = begin(
            &catalog,
            &timelines,
            &vaults,
            &scale,
            &principal("live"),
            BeginRequest {
                key: uuid::Uuid::new_v4().to_string(),
                title: "Ghostlight Live".into(),
                name: "Deru".into(),
                brief: None,
                vault: Some(profile.clone()),
                era: None,
                lenses: None,
            },
        )
        .await
        .unwrap();
        println!("LIVE begin returned after {:?}: {}", started.elapsed(), begun.reached);
        let ready = loop {
            let status = catalog.lock().await.seed_status(&begun.timeline).cloned();
            match status {
                None => break started.elapsed(),
                Some(SeedStatus::Failed(reason)) => panic!("the seed failed: {reason}"),
                Some(SeedStatus::Seeding) if started.elapsed() > Duration::from_secs(1800) => {
                    panic!("still seeding after 30 minutes")
                }
                Some(SeedStatus::Seeding) => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        };
        let (calls, usage) = (counting.calls.load(std::sync::atomic::Ordering::SeqCst), *counting.usage.lock().unwrap());
        println!("LIVE ready after {ready:?}; calls={calls} prompt_tokens={} completion_tokens={}", usage.0, usage.1);
        let host = timelines.host(&begun.timeline).await.unwrap();
        // A position is not public on the snapshot; the Debug text names it by
        // the same entity id a place carries.
        let standing = |world: &ghostlight::WorldSnapshot, place: &ghostlight::PlaceSnapshot| -> Vec<String> {
            let at = format!("position: Some({:?})", place.id);
            world.subjects.iter().filter(|subject| format!("{subject:?}").contains(&at)).map(|subject| subject.label.clone()).collect()
        };
        let report = |label: &str, world: &ghostlight::WorldSnapshot| {
            println!("LIVE {label}: phase={:?}", world.phase);
            for place in &world.places {
                println!("LIVE   place {} <- {:?}", place.label, standing(world, place));
            }
            for subject in &world.subjects {
                println!("LIVE   subject {:?} {} qualified={}", subject.kind, subject.label, subject.qualified);
            }
            for row in &world.scale_deficit {
                println!("LIVE   row {:?} target={} qualified={} deficit={}", row.kind, row.target, row.qualified, row.deficit);
            }
        };
        let world = host.world.snapshot().await.unwrap();
        report("after seed", &world);
        assert_eq!(world.phase, ghostlight::WorldPhase::Active);
        let authored = world.places.iter().filter(|place| place.label != "The Commons" && place.label != "Ghostlight Live").count();
        assert!(authored >= 2, "the seed authored places beyond the root and The Commons, got {authored}");
        let person = world.scale_deficit.iter().find(|row| row.kind == ghostlight::SubjectKind::Person).unwrap();
        assert!(person.qualified >= 2, "at least two qualifying people");

        // The first run-ahead sweep, then the world as play would meet it.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let sweep_started = Instant::now();
        while host.sweeping.try_lock().is_err() && sweep_started.elapsed() < Duration::from_secs(1800) {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let (calls, usage) = (counting.calls.load(std::sync::atomic::Ordering::SeqCst), *counting.usage.lock().unwrap());
        println!(
            "LIVE after run-ahead at {:?}: calls={calls} prompt_tokens={} completion_tokens={}",
            started.elapsed(),
            usage.0,
            usage.1
        );
        report("after run-ahead", &host.world.snapshot().await.unwrap());
    }

    #[test]
    fn lanes_default_to_the_ruled_tiers_and_each_reads_its_own_override() {
        let (models, play) = lane_models_from(|_| None);
        assert_eq!(models.projector, "claude-opus-5-5", "the narrator");
        assert_eq!(models.persona, "claude-sonnet-5-5");
        assert_eq!(models.elaborator, "claude-sonnet-5-5");
        assert_eq!(play, "claude-opus-5-5", "the DM");
        assert_eq!(models.interpreter, "claude-haiku-5-5");
        assert_eq!(models.operational_agent, "claude-haiku-5-5");
        for (name, lane) in [
            ("GHOSTLIGHT_CONTROLLER_PROJECTOR_MODEL", 0),
            ("GHOSTLIGHT_CONTROLLER_PERSONA_MODEL", 1),
            ("GHOSTLIGHT_CONTROLLER_INTERPRETER_MODEL", 2),
            ("GHOSTLIGHT_CONTROLLER_OPERATIONAL_MODEL", 3),
            ("GHOSTLIGHT_CONTROLLER_ELABORATOR_MODEL", 4),
            ("GHOSTLIGHT_PLAY_MODEL", 5),
        ] {
            let (models, play) = lane_models_from(|asked| (asked == name).then(|| "override".to_owned()));
            let mut all = models.each().to_vec();
            all.push(&play);
            let overridden: Vec<usize> = all
                .iter()
                .enumerate()
                .filter(|(_, model)| **model == "override")
                .map(|(index, _)| index)
                .collect();
            assert_eq!(overridden, vec![lane], "{name} moves exactly its own lane");
        }
    }

    struct FakeClock {
        now: std::cell::Cell<Instant>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                now: std::cell::Cell::new(Instant::now()),
            }
        }
        fn now(&self) -> Instant {
            self.now.get()
        }
        fn advance(&self, by: Duration) {
            self.now.set(self.now.get() + by);
        }
    }

    #[tokio::test]
    async fn retry_until_deadline_returns_the_first_accepted_value() {
        let clock = FakeClock::new();
        let deadline = clock.now() + Duration::from_secs(120);
        let mut calls = 0;
        let result = retry_until_deadline(
            || {
                calls += 1;
                if calls < 3 {
                    Err(anyhow::anyhow!("refused (attempt {calls})"))
                } else {
                    Ok(format!("accepted on attempt {calls}"))
                }
            },
            Duration::from_secs(2),
            deadline,
            "test publish",
            || clock.now(),
            |cadence| {
                clock.advance(cadence);
                std::future::ready(())
            },
        )
        .await;
        assert_eq!(result.unwrap(), "accepted on attempt 3");
        assert_eq!(calls, 3);
    }

    #[tokio::test]
    async fn retry_until_deadline_fails_with_the_last_error_after_the_window() {
        let clock = FakeClock::new();
        let deadline = clock.now() + Duration::from_secs(10);
        let mut calls = 0;
        let result: anyhow::Result<()> = retry_until_deadline(
            || {
                calls += 1;
                Err(anyhow::anyhow!("refused (attempt {calls})"))
            },
            Duration::from_secs(2),
            deadline,
            "test publish",
            || clock.now(),
            |cadence| {
                clock.advance(cadence);
                std::future::ready(())
            },
        )
        .await;
        let error = result.unwrap_err();
        assert!(format!("{error:#}").contains("test publish timed out"));
        assert!(format!("{error:#}").contains("refused (attempt"));
        assert_eq!(calls, 6);
    }

    /// The connector key is a credential path, never a value: the binding
    /// carries the path Idunn's credential delivered and the caller id, and
    /// nothing else of it.
    #[test]
    fn the_connector_key_is_bound_by_credential_path_only() {
        // SAFETY: the test sets and clears process env it alone reads.
        unsafe {
            std::env::set_var(CONNECTOR_ADDRESS_ENVIRONMENT, "127.0.0.1:7001");
            std::env::set_var(
                CONNECTOR_KEY_FILE_ENVIRONMENT,
                "/run/credentials/idunn-ghostlight-x.service/GHOSTLIGHT_CONNECTOR_KEY_FILE",
            );
        }
        let binding = connector_binding().unwrap();
        assert_eq!(binding.caller_runtime_id, "ghostlight");
        assert_eq!(
            binding.key_path,
            PathBuf::from("/run/credentials/idunn-ghostlight-x.service/GHOSTLIGHT_CONNECTOR_KEY_FILE")
        );
        unsafe {
            std::env::set_var(CONNECTOR_KEY_FILE_ENVIRONMENT, "relative/key");
        }
        assert!(connector_binding().is_err(), "a relative path is no credential");
        unsafe {
            std::env::remove_var(CONNECTOR_KEY_FILE_ENVIRONMENT);
        }
        assert!(connector_binding().is_err(), "no credential path, no binding");
        unsafe {
            std::env::remove_var(CONNECTOR_ADDRESS_ENVIRONMENT);
        }
    }
}
