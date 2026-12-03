//! The Deru API: JSON over HTTPS behind the Heimdall session cookie.
//!
//! Handlers hold no game state and call no model. They read the catalog and
//! the turn record, and every command goes through `begin` or
//! `PlayTable::admit`/`execute`, the only writers.

use crate::{
    auth_guard::{BEGIN_COOKIE, BEGIN_TTL_SECONDS},
    heimdall::AuthBeginReceipt,
    begin::{BeginRequest, begin},
    catalog::SeedStatus,
    run_ahead::{evidence_of, run_ahead},
    waves::run_waves,
    play::{Admission, OpenQuestion, PlayError, PlayRequest, PlayTurnState, PlayTurnView},
    runtime::AppState,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use ghostlight::{CommandId, Lens, VerifiedPrincipalEvidence, WorldPhase};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{convert::Infallible, time::Duration};
use tokio::sync::broadcast;

pub(crate) const COOKIE_NAME: &str = "ghostlight_session";
const BODY_LIMIT: usize = 64 * 1024;

/// What a player sees of a turn that died on its model: one fixed line. The
/// fault's own detail stays in the store and the log.
pub(crate) const PLAY_FAULT_LINE: &str =
    "The storyteller lost the thread and your turn ended. Write again to start a new turn.";

const CONTINUE_HINT: &str =
    "Your last turn did not finish. If nothing arrives, submit an empty message to continue it.";

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/me", get(me))
        .route("/api/timelines", get(timelines))
        .route("/api/vaults", get(vaults))
        .route("/api/begin", post(begin_world))
        .route("/api/play", post(play))
        .route("/api/turn/{timeline}", get(turn))
        .route("/api/turn/{timeline}/stream", get(turn_stream))
        .route("/api/history/{timeline}", get(history))
        .route("/api/auth/begin", post(auth_begin))
        .route("/api/auth/complete", post(auth_complete))
        .route("/api/auth/logout", post(auth_logout))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn refuse(status: StatusCode, message: impl std::fmt::Display) -> Response {
    reply(status, json!({"error": message.to_string()}))
}

fn unauthorized() -> Response {
    refuse(StatusCode::UNAUTHORIZED, "sign in first")
}

/// The refusal of a play on a world that is not Active: 409 with the status
/// the page shows (`seeding`, `failed` with its reason, or `draft`).
fn unplayable(status: &str, reason: Option<&str>) -> Response {
    let error = match status {
        "seeding" => "this world is still being seeded",
        "failed" => "this world's seed did not finish",
        _ => "this world is not active yet",
    };
    reply(StatusCode::CONFLICT, json!({"error": error, "status": status, "reason": reason}))
}

/// The turn as the player sees it: narration, the open question, the refusal
/// of their own act and the fault line. It is derived from the turn record
/// and is display-only; nothing reads it back.
pub(crate) fn turn_view_json(timeline: &str, view: Option<&PlayTurnView>) -> Value {
    let Some(view) = view else {
        return json!({"timeline": timeline, "turn": null});
    };
    let question = view.question.as_ref().map(|question: &OpenQuestion| {
        json!({"text": question.text, "token": question.token})
    });
    json!({
        "timeline": timeline,
        "turn": {
            "id": view.turn_id,
            "state": match view.state {
                PlayTurnState::Running => "running",
                PlayTurnState::AwaitingPlayer => "awaiting_player",
                PlayTurnState::Closed => "closed",
            },
            "revision": view.revision,
            "narration": view.narration,
            "question": question,
            "refusal": view.refusal,
            "fault": view.fault.then_some(PLAY_FAULT_LINE),
            "text": view.player_text,
            "resolving": view.run_in_progress,
            "continue_hint": (view.state == PlayTurnState::Running && !view.run_in_progress)
                .then_some(CONTINUE_HINT),
        }
    })
}

/// The one door an answer's token is judged by: admits only when both sides
/// are present and equal. An unminted token never matches anything.
fn answer_token_admits(given: Option<&str>, expected: Option<&str>) -> bool {
    matches!((given, expected), (Some(given), Some(expected)) if given == expected)
}

pub(crate) fn cookie_value(headers: &HeaderMap) -> Option<&str> {
    named_cookie(headers, COOKIE_NAME)
}

fn named_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let prefix = format!("{name}=");
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .map(str::trim)
        .find_map(|cookie| cookie.strip_prefix(&prefix))
}

fn session_cookie(raw: &str, expires_at: DateTime<Utc>, now: DateTime<Utc>) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{COOKIE_NAME}={raw}; Max-Age={}; HttpOnly; Secure; SameSite=Lax; Path=/ghostlight/",
        (expires_at - now).num_seconds().max(0)
    ))
    .expect("generated session cookie must be valid")
}

pub(crate) fn signal_fatal(state: &AppState, organ: &str, error: &impl std::fmt::Display) {
    let detail = format!("{organ}: {error}");
    tracing::error!(%detail, "runtime owner can no longer uphold its invariant");
    let _ = state.fatal.send(detail);
}

async fn authenticated_principal(
    headers: &HeaderMap,
    state: &AppState,
) -> Option<VerifiedPrincipalEvidence> {
    let raw = cookie_value(headers)?;
    match state
        .sessions
        .lock()
        .await
        .account_for_cookie(raw, Utc::now())
    {
        Ok(account) => account,
        Err(error) => {
            signal_fatal(state, "app-session custody", &error);
            None
        }
    }
}

/// The sign-in providers this daemon offers, for the page's buttons.
fn offered_providers(state: &AppState) -> Vec<&'static str> {
    ["discord", "google", "twitch"]
        .into_iter()
        .filter(|name| state.heimdall.offered(name).is_some())
        .collect()
}

async fn me(headers: HeaderMap, State(state): State<AppState>) -> Response {
    let providers = offered_providers(&state);
    let Some(principal) = authenticated_principal(&headers, &state).await else {
        return reply(StatusCode::OK, json!({"signedIn": false, "providers": providers}));
    };
    let catalog = state.catalog.lock().await;
    let player = catalog.player(principal.account_subject_hash());
    reply(
        StatusCode::OK,
        json!({
            "signedIn": true,
            "providers": providers,
            "currentTimeline": player.and_then(|player| player.timeline.as_deref()),
            "destination": player.and_then(|player| player.destination.as_deref()),
        }),
    )
}

async fn timelines(headers: HeaderMap, State(state): State<AppState>) -> Response {
    let Some(principal) = authenticated_principal(&headers, &state).await else {
        return unauthorized();
    };
    let account = principal.account_subject_hash();
    let catalog = state.catalog.lock().await;
    let current = catalog.player(account).and_then(|player| player.timeline.clone());
    let rows: Vec<Value> = catalog
        .timelines_of(account)
        .into_iter()
        .map(|(timeline, world)| {
            let (status, reason) = match catalog.seed_status(&timeline.id) {
                None => ("ready", None),
                Some(SeedStatus::Seeding) => ("seeding", None),
                Some(SeedStatus::Failed(reason)) => ("failed", Some(reason.as_str())),
            };
            json!({
                "timeline": timeline.id,
                "status": status,
                "reason": reason,
                "worldId": world.world_id,
                "title": world.title,
                "parent": timeline.parent,
                "snapshotId": world.snapshot_id,
                "createdAt": world.created_at,
                "current": current.as_deref() == Some(timeline.id.as_str()),
            })
        })
        .collect();
    reply(StatusCode::OK, json!({"timelines": rows}))
}

async fn vaults(headers: HeaderMap, State(state): State<AppState>) -> Response {
    if authenticated_principal(&headers, &state).await.is_none() {
        return unauthorized();
    }
    let vaults: Vec<_> = state
        .vaults
        .offers()
        .into_iter()
        .map(|offer| json!({"name": offer.name, "default_era": offer.default_era, "eras": offer.eras.iter().map(|era| json!({"id": era.id, "label": era.label, "description": era.description})).collect::<Vec<_>>()}))
        .collect();
    let lenses: Vec<_> = Lens::ALL
        .into_iter()
        .map(|lens| json!({"id": lens, "name": lens.name(), "reaches_for": lens.reaches_for()}))
        .collect();
    reply(StatusCode::OK, json!({"vaults": vaults, "lenses": lenses}))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BeginBody {
    key: String,
    title: String,
    name: String,
    #[serde(default)]
    brief: Option<String>,
    #[serde(default)]
    vault: Option<String>,
    #[serde(default)]
    era: Option<String>,
    /// Lens id (snake_case) to weight; omitted is every lens at one.
    #[serde(default)]
    lenses: Option<std::collections::BTreeMap<Lens, u32>>,
}

async fn begin_world(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(body): Json<BeginBody>,
) -> Response {
    let Some(principal) = authenticated_principal(&headers, &state).await else {
        return unauthorized();
    };
    let outcome = begin(
        &state.catalog,
        &state.timelines,
        state.vaults.as_ref(),
        &state.scale,
        &principal,
        BeginRequest {
            key: body.key,
            title: body.title,
            name: body.name,
            brief: body.brief,
            vault: body.vault,
            era: body.era,
            lenses: body.lenses,
        },
    )
    .await;
    match outcome {
        Ok(begun) => reply(
            StatusCode::OK,
            json!({"timeline": begun.timeline, "reached": begun.reached}),
        ),
        Err(error) if error.unknown => reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": error.to_string(), "outcome": "unknown"}),
        ),
        Err(error) => reply(
            StatusCode::CONFLICT,
            json!({"error": error.to_string(), "step": error.step}),
        ),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlayBody {
    timeline: String,
    key: String,
    text: String,
    /// The token of the question this text answers, as the turn view showed it.
    #[serde(default)]
    answers: Option<String>,
    /// The log entry (`seq`) this text retries. The new entry names it; the
    /// old one stays.
    #[serde(default)]
    retry_of: Option<u64>,
}

async fn play(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(body): Json<PlayBody>,
) -> Response {
    let Some(principal) = authenticated_principal(&headers, &state).await else {
        return unauthorized();
    };
    if CommandId::parse_uuid(&body.key).is_err() {
        return refuse(StatusCode::BAD_REQUEST, "the play key is not a uuid");
    }
    let account = principal.account_subject_hash().to_owned();
    {
        let mut catalog = state.catalog.lock().await;
        if catalog.owned_timeline(&account, &body.timeline).is_none() {
            return refuse(StatusCode::NOT_FOUND, "no such timeline");
        }
        match catalog.seed_status(&body.timeline) {
            Some(SeedStatus::Seeding) => return unplayable("seeding", None),
            Some(SeedStatus::Failed(reason)) => return unplayable("failed", Some(reason.as_str())),
            None => {}
        }
        let current = catalog.player(&account).and_then(|player| player.timeline.as_deref());
        if current != Some(body.timeline.as_str())
            && let Err(error) = catalog.set_current(&account, &body.timeline)
        {
            tracing::warn!(%error, "the player's pointer could not move");
        }
    }
    let timeline = body.timeline.clone();
    let host = match state.timelines.host(&body.timeline).await {
        Ok(host) => host,
        Err(error) => {
            tracing::error!(%error, timeline = %body.timeline, "the timeline could not open");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the timeline could not open");
        }
    };
    // The seed's status explains a refusal; the world's phase is what decides
    // it, so a Draft with no recorded seed is not playable either.
    match host.world.snapshot().await {
        Ok(world) if world.phase == WorldPhase::Active => {}
        Ok(_) => return unplayable("draft", None),
        Err(error) => {
            tracing::error!(%error, timeline = %body.timeline, "the world could not be read");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the timeline could not open");
        }
    }
    // The server resolves the open question itself; the client proves it saw
    // it by its token. A token with no open question, or not that question's,
    // is stale and never reaches the table.
    let view = host.play.current_turn_view().await;
    let awaiting = view
        .as_ref()
        .is_some_and(|view| view.state == PlayTurnState::AwaitingPlayer);
    if body.answers.is_some() && !awaiting {
        return refuse(StatusCode::CONFLICT, "that question is closed");
    }
    let answers = match view
        .as_ref()
        .and_then(|view| view.question.as_ref())
        .filter(|_| awaiting)
    {
        None => None,
        Some(question) => {
            if !answer_token_admits(body.answers.as_deref(), question.token.as_deref()) {
                return refuse(
                    StatusCode::CONFLICT,
                    format!(
                        "the answer is stale: its token does not name the question \"{}\" currently open",
                        question.text
                    ),
                );
            }
            Some(question.id.clone())
        }
    };
    if let Some(seq) = body.retry_of
        && !host.play.logged(seq).await
    {
        return refuse(StatusCode::CONFLICT, "that turn is not in the history");
    }
    let retry_of = body.retry_of;
    let admission = match host
        .play
        .admit(body.key, PlayRequest { text: body.text, answers })
        .await
    {
        Ok(admission) => admission,
        Err(
            error @ (PlayError::Poisoned
            | PlayError::World(_)
            | PlayError::Controller(_)
            | PlayError::Store(_)),
        ) => {
            tracing::error!(%error, "a play turn could not be admitted");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the storyteller could not take that turn");
        }
        Err(error) => return refuse(StatusCode::CONFLICT, error),
    };
    let admitted = match admission {
        Admission::Replayed { .. } => return reply(StatusCode::OK, json!({"outcome": "replayed"})),
        Admission::Spawn(admitted) => admitted,
    };
    if let Some(seq) = retry_of {
        host.play.note_retry(&admitted, seq);
    }
    let _ = host.changes.send(());
    let spawned = host.clone();
    let state = state.clone();
    tokio::spawn(async move {
        let ran = spawned.play.execute(admitted, &principal).await;
        if let Err(error) = &ran {
            let turn_id = spawned.play.current_turn_view().await.map(|view| view.turn_id);
            tracing::warn!(%error, ?turn_id, "a play turn ended in error");
        }
        let _ = spawned.changes.send(());
        // The turn is closed: the world moves on what the clock made due, and
        // then answers some of its deficit ahead of play.
        let closed = ran.is_ok()
            && spawned
                .play
                .current_turn_view()
                .await
                .is_some_and(|view| view.state == PlayTurnState::Closed);
        if closed {
            run_waves(&spawned, spawned.play.last_logged().await).await;
            if let Some(evidence) = evidence_of(&state.catalog, state.vaults.as_ref(), &spawned, &timeline).await {
                run_ahead(&spawned, evidence, &state.scale).await;
            }
        }
    });
    reply(StatusCode::ACCEPTED, json!({"outcome": "accepted"}))
}

/// The host of a timeline the caller owns, or the refusal to send.
async fn owned_host(
    headers: &HeaderMap,
    state: &AppState,
    timeline: &str,
) -> Result<std::sync::Arc<crate::timelines::TimelineHost>, Response> {
    let Some(principal) = authenticated_principal(headers, state).await else {
        return Err(unauthorized());
    };
    if state
        .catalog
        .lock()
        .await
        .owned_timeline(principal.account_subject_hash(), timeline)
        .is_none()
    {
        return Err(refuse(StatusCode::NOT_FOUND, "no such timeline"));
    }
    state.timelines.host(timeline).await.map_err(|error| {
        tracing::error!(%error, timeline, "the timeline could not open");
        refuse(StatusCode::INTERNAL_SERVER_ERROR, "the timeline could not open")
    })
}

async fn turn(
    Path(timeline): Path<String>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Response {
    match owned_host(&headers, &state, &timeline).await {
        Ok(host) => {
            let view = host.play.current_turn_view().await;
            reply(StatusCode::OK, turn_view_json(&timeline, view.as_ref()))
        }
        Err(response) => response,
    }
}


#[derive(Debug, Deserialize)]
struct HistoryQuery {
    /// Read the entries older than this `seq`; the newest page when absent.
    before: Option<u64>,
    limit: Option<usize>,
}

const HISTORY_PAGE: usize = 30;
const HISTORY_PAGE_MAX: usize = 100;

/// The signed-in account's own turn log for one timeline, a page at a time,
/// oldest first so the newest entry is last. `owned_host` refuses any
/// timeline the account does not own, so another account's log is unreachable.
async fn history(
    Path(timeline): Path<String>,
    Query(query): Query<HistoryQuery>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Response {
    let host = match owned_host(&headers, &state, &timeline).await {
        Ok(host) => host,
        Err(response) => return response,
    };
    let limit = query.limit.unwrap_or(HISTORY_PAGE).clamp(1, HISTORY_PAGE_MAX);
    let page = match host.play.history(query.before, limit).await {
        Ok(page) => page,
        Err(error) => {
            tracing::error!(%error, %timeline, "the turn log could not be read");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the turn history could not be read");
        }
    };
    let entries: Vec<Value> = page
        .entries
        .into_iter()
        .map(|(entry, superseded_by)| {
            let mut value = serde_json::to_value(entry).expect("a log entry is plain data");
            value["superseded_by"] = json!(superseded_by);
            value
        })
        .collect();
    reply(StatusCode::OK, json!({"timeline": timeline, "entries": entries, "older": page.older}))
}

async fn turn_stream(
    Path(timeline): Path<String>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Response {
    let host = match owned_host(&headers, &state, &timeline).await {
        Ok(host) => host,
        Err(response) => return response,
    };
    // Subscribe before the first read so a change between the two is not lost.
    let mut changes = host.changes.subscribe();
    let stream = async_stream::stream! {
        let mut last: Option<String> = None;
        loop {
            let view = host.play.current_turn_view().await;
            let json = turn_view_json(&timeline, view.as_ref()).to_string();
            if last.as_deref() != Some(json.as_str()) {
                yield Ok::<SseEvent, Infallible>(SseEvent::default().event("turn").data(json.clone()));
                last = Some(json);
            }
            tokio::select! {
                woke = changes.recv() => match woke {
                    Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                // A wake can be missed across a restart of the browser's own
                // connection; re-reading is cheap.
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
            }
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthBeginBody {
    key: String,
    /// One of the providers the daemon offers (`GHOSTLIGHT_AUTH_PROVIDERS`).
    provider: String,
    /// The invite the browser presents for a first sign-in, if any. Checked
    /// against the catalog now, bound to this attempt, spent at complete.
    #[serde(default)]
    invite: Option<String>,
}

/// The throttle's key: the address nginx sets in `X-Real-IP`. Behind the proxy
/// the TCP peer is always loopback, so it names no one.
fn client_key(headers: &HeaderMap) -> &str {
    headers
        .get("x-real-ip")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("direct")
}

fn throttled() -> Response {
    refuse(StatusCode::TOO_MANY_REQUESTS, "too many sign-in requests; wait a minute")
}

fn begin_cookie(secret: &str, max_age: i64) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{BEGIN_COOKIE}={secret}; Max-Age={max_age}; HttpOnly; Secure; SameSite=Lax; Path=/ghostlight/"
    ))
    .expect("generated begin cookie must be valid")
}

/// A pending Heimdall attempt's expiry, or `None` for a receipt that is not a
/// live pending attempt.
fn pending_expiry(receipt: &AuthBeginReceipt, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let expiry = receipt.expires_at.parse::<DateTime<Utc>>().ok()?;
    (receipt.status == "pending" && !receipt.handle.is_empty() && expiry > now).then_some(expiry)
}

async fn auth_begin(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(body): Json<AuthBeginBody>,
) -> Response {
    let now = Utc::now();
    if !state.auth.allow(client_key(&headers), now) {
        return throttled();
    }
    let Some(provider) = state.heimdall.offered(&body.provider) else {
        return refuse(StatusCode::BAD_REQUEST, "that sign-in provider is not offered");
    };
    let invite = body.invite.map(|token| token.trim().to_owned()).filter(|token| !token.is_empty());
    if let Some(token) = &invite
        && !state.catalog.lock().await.invite_is_live(token, now)
    {
        return refuse(StatusCode::FORBIDDEN, "that invite is spent or expired");
    }
    let receipt = match state.heimdall.begin(provider, invite.is_some(), &body.key).await {
        Ok(receipt) => receipt,
        Err(error) => {
            tracing::warn!(%error, "Heimdall refused to begin a sign-in");
            return refuse(StatusCode::BAD_GATEWAY, "Heimdall could not begin the sign-in.");
        }
    };
    let Some(expiry) = pending_expiry(&receipt, now) else {
        return refuse(StatusCode::BAD_GATEWAY, "Heimdall returned an invalid authentication attempt.");
    };
    let expiry = expiry.min(now + chrono::Duration::seconds(BEGIN_TTL_SECONDS));
    let Some(secret) = state.auth.start(&receipt.handle, invite, expiry, now) else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "too many sign-ins are open; try again shortly");
    };
    let mut response = reply(
        StatusCode::OK,
        json!({
            "handle": receipt.handle,
            "url": receipt.navigation.url,
            "allowedOrigins": receipt.navigation.allowed_origins,
        }),
    );
    response.headers_mut().insert(
        header::SET_COOKIE,
        begin_cookie(&secret, (expiry - now).num_seconds().max(0)),
    );
    response
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthCompleteBody {
    handle: String,
    key: String,
}

async fn auth_complete(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(body): Json<AuthCompleteBody>,
) -> Response {
    let now = Utc::now();
    if !state.auth.allow(client_key(&headers), now) {
        return throttled();
    }
    if body.handle.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "Authentication completion omitted its opaque handle.");
    }
    // Only the browser that began the attempt may complete it.
    let Some(secret) = named_cookie(&headers, BEGIN_COOKIE)
        .filter(|secret| state.auth.matches(&body.handle, secret, now))
    else {
        return refuse(StatusCode::FORBIDDEN, "this browser did not begin that sign-in");
    };
    let completion = match state.heimdall.complete(&body.handle, &body.key).await {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "Heimdall refused to complete a sign-in");
            return refuse(StatusCode::FORBIDDEN, "Heimdall could not complete the sign-in.");
        }
    };
    if completion.status == "pending" {
        return reply(StatusCode::ACCEPTED, json!({"status": "pending"}));
    }
    // Any other outcome ends the attempt: the binding is spent here, once.
    let Some(invite) = state.auth.consume(&body.handle, secret, now) else {
        return refuse(StatusCode::FORBIDDEN, "this browser did not begin that sign-in");
    };
    let spent = |mut response: Response| {
        response.headers_mut().append(header::SET_COOKIE, begin_cookie("", 0));
        response
    };
    if completion.status != "authenticated" || completion.handle.as_deref() != Some(body.handle.as_str()) {
        let message = completion
            .error
            .clone()
            .unwrap_or_else(|| "Heimdall denied access.".into());
        return spent(reply(StatusCode::FORBIDDEN, json!({"status": "denied", "error": message})));
    }
    let admission = match state.heimdall.verify_completion(completion).await {
        Ok(admission) => admission,
        Err(error) => {
            tracing::warn!(%error, "a Heimdall completion failed verification");
            return spent(reply(
                StatusCode::FORBIDDEN,
                json!({"status": "denied", "error": "Heimdall's answer could not be verified."}),
            ));
        }
    };
    // No account and no live invite: refused, never enrolled. The invite is
    // consumed only with the account it creates.
    let principal = match state
        .catalog
        .lock()
        .await
        .sign_in(admission.account_id(), invite.as_deref(), Utc::now())
    {
        Ok(Ok(principal)) => principal,
        Ok(Err(refusal)) => {
            return spent(reply(
                StatusCode::FORBIDDEN,
                json!({"status": "refused", "error": refusal.to_string()}),
            ));
        }
        Err(error) => {
            tracing::error!(%error, "the account catalog could not record a sign-in");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the sign-in could not be recorded");
        }
    };
    // The session plays as the account's principal, which is the identity the
    // account was first made from. A session minted as another identity would
    // split one account across two worlds sets, so it is refused until a
    // second-identity link decides the principal (ruling
    // dungeon-account-principal-answer).
    if principal != admission.account_id() {
        return spent(reply(
            StatusCode::FORBIDDEN,
            json!({"status": "refused", "error": "this identity is linked to an account whose principal it does not carry"}),
        ));
    }
    let expires_at = admission.refresh_expires_at();
    let token = {
        let mut sessions = state.sessions.lock().await;
        let result = sessions.create_session(admission);
        if let Err(error) = &result
            && !sessions.is_healthy()
        {
            signal_fatal(&state, "app-session authentication adoption", error);
        }
        match result {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!(%error, "an authenticated sign-in could not become a session");
                return spent(reply(
                    StatusCode::FORBIDDEN,
                    json!({"status": "denied", "error": "the session could not be created"}),
                ));
            }
        }
    };
    let mut response = spent(reply(StatusCode::OK, json!({"status": "authenticated"})));
    response
        .headers_mut()
        .append(header::SET_COOKIE, session_cookie(&token, expires_at, Utc::now()));
    response
}

async fn auth_logout(headers: HeaderMap, State(state): State<AppState>) -> Response {
    let raw_cookie = cookie_value(&headers).unwrap_or_default();
    let local = {
        let mut sessions = state.sessions.lock().await;
        sessions
            .session_for_logout(raw_cookie)
            .and_then(|remote| sessions.revoke_cookie(raw_cookie).map(|_| remote))
    };
    let remote = match local {
        Ok(remote) => remote,
        Err(error) => {
            signal_fatal(&state, "app-session logout", &error);
            return reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"status": "unknown", "error": "Local session revocation was not confirmed."}),
            );
        }
    };
    if let Some(session) = remote {
        let heimdall = state.heimdall.clone();
        tokio::spawn(async move {
            let idempotency = format!(
                "logout:{}:{}",
                session.heimdall_session_id, session.access_revision
            );
            if let Err(error) = heimdall.logout(&session.refresh_claim, &idempotency).await {
                tracing::warn!(%error, "local logout succeeded but Heimdall logout was unavailable");
            }
        });
    }
    let mut response = reply(StatusCode::OK, json!({"status": "anonymous"}));
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "ghostlight_session=; Max-Age=0; HttpOnly; Secure; SameSite=Lax; Path=/ghostlight/",
        ),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        begin::tests::{Rig, author, deferred_rig, eventually, one_vault, principal, rig},
        heimdall::{
            AccountSummary, AuthBeginReceipt, AuthCompletionReceipt, AuthNavigation, AuthProvider,
            HeimdallPort, SessionRefresher, VerifiedSessionAdmission, VerifiedSessionRefresh,
        },
        play::{
            ASK_PLAYER_TOOL, END_TURN_TOOL,
            tests::{call_event, output, text_event},
        },
        runtime::service_router,
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request},
    };
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use tower::ServiceExt;
    use uuid::Uuid;

    /// A scripted Heimdall: it offers google and discord, hands out numbered
    /// handles, answers `complete` from what the test authenticated, and
    /// counts every call.
    #[derive(Default)]
    struct FakeHeimdall {
        begun: std::sync::Mutex<Vec<AuthProvider>>,
        /// Whether each begin carried the first-login grant, in order.
        grants: std::sync::Mutex<Vec<bool>>,
        completed: std::sync::Mutex<usize>,
        authenticated: std::sync::Mutex<std::collections::HashMap<String, (String, String)>>,
        /// Overrides the next begin: an invalid receipt or a failure.
        begin_override: std::sync::Mutex<Option<anyhow::Result<AuthBeginReceipt>>>,
        fail_complete: std::sync::Mutex<bool>,
    }

    impl FakeHeimdall {
        fn receipt(handle: &str, status: &str, expires_in: chrono::Duration) -> AuthBeginReceipt {
            AuthBeginReceipt {
                status: status.into(),
                handle: handle.into(),
                expires_at: (Utc::now() + expires_in).to_rfc3339(),
                navigation: AuthNavigation {
                    url: "https://provider.invalid/authorize".into(),
                    allowed_origins: vec!["https://provider.invalid".into()],
                },
            }
        }

        /// The user finished the provider's page: `complete` now answers
        /// `status` for the handle, as `account`.
        fn finish(&self, handle: &str, status: &str, account: &str) {
            self.authenticated
                .lock()
                .unwrap()
                .insert(handle.into(), (status.into(), account.into()));
        }
    }

    #[async_trait::async_trait]
    impl SessionRefresher for FakeHeimdall {
        async fn refresh(&self, _: &str, _: &str) -> anyhow::Result<AuthCompletionReceipt> {
            unreachable!("the API tests run no refresh loop")
        }

        async fn verify_refresh(&self, _: AuthCompletionReceipt) -> anyhow::Result<VerifiedSessionRefresh> {
            unreachable!("the API tests run no refresh loop")
        }
    }

    #[async_trait::async_trait]
    impl HeimdallPort for FakeHeimdall {
        fn offered(&self, name: &str) -> Option<AuthProvider> {
            AuthProvider::parse(name).filter(|provider| *provider != AuthProvider::Twitch)
        }

        async fn begin(&self, provider: AuthProvider, grant: bool, _: &str) -> anyhow::Result<AuthBeginReceipt> {
            let mut begun = self.begun.lock().unwrap();
            begun.push(provider);
            self.grants.lock().unwrap().push(grant);
            if let Some(forced) = self.begin_override.lock().unwrap().take() {
                return forced;
            }
            Ok(Self::receipt(&format!("handle-{}", begun.len()), "pending", chrono::Duration::minutes(15)))
        }

        async fn complete(&self, handle: &str, _: &str) -> anyhow::Result<AuthCompletionReceipt> {
            *self.completed.lock().unwrap() += 1;
            if *self.fail_complete.lock().unwrap() {
                anyhow::bail!("private socket 10.0.0.7 refused");
            }
            let finished = self.authenticated.lock().unwrap().get(handle).cloned();
            let (status, account) = finished.unwrap_or(("pending".into(), String::new()));
            Ok(AuthCompletionReceipt {
                error: (status == "denied").then(|| "the role is missing".to_owned()),
                handle: Some(handle.into()),
                account: (status == "authenticated").then(|| AccountSummary { id: account }),
                status,
                session: None,
                access_token: None,
                refresh_token: None,
                refresh: None,
                shared_capabilities: vec![],
            })
        }

        async fn verify_completion(
            &self,
            completion: AuthCompletionReceipt,
        ) -> anyhow::Result<VerifiedSessionAdmission> {
            Ok(VerifiedSessionAdmission::fixture(
                completion.account.unwrap().id,
                "heimdall-session-fresh",
                1,
                Utc::now() + chrono::Duration::hours(1),
                Utc::now() + chrono::Duration::days(1),
                "fixture-refresh",
            ))
        }

        async fn logout(&self, _: &str, _: &str) -> anyhow::Result<crate::heimdall::AuthLogoutReceipt> {
            anyhow::bail!("Heimdall is unreachable")
        }
    }

    struct App {
        router: Router,
        state: AppState,
        heimdall: Arc<FakeHeimdall>,
        fatal_events: std::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>,
        rig: Rig,
        cookies: Vec<String>,
    }

    /// An app over a scripted model with one signed-in session per entry of
    /// `accounts` (the same account twice is the same player on two devices).
    async fn app(script: Vec<ghostlight::InferenceOutput>, accounts: &[&str]) -> App {
        app_over(rig(script), accounts).await
    }

    async fn app_over(rig: Rig, accounts: &[&str]) -> App {
        let heimdall = Arc::new(FakeHeimdall::default());
        let (state, cookies, fatal_events) = crate::test_support::assemble(
            rig.directory.path(),
            rig.catalog.clone(),
            rig.timelines.clone(),
            rig.scale.clone(),
            one_vault(),
            heimdall.clone(),
            accounts,
        );
        App {
            router: service_router(state.clone()),
            state,
            heimdall,
            fatal_events: std::sync::Mutex::new(fatal_events),
            rig,
            cookies,
        }
    }

    async fn call(
        app: &App,
        method: Method,
        uri: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, format!("{COOKIE_NAME}={cookie}"));
        }
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let response = app.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn begin_one(app: &App, cookie: &str) -> String {
        let (status, _, body) = call(
            app,
            Method::POST,
            "/api/begin",
            Some(cookie),
            Some(json!({"key": Uuid::new_v4(), "title": "Ashfall", "name": "Deru"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["timeline"].as_str().unwrap().to_owned()
    }

    async fn play_text(app: &App, cookie: &str, timeline: &str, text: &str, answers: Option<&str>) -> (StatusCode, Value) {
        let (status, _, body) = call(
            app,
            Method::POST,
            "/api/play",
            Some(cookie),
            Some(json!({"timeline": timeline, "key": Uuid::new_v4(), "text": text, "answers": answers})),
        )
        .await;
        (status, body)
    }

    async fn history_of(app: &App, cookie: &str, timeline: &str, query: &str) -> (StatusCode, Value) {
        let (status, _, body) = call(app, Method::GET, &format!("/api/history/{timeline}{query}"), Some(cookie), None).await;
        (status, body)
    }

    async fn play_and_settle(app: &App, cookie: &str, timeline: &str, text: &str, answers: Option<&str>) -> Value {
        let (status, body) = play_text(app, cookie, timeline, text, answers).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        settled_turn(app, cookie, timeline).await
    }

    #[tokio::test]
    async fn the_history_keeps_every_turn_newest_last_and_pages_backwards() {
        let mut script = vec![];
        for n in 0..3 {
            script.push(output(&format!("r{n}"), vec![call_event(&format!("c{n}"), END_TURN_TOOL, json!({}))]));
            script.push(output(&format!("p{n}"), vec![text_event(&format!("Story number {n}."))]));
        }
        let app = app(script, &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_one(&app, &cookie).await;
        let (_, empty) = history_of(&app, &cookie, &timeline, "").await;
        assert_eq!(empty["entries"].as_array().unwrap().len(), 0);
        let texts = ["  I open the door.  ", "I step in.", "I light a lamp."];
        for text in texts {
            play_and_settle(&app, &cookie, &timeline, text, None).await;
        }
        let (status, all) = history_of(&app, &cookie, &timeline, "").await;
        assert_eq!(status, StatusCode::OK);
        let entries = all["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        for (n, entry) in entries.iter().enumerate() {
            assert_eq!(entry["seq"], n as u64 + 1, "oldest first, newest last");
            assert_eq!(entry["text"], texts[n], "the text exactly as sent");
            assert_eq!(entry["narration"], format!("Story number {n}."));
            assert_eq!(entry["status"], "committed");
            assert!(entry["world_revision"].is_u64(), "{entry}");
            assert!(entry["retry_of"].is_null() && entry["superseded_by"].is_null());
        }
        assert!(all["older"].is_null());
        let (_, newest) = history_of(&app, &cookie, &timeline, "?limit=2").await;
        let seqs: Vec<u64> = newest["entries"].as_array().unwrap().iter().map(|e| e["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [2, 3]);
        let (_, oldest) = history_of(&app, &cookie, &timeline, &format!("?limit=2&before={}", newest["older"])).await;
        assert_eq!(oldest["entries"].as_array().unwrap().len(), 1);
        assert_eq!(oldest["entries"][0]["text"], texts[0]);
        assert!(oldest["older"].is_null());
    }

    #[tokio::test]
    async fn a_question_and_its_answer_are_two_entries() {
        let script = vec![
            output("r0", vec![call_event("c0", ASK_PLAYER_TOOL, json!({"question": "Which way?"}))]),
            output("r1", vec![call_event("c1", END_TURN_TOOL, json!({}))]),
            output("proj-0", vec![text_event("You choose.")]),
        ];
        let app = app(script, &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_one(&app, &cookie).await;
        let view = play_and_settle(&app, &cookie, &timeline, "A crossroads.", None).await;
        let token = view["turn"]["question"]["token"].as_str().unwrap().to_owned();
        play_and_settle(&app, &cookie, &timeline, "left", Some(&token)).await;
        let (_, log) = history_of(&app, &cookie, &timeline, "").await;
        let entries = log["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "{log}");
        assert_eq!((entries[0]["status"].as_str(), entries[0]["question"].as_str()), (Some("asked"), Some("Which way?")));
        assert_eq!(entries[0]["text"], "A crossroads.");
        assert_eq!((entries[1]["status"].as_str(), entries[1]["text"].as_str()), (Some("committed"), Some("left")));
        assert_eq!(entries[1]["narration"], "You choose.");
        assert_eq!(entries[0]["turn_id"], entries[1]["turn_id"]);
    }

    #[tokio::test]
    async fn a_retry_is_a_new_entry_and_the_faulted_one_stays_marked_superseded() {
        let app = app(vec![], &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_one(&app, &cookie).await;
        play_and_settle(&app, &cookie, &timeline, "I knock.", None).await;
        let (status, _, body) = call(
            &app,
            Method::POST,
            "/api/play",
            Some(&cookie),
            Some(json!({"timeline": timeline, "key": Uuid::new_v4(), "text": "x", "retry_of": 99})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, _, _) = call(
            &app,
            Method::POST,
            "/api/play",
            Some(&cookie),
            Some(json!({"timeline": timeline, "key": Uuid::new_v4(), "text": "I knock.", "retry_of": 1})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        for _ in 0..200 {
            if history_of(&app, &cookie, &timeline, "").await.1["entries"].as_array().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let (_, log) = history_of(&app, &cookie, &timeline, "").await;
        let entries = log["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "{log}");
        assert_eq!(entries[0]["status"], "faulted");
        assert_eq!(entries[0]["fault"], PLAY_FAULT_LINE);
        assert_eq!(entries[0]["superseded_by"], 2, "the old entry stays, marked");
        assert_eq!(entries[1]["retry_of"], 1);
        assert_eq!(entries[1]["text"], "I knock.");
    }

    #[tokio::test]
    async fn another_accounts_history_is_unreadable() {
        let script = vec![
            output("r0", vec![call_event("c0", END_TURN_TOOL, json!({}))]),
            output("p0", vec![text_event("A private story.")]),
        ];
        let app = app(script, &["alice", "mallory"]).await;
        let (alice, mallory) = (app.cookies[0].clone(), app.cookies[1].clone());
        let timeline = begin_one(&app, &alice).await;
        play_and_settle(&app, &alice, &timeline, "A private act.", None).await;
        let (status, body) = history_of(&app, &mallory, &timeline, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.to_string().contains("private"), "{body}");
        let (status, _, body) = call(&app, Method::GET, &format!("/api/history/{timeline}"), None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, _) = history_of(&app, &alice, &timeline, "").await;
        assert_eq!(status, StatusCode::OK);
        // Mallory's own timeline holds none of Alice's entries.
        let theirs = begin_one(&app, &mallory).await;
        let (status, own) = history_of(&app, &mallory, &theirs, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(own["entries"].as_array().unwrap().len(), 0);
    }

    async fn settled_turn(app: &App, cookie: &str, timeline: &str) -> Value {
        for _ in 0..200 {
            let (_, _, view) = call(app, Method::GET, &format!("/api/turn/{timeline}"), Some(cookie), None).await;
            if view["turn"]["state"] != "running" && !view["turn"].is_null() {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the turn never settled");
    }

    #[tokio::test]
    async fn every_route_refuses_a_missing_or_unknown_cookie() {
        let app = app(vec![], &["alice"]).await;
        let timeline = begin_one(&app, &app.cookies[0].clone()).await;
        let play = json!({"timeline": timeline, "key": Uuid::new_v4(), "text": "hi"});
        let begin = json!({"key": Uuid::new_v4(), "title": "T", "name": "N"});
        for cookie in [None, Some("bogus-cookie")] {
            for (method, uri, body) in [
                (Method::GET, "/api/timelines".to_owned(), None),
                (Method::GET, "/api/vaults".to_owned(), None),
                (Method::GET, format!("/api/turn/{timeline}"), None),
                (Method::GET, format!("/api/turn/{timeline}/stream"), None),
                (Method::POST, "/api/begin".to_owned(), Some(begin.clone())),
                (Method::POST, "/api/play".to_owned(), Some(play.clone())),
            ] {
                let (status, _, _) = call(&app, method, &uri, cookie, body).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} with {cookie:?}");
            }
            let (_, _, me) = call(&app, Method::GET, "/api/me", cookie, None).await;
            assert_eq!(me["signedIn"], false);
        }
        assert!(app.rig.catalog.lock().await.timelines_of("nobody").is_empty());
    }

    #[tokio::test]
    async fn an_expired_session_is_refused() {
        let app = app(vec![], &[]).await;
        let cookie = {
            let mut sessions = app.state.sessions.lock().await;
            sessions
                .create_session(VerifiedSessionAdmission::fixture(
                    "alice",
                    "heimdall-session-old",
                    1,
                    Utc::now() - chrono::Duration::minutes(1),
                    Utc::now() + chrono::Duration::days(1),
                    "fixture-refresh",
                ))
                .unwrap()
        };
        let (status, _, _) = call(&app, Method::GET, "/api/timelines", Some(&cookie), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    async fn timeline_status(app: &App, cookie: &str, timeline: &str) -> Option<(String, Value)> {
        let (status, _, body) = call(app, Method::GET, "/api/timelines", Some(cookie), None).await;
        assert_eq!(status, StatusCode::OK);
        body["timelines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["timeline"] == timeline)
            .map(|row| (row["status"].as_str().unwrap().to_owned(), row["reason"].clone()))
    }

    async fn begin_vault_over_http(app: &App, cookie: &str) -> String {
        let body = json!({"key": Uuid::new_v4(), "title": "Ashfall", "name": "Deru", "vault": "delvehold"});
        let (code, _, body) = call(app, Method::POST, "/api/begin", Some(cookie), Some(body)).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body["reached"], "seeding");
        body["timeline"].as_str().unwrap().to_owned()
    }

    /// Spec test: GET /api/vaults lists each vault with its eras and default
    /// and all eight lenses with their reach; POST /api/begin with an era and
    /// lenses pins both in the world, and a field the body does not know is
    /// refused.
    #[tokio::test]
    async fn the_vault_list_and_a_begin_with_era_and_lenses_over_http() {
        let app = app_over(deferred_rig(), &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let (code, _, listed) = call(&app, Method::GET, "/api/vaults", Some(&cookie), None).await;
        assert_eq!(code, StatusCode::OK, "{listed}");
        let vault = &listed["vaults"][0];
        assert_eq!((vault["name"].as_str(), vault["default_era"].as_str()), (Some("delvehold"), Some("a")));
        assert_eq!(vault["eras"].as_array().unwrap().len(), 2);
        assert_eq!(vault["eras"][1]["id"], "b");
        assert!(vault["eras"][1]["description"].as_str().is_some_and(|text| !text.is_empty()));
        let lenses = listed["lenses"].as_array().unwrap();
        assert_eq!(lenses.len(), 8);
        assert!(lenses.iter().all(|lens| lens["reaches_for"].as_str().is_some_and(|text| !text.is_empty())));
        assert!(lenses.iter().any(|lens| lens["id"] == "charter"));

        let body = json!({"key": Uuid::new_v4(), "title": "Ashfall", "name": "Deru", "vault": "delvehold",
            "era": "b", "lenses": {"charter": 3, "veil": 3, "hearth": 3}});
        let (code, _, begun) = call(&app, Method::POST, "/api/begin", Some(&cookie), Some(body)).await;
        assert_eq!(code, StatusCode::OK, "{begun}");
        let host = app.rig.timelines.host(begun["timeline"].as_str().unwrap()).await.unwrap();
        let world = host.world.snapshot().await.unwrap();
        assert_eq!(world.era.unwrap().id, "b");
        assert_eq!((world.lens_weights.get(Lens::Charter), world.lens_weights.get(Lens::Ember)), (3, 0));

        let unknown = json!({"key": Uuid::new_v4(), "title": "Ashfall", "name": "Deru", "tier": "x"});
        let (code, _, _) = call(&app, Method::POST, "/api/begin", Some(&cookie), Some(unknown)).await;
        assert!(code.is_client_error());
    }

    /// Spec test: POST /api/begin on a vault returns the timeline before the
    /// seed has finished, and the timeline list reads Seeding, then Ready.
    #[tokio::test]
    async fn a_vault_begin_returns_at_once_and_the_timeline_reads_seeding_then_ready() {
        let app = app_over(deferred_rig(), &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_vault_over_http(&app, &cookie).await;
        assert_eq!(timeline_status(&app, &cookie, &timeline).await.unwrap().0, "seeding");

        let host = app.state.timelines.host(&timeline).await.unwrap();
        let draft = host.world.snapshot().await.unwrap();
        app.rig.port.push(Ok(author("seed-1", &draft, &["a", "b"])));
        app.rig.port.push(Ok(author("seed-2", &draft, &["c", "d"])));
        eventually(async || {
            (timeline_status(&app, &cookie, &timeline).await.unwrap().0 == "ready").then_some(())
        })
        .await;
    }

    /// Spec test: a scripted seed fault reads Failed with the fault's own fixed
    /// words.
    #[tokio::test]
    async fn a_failed_seed_reads_failed_with_the_faults_own_reason() {
        let app = app_over(deferred_rig(), &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_vault_over_http(&app, &cookie).await;
        app.rig.port.push(Err("the connector does not allow the requested model"));
        let (_, reason) = eventually(async || {
            timeline_status(&app, &cookie, &timeline).await.filter(|(state, _)| state == "failed")
        })
        .await;
        let reason = reason.as_str().unwrap();
        assert!(reason.contains("seed") && reason.contains("the connector does not allow the requested model"), "{reason}");
    }


    /// A world that is seeding, failed or a Draft is not played: the refusal
    /// is a 409 that names the status, and no model is asked.
    #[tokio::test]
    async fn play_on_a_world_that_is_not_ready_is_refused_with_its_status() {
        let app = app_over(deferred_rig(), &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_vault_over_http(&app, &cookie).await;
        let asked = app.rig.port.seen_requests().len();

        let (status, body) = play_text(&app, &cookie, &timeline, "I look around.", None).await;
        assert_eq!((status, body["status"].as_str()), (StatusCode::CONFLICT, Some("seeding")), "{body}");
        assert_eq!(body["error"], "this world is still being seeded");

        app.rig.port.push(Err("the connector does not allow the requested model"));
        eventually(async || timeline_status(&app, &cookie, &timeline).await.filter(|(state, _)| state == "failed")).await;
        let (status, body) = play_text(&app, &cookie, &timeline, "I look around.", None).await;
        assert_eq!((status, body["status"].as_str()), (StatusCode::CONFLICT, Some("failed")), "{body}");
        assert_eq!(body["error"], "this world's seed did not finish");
        assert!(body["reason"].as_str().unwrap().contains("seed"), "{body}");

        // A Draft the catalog calls Ready is still not played.
        app.rig.catalog.lock().await.settle_seed(&timeline, None).unwrap();
        let (status, body) = play_text(&app, &cookie, &timeline, "I look around.", None).await;
        assert_eq!((status, body["status"].as_str()), (StatusCode::CONFLICT, Some("draft")), "{body}");
        assert_eq!(app.rig.port.seen_requests().len(), asked + 1, "only the seed's own request reached the model");
        let (_, _, view) = call(&app, Method::GET, &format!("/api/turn/{timeline}"), Some(&cookie), None).await;
        assert!(view["turn"].is_null(), "no turn was admitted: {view}");
    }

    /// A turn that closes runs the world ahead; a turn that stops to ask the
    /// player does not.
    /// The route's own wiring of the world wave: the DM declares a Warden in a
    /// gatehouse beyond the room, tunes the bands so the gatehouse is soon due,
    /// and lets a day pass; the closed turn runs a wave over it, and the next
    /// turn's opening view says what moved.
    #[tokio::test]
    async fn a_closed_turn_moves_the_world_and_the_next_view_says_so() {
        let ids = |world: &ghostlight::WorldSnapshot| {
            let speak = world.affordances.iter().find(|entry| entry.entry.kind.0 == "speak").unwrap().id;
            let player = world.subjects.iter().find(|subject| subject.human_controller.as_ref() == Some(&world.owner)).unwrap();
            (serde_json::to_value(speak).unwrap(), serde_json::to_value(world.place_of(player.id).unwrap()).unwrap())
        };
        let app = app(vec![], &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_one(&app, &cookie).await;
        let host = app.state.timelines.host(&timeline).await.unwrap();
        let (speak, _) = ids(&host.world.snapshot().await.unwrap());
        app.rig.port.push(Ok(output(
            "r0",
            vec![
                call_event("c5", "declare_place", json!({"handle": "gate", "label": "Gatehouse", "container": null})),
                call_event(
                    "c0",
                    "declare_subject",
                    json!({
                        "handle": "warden",
                        "label": "Warden",
                        "kind": "institution",
                        "controller": {"type": "operational_agent"},
                        "affordances": [{"ref": "existing", "value": speak}],
                        "position": {"ref": "draft", "value": "gate"},
                    }),
                ),
                call_event("c6", "tune", json!({"bands": [60, 60, 60]})),
                call_event("c1", "advance_time", json!({"minutes": 400})),
                call_event("c2", END_TURN_TOOL, json!({})),
            ],
        )));
        app.rig.port.push(Ok(output("proj-0", vec![text_event("A day passes.")])));
        app.rig.port.push(Ok(output("w0", vec![call_event("act", "speak", json!({"text": "The gate holds."}))])));
        let (status, body) = play_text(&app, &cookie, &timeline, "I wait out the day.", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        settled_turn(&app, &cookie, &timeline).await;
        let wave = eventually(async || host.waves.lock().await.wave(1).filter(|wave| wave.report.is_some())).await;
        assert_eq!(wave.opened_now, 400, "the wave planned over the clock the DM left");
        assert_eq!(host.world.snapshot().await.unwrap().now.0, 400, "and left it where it was");

        app.rig.port.push(Ok(output(
            "r1",
            vec![call_event("c3", "advance_time", json!({"minutes": 100})), call_event("c4", END_TURN_TOOL, json!({}))],
        )));
        app.rig.port.push(Ok(output("proj-1", vec![text_event("Nothing stirs.")])));
        app.rig.port.push(Ok(output("w1", vec![call_event("act", "speak", json!({"text": "The gate still holds."}))])));
        let (status, body) = play_text(&app, &cookie, &timeline, "I wait again.", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        settled_turn(&app, &cookie, &timeline).await;
        let opening = app
            .rig
            .port
            .seen_requests()
            .iter()
            .map(|request| serde_json::to_string(request).unwrap())
            .find(|text| text.contains("I wait again."))
            .expect("the second turn asked the model");
        assert!(opening.contains("Off-screen since your last turn") && opening.contains("The gate holds."), "{opening}");
        // A wave is named by the closed turn that followed it: the second
        // turn's wave is the second entry of the log, not the first.
        let second = eventually(async || host.waves.lock().await.wave(2).filter(|wave| wave.report.is_some())).await;
        assert_eq!(second.opened_now, 500);
        assert!(second.report.unwrap().nodes[0].acts[0].contains("The gate still holds."));
    }

    #[tokio::test]
    async fn only_a_closed_turn_runs_the_world_ahead() {
        let app = app_over(deferred_rig(), &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_vault_over_http(&app, &cookie).await;
        let host = app.state.timelines.host(&timeline).await.unwrap();
        let draft = host.world.snapshot().await.unwrap();
        app.rig.port.push(Ok(author("seed-1", &draft, &["a", "b"])));
        app.rig.port.push(Ok(author("seed-2", &draft, &["c", "d"])));
        eventually(async || (timeline_status(&app, &cookie, &timeline).await.unwrap().0 == "ready").then_some(())).await;
        // The sweep that follows activation meets a model that is down.
        let mut answered = 0;
        eventually(async || {
            let seen = app.rig.port.seen_requests().len();
            if seen > 2 && seen > answered {
                answered = seen;
                app.rig.port.push(Err("down"));
            }
            (seen > 2 && host.sweeping.try_lock().is_ok()).then_some(())
        })
        .await;
        let elaborations = |app: &App| {
            app.rig
                .port
                .seen_requests()
                .iter()
                .filter(|request| serde_json::to_string(request).unwrap().contains(crate::begin::tests::NOTE))
                .count()
        };
        let before = elaborations(&app);

        app.rig.port.push(Ok(output("r0", vec![call_event("c0", ASK_PLAYER_TOOL, json!({"question": "Which way?"}))])));
        let (status, body) = play_text(&app, &cookie, &timeline, "A crossroads.", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let view = settled_turn(&app, &cookie, &timeline).await;
        assert_eq!(view["turn"]["state"], "awaiting_player");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(elaborations(&app), before, "an open question runs nothing ahead");

        let token = view["turn"]["question"]["token"].as_str().unwrap().to_owned();
        app.rig.port.push(Ok(output("r1", vec![call_event("c1", END_TURN_TOOL, json!({}))])));
        app.rig.port.push(Ok(output("proj-0", vec![text_event("You choose.")])));
        let (status, body) = play_text(&app, &cookie, &timeline, "left", Some(&token)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        eventually(async || (elaborations(&app) > before).then_some(())).await;
    }
    #[tokio::test]
    async fn logout_revokes_the_cookie_even_when_heimdall_is_unreachable() {
        let app = app(vec![], &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let (status, _, _) = call(&app, Method::GET, "/api/timelines", Some(&cookie), None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, headers, _) = call(&app, Method::POST, "/api/auth/logout", Some(&cookie), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers[header::SET_COOKIE].to_str().unwrap().contains("Max-Age=0"));
        let (status, _, _) = call(&app, Method::GET, "/api/timelines", Some(&cookie), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    const A_BROWSER: &str = "203.0.113.9";
    const BEGIN_FLAGS: [&str; 5] = ["HttpOnly", "Secure", "SameSite=Lax", "Path=/ghostlight/", "Max-Age="];

    /// One request to an auth route as a browser behind nginx: its cookie jar
    /// and the `X-Real-IP` nginx stamps.
    async fn auth_call(
        app: &App,
        uri: &str,
        jar: &[(&str, &str)],
        real_ip: &str,
        body: Value,
    ) -> (StatusCode, Vec<String>, Value) {
        let cookie = jar
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-real-ip", real_ip);
        if !cookie.is_empty() {
            request = request.header(header::COOKIE, cookie);
        }
        let response = app
            .router
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let cookies = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap().to_owned())
            .collect();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, cookies, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn cookie_named<'a>(set_cookies: &'a [String], name: &str) -> Option<&'a String> {
        set_cookies.iter().find(|cookie| cookie.starts_with(&format!("{name}=")))
    }

    fn cookie_secret(set_cookie: &str) -> String {
        set_cookie.split(';').next().unwrap().split_once('=').unwrap().1.to_owned()
    }

    /// Begins a sign-in from a browser; returns its handle and begin secret.
    async fn begin_sign_in(app: &App, provider: &str, real_ip: &str) -> (String, String) {
        begin_with_invite(app, provider, real_ip, None).await
    }

    /// Begins a sign-in presenting `invite`, the way the page does at begin.
    async fn begin_with_invite(app: &App, provider: &str, real_ip: &str, invite: Option<&str>) -> (String, String) {
        let (status, cookies, body) = auth_call(
            app,
            "/api/auth/begin",
            &[],
            real_ip,
            json!({"key": Uuid::new_v4(), "provider": provider, "invite": invite}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let secret = cookie_secret(cookie_named(&cookies, "ghostlight_auth").expect("a begin cookie"));
        (body["handle"].as_str().unwrap().to_owned(), secret)
    }

    async fn complete(app: &App, handle: &str, jar: &[(&str, &str)]) -> (StatusCode, Vec<String>, Value) {
        auth_call(
            app,
            "/api/auth/complete",
            jar,
            A_BROWSER,
            json!({"handle": handle, "key": Uuid::new_v4()}),
        )
        .await
    }

    async fn invite(app: &App) -> String {
        app.state
            .catalog
            .lock()
            .await
            .mint_invite(Utc::now(), chrono::Duration::hours(1))
            .unwrap()
    }

    #[tokio::test]
    async fn begin_returns_the_attempt_and_binds_it_to_this_browser_with_a_private_cookie() {
        let app = app(vec![], &[]).await;
        let (status, cookies, body) = auth_call(
            &app,
            "/api/auth/begin",
            &[],
            A_BROWSER,
            json!({"key": Uuid::new_v4(), "provider": "google"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["handle"], "handle-1");
        assert_eq!(body["url"], "https://provider.invalid/authorize");
        assert_eq!(body["allowedOrigins"], json!(["https://provider.invalid"]));
        assert_eq!(*app.heimdall.begun.lock().unwrap(), vec![AuthProvider::Google]);
        let cookie = cookie_named(&cookies, "ghostlight_auth").expect("a begin cookie");
        for flag in BEGIN_FLAGS {
            assert!(cookie.contains(flag), "{flag} missing from {cookie}");
        }
        let max_age: i64 = cookie.split("Max-Age=").nth(1).unwrap().split(';').next().unwrap().parse().unwrap();
        assert!((1..=BEGIN_TTL_SECONDS).contains(&max_age), "{cookie}");
        assert_eq!(cookie_secret(cookie).len(), 64);
        assert!(!body.to_string().contains(&cookie_secret(cookie)), "the secret stays in the cookie");
    }

    #[tokio::test]
    async fn begin_refuses_a_provider_the_daemon_does_not_offer_and_asks_heimdall_nothing() {
        let app = app(vec![], &[]).await;
        for provider in ["twitch", "github", "GOOGLE", "", "discord,google"] {
            let (status, cookies, _) = auth_call(
                &app,
                "/api/auth/begin",
                &[],
                A_BROWSER,
                json!({"key": Uuid::new_v4(), "provider": provider}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{provider:?}");
            assert!(cookies.is_empty());
        }
        let (status, _, _) =
            auth_call(&app, "/api/auth/begin", &[], A_BROWSER, json!({"key": Uuid::new_v4()})).await;
        assert!(status.is_client_error(), "the provider is required");
        assert!(app.heimdall.begun.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn begin_refuses_a_receipt_that_is_not_a_live_pending_attempt_and_leaks_no_error_text() {
        let app = app(vec![], &[]).await;
        let bad = [
            Ok(FakeHeimdall::receipt("h", "authenticated", chrono::Duration::minutes(5))),
            Ok(FakeHeimdall::receipt("", "pending", chrono::Duration::minutes(5))),
            Ok(FakeHeimdall::receipt("h", "pending", chrono::Duration::minutes(-1))),
            Ok(AuthBeginReceipt {
                expires_at: "not a time".into(),
                ..FakeHeimdall::receipt("h", "pending", chrono::Duration::minutes(5))
            }),
            Err(anyhow::anyhow!("odin refused 10.0.0.7:17877")),
        ];
        for forced in bad {
            *app.heimdall.begin_override.lock().unwrap() = Some(forced);
            let (status, cookies, body) = auth_call(
                &app,
                "/api/auth/begin",
                &[],
                A_BROWSER,
                json!({"key": Uuid::new_v4(), "provider": "discord"}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
            assert!(cookies.is_empty());
            assert!(!body.to_string().contains("10.0.0.7"), "{body}");
        }
    }

    #[tokio::test]
    async fn a_handle_begun_in_one_browser_cannot_be_completed_from_another() {
        let app = app(vec![], &[]).await;
        let invite = invite(&app).await;
        let (handle, victim_secret) = begin_with_invite(&app, "google", "198.51.100.1", Some(&invite)).await;
        let (_, attacker_secret) = begin_sign_in(&app, "google", "198.51.100.2").await;
        app.heimdall.finish(&handle, "authenticated", "victim");
        for jar in [
            vec![],
            vec![("ghostlight_auth", "")],
            vec![("ghostlight_auth", attacker_secret.as_str())],
            vec![("ghostlight_session", victim_secret.as_str())],
        ] {
            let (status, cookies, _) = complete(&app, &handle, &jar).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{jar:?}");
            assert!(cookies.is_empty(), "no session for {jar:?}");
        }
        assert_eq!(*app.heimdall.completed.lock().unwrap(), 0, "Heimdall is not even asked");
        assert!(app.state.catalog.lock().await.invite_is_live(&invite, Utc::now()), "a refused completion spends no invite");
        let (status, cookies, body) =
            complete(&app, &handle, &[("ghostlight_auth", &victim_secret)]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(cookie_named(&cookies, "ghostlight_session").is_some());
    }

    #[tokio::test]
    async fn a_binding_is_single_use_and_spent_with_the_attempt() {
        let app = app(vec![], &[]).await;
        let invite = invite(&app).await;
        let (handle, secret) = begin_with_invite(&app, "discord", A_BROWSER, Some(&invite)).await;
        let jar = [("ghostlight_auth", secret.as_str())];
        let (status, cookies, _) = complete(&app, &handle, &jar).await;
        assert_eq!(status, StatusCode::ACCEPTED, "Heimdall says pending");
        assert!(cookies.is_empty());
        assert_eq!(complete(&app, &handle, &jar).await.0, StatusCode::ACCEPTED, "pending keeps the binding");
        app.heimdall.finish(&handle, "authenticated", "deru");
        let (status, cookies, body) = complete(&app, &handle, &jar).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let session = cookie_named(&cookies, "ghostlight_session").unwrap();
        for flag in ["HttpOnly", "Secure", "SameSite=Lax", "Path=/ghostlight/"] {
            assert!(session.contains(flag), "{session}");
        }
        let spent = cookie_named(&cookies, "ghostlight_auth").expect("the begin cookie is cleared");
        assert!(spent.contains("Max-Age=0"), "{spent}");
        let (status, cookies, _) = complete(&app, &handle, &jar).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "replay");
        assert!(cookies.is_empty());
        let (_, _, me) = call(&app, Method::GET, "/api/me", Some(&cookie_secret(session)), None).await;
        assert_eq!(me["signedIn"], true);
    }

    #[tokio::test]
    async fn a_denied_or_mismatched_completion_mints_no_session_and_spends_the_binding() {
        let app = app(vec![], &[]).await;
        let (handle, secret) = begin_sign_in(&app, "discord", A_BROWSER).await;
        let jar = [("ghostlight_auth", secret.as_str())];
        app.heimdall.finish(&handle, "denied", "");
        let (status, cookies, body) = complete(&app, &handle, &jar).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["status"], "denied");
        assert_eq!(body["error"], "the role is missing", "Heimdall's own denial reaches the player");
        assert!(cookie_named(&cookies, "ghostlight_session").is_none());
        app.heimdall.finish(&handle, "authenticated", "deru");
        assert_eq!(complete(&app, &handle, &jar).await.0, StatusCode::FORBIDDEN, "spent");
    }

    #[tokio::test]
    async fn a_failed_heimdall_completion_names_nothing_of_the_failure() {
        let app = app(vec![], &[]).await;
        let (handle, secret) = begin_sign_in(&app, "discord", A_BROWSER).await;
        *app.heimdall.fail_complete.lock().unwrap() = true;
        let (status, _, body) = complete(&app, &handle, &[("ghostlight_auth", &secret)]).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!body.to_string().contains("10.0.0.7"), "{body}");
        let (status, _, _) = complete(&app, "", &[("ghostlight_auth", &secret)]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn an_unknown_identity_needs_a_live_invite_and_a_known_one_does_not() {
        let app = app(vec![], &[]).await;
        let (handle, secret) = begin_sign_in(&app, "google", A_BROWSER).await;
        app.heimdall.finish(&handle, "authenticated", "deru");
        let (status, cookies, body) = complete(&app, &handle, &[("ghostlight_auth", &secret)]).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["status"], "refused");
        assert!(cookie_named(&cookies, "ghostlight_session").is_none());
        let invite = invite(&app).await;
        let (handle, secret) = begin_with_invite(&app, "google", A_BROWSER, Some(&invite)).await;
        app.heimdall.finish(&handle, "authenticated", "deru");
        let jar = [("ghostlight_auth", secret.as_str())];
        assert_eq!(complete(&app, &handle, &jar).await.0, StatusCode::OK);
        assert!(!app.state.catalog.lock().await.invite_is_live(&invite, Utc::now()), "complete spent the invite");
        let (handle, secret) = begin_sign_in(&app, "google", A_BROWSER).await;
        app.heimdall.finish(&handle, "authenticated", "deru");
        let (status, _, _) = complete(&app, &handle, &[("ghostlight_auth", &secret)]).await;
        assert_eq!(status, StatusCode::OK, "the second device needs no invite");
        assert_eq!(*app.heimdall.grants.lock().unwrap().last().unwrap(), false, "and asks for no grant");
        let mut catalog = app.state.catalog.lock().await;
        assert_eq!(catalog.sign_in("deru", None, Utc::now()).unwrap().unwrap(), "deru", "the same account, whichever device");
    }

    #[tokio::test]
    async fn begin_with_a_live_invite_grants_and_consumes_nothing_and_without_one_does_not() {
        let app = app(vec![], &[]).await;
        let invite = invite(&app).await;
        begin_with_invite(&app, "google", "198.51.100.1", Some(&invite)).await;
        begin_with_invite(&app, "google", "198.51.100.2", Some(&format!("  {invite}  "))).await;
        begin_with_invite(&app, "discord", "198.51.100.3", Some("")).await;
        begin_sign_in(&app, "google", "198.51.100.4").await;
        assert_eq!(*app.heimdall.grants.lock().unwrap(), vec![true, true, false, false]);
        assert!(app.state.catalog.lock().await.invite_is_live(&invite, Utc::now()), "begin spends nothing");
    }

    #[tokio::test]
    async fn a_dead_invite_is_refused_at_begin_before_heimdall_is_asked() {
        let app = app(vec![], &[]).await;
        let spent = invite(&app).await;
        let (handle, secret) = begin_with_invite(&app, "google", A_BROWSER, Some(&spent)).await;
        app.heimdall.finish(&handle, "authenticated", "deru");
        assert_eq!(complete(&app, &handle, &[("ghostlight_auth", &secret)]).await.0, StatusCode::OK);
        let expired = app
            .state
            .catalog
            .lock()
            .await
            .mint_invite(Utc::now() - chrono::Duration::hours(2), chrono::Duration::hours(1))
            .unwrap();
        let asked = app.heimdall.begun.lock().unwrap().len();
        for dead in [spent.as_str(), expired.as_str(), "never-minted"] {
            let (status, cookies, body) = auth_call(
                &app,
                "/api/auth/begin",
                &[],
                A_BROWSER,
                json!({"key": Uuid::new_v4(), "provider": "google", "invite": dead}),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{dead}");
            assert_eq!(body["error"], "that invite is spent or expired");
            assert!(cookies.is_empty());
        }
        assert_eq!(app.heimdall.begun.lock().unwrap().len(), asked, "Heimdall saw no begin");
    }

    #[tokio::test]
    async fn a_first_google_login_with_no_live_invite_is_refused_and_a_complete_body_cannot_carry_one() {
        let app = app(vec![], &[]).await;
        let invite = invite(&app).await;
        let (handle, secret) = begin_sign_in(&app, "google", A_BROWSER).await;
        app.heimdall.finish(&handle, "authenticated", "stranger");
        let jar = [("ghostlight_auth", secret.as_str())];
        let (status, _, body) = auth_call(
            &app,
            "/api/auth/complete",
            &jar,
            A_BROWSER,
            json!({"handle": handle, "key": Uuid::new_v4(), "invite": invite}),
        )
        .await;
        assert!(status.is_client_error(), "an invite at complete is not a field: {status}");
        assert_ne!(body["status"], "authenticated");
        let (status, cookies, body) = complete(&app, &handle, &jar).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["status"], "refused");
        assert!(cookie_named(&cookies, "ghostlight_session").is_none());
        assert!(app.state.catalog.lock().await.invite_is_live(&invite, Utc::now()), "the live invite was not redeemed by a browser that never presented it");
    }

    #[tokio::test]
    async fn an_identity_linked_to_another_principal_gets_no_session() {
        let app = app(vec![], &[]).await;
        let invite = invite(&app).await;
        {
            let mut catalog = app.state.catalog.lock().await;
            catalog.sign_in("first", Some(&invite), Utc::now()).unwrap().unwrap();
            catalog.link_identity("first", "second").unwrap();
        }
        let (handle, secret) = begin_sign_in(&app, "google", A_BROWSER).await;
        app.heimdall.finish(&handle, "authenticated", "second");
        let (status, cookies, body) = complete(&app, &handle, &[("ghostlight_auth", &secret)]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(cookie_named(&cookies, "ghostlight_session").is_none());
    }

    #[tokio::test]
    async fn the_auth_routes_throttle_a_client_by_its_real_ip_alone() {
        let app = app(vec![], &[]).await;
        let begin = |ip: &'static str| {
            auth_call(&app, "/api/auth/begin", &[], ip, json!({"key": Uuid::new_v4(), "provider": "discord"}))
        };
        let mut throttled = None;
        for attempt in 0..70 {
            if begin("198.51.100.7").await.0 == StatusCode::TOO_MANY_REQUESTS {
                throttled = Some(attempt);
                break;
            }
        }
        assert!(throttled.is_some_and(|attempt| attempt >= 30), "{throttled:?}");
        assert_eq!(begin("198.51.100.8").await.0, StatusCode::OK, "another address is not throttled");
        let (status, _, _) = complete(&app, "x", &[]).await;
        assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "A_BROWSER has its own count");
    }

    #[test]
    fn the_throttle_key_is_the_real_ip_header_or_a_shared_direct_bucket() {
        let mut headers = HeaderMap::new();
        assert_eq!(client_key(&headers), "direct");
        headers.insert("x-real-ip", HeaderValue::from_static("  "));
        assert_eq!(client_key(&headers), "direct");
        headers.insert("x-real-ip", HeaderValue::from_static(" 203.0.113.9 "));
        assert_eq!(client_key(&headers), "203.0.113.9");
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_refused_and_one_under_it_is_not() {
        let app = app(vec![], &[]).await;
        let key = |len: usize| json!({"key": "k".repeat(len), "provider": "google"});
        let (status, _, _) = auth_call(&app, "/api/auth/begin", &[], "198.51.100.3", key(5_000)).await;
        assert_eq!(status, StatusCode::OK, "a few kilobytes is an ordinary body");
        let (status, _, _) = auth_call(&app, "/api/auth/begin", &[], "198.51.100.3", key(BODY_LIMIT + 1)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn a_fatal_custody_signal_reaches_the_runtime_owner_with_its_organ() {
        let app = app(vec![], &[]).await;
        signal_fatal(&app.state, "app-session custody", &"the store moved");
        assert_eq!(
            app.fatal_events.lock().unwrap().try_recv().unwrap(),
            "app-session custody: the store moved"
        );
    }

    #[tokio::test]
    async fn playing_an_older_timeline_moves_the_pointer_to_it() {
        let app = app(vec![], &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let first = begin_one(&app, &cookie).await;
        let second = begin_one(&app, &cookie).await;
        let (_, _, me) = call(&app, Method::GET, "/api/me", Some(&cookie), None).await;
        assert_eq!(me["currentTimeline"], second.as_str());
        play_text(&app, &cookie, &first, "back to the start", None).await;
        let (_, _, me) = call(&app, Method::GET, "/api/me", Some(&cookie), None).await;
        assert_eq!(me["currentTimeline"], first.as_str());
        play_text(&app, &cookie, &first, "and again", None).await;
        let (_, _, me) = call(&app, Method::GET, "/api/me", Some(&cookie), None).await;
        assert_eq!(me["currentTimeline"], first.as_str(), "playing the current timeline leaves it");
    }

    #[tokio::test]
    async fn only_the_owner_reaches_a_timeline() {
        let app = app(vec![], &["alice", "mallory"]).await;
        let timeline = begin_one(&app, &app.cookies[0].clone()).await;
        let mallory = app.cookies[1].clone();
        let (status, _, _) = call(&app, Method::GET, &format!("/api/turn/{timeline}"), Some(&mallory), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = play_text(&app, &mallory, &timeline, "hello", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, _, listed) = call(&app, Method::GET, "/api/timelines", Some(&mallory), None).await;
        assert_eq!(listed["timelines"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn a_played_turn_shows_its_narration_in_the_turn_view() {
        let script = vec![
            output("r0", vec![call_event("c0", END_TURN_TOOL, json!({}))]),
            output("proj-0", vec![text_event("The room settles into quiet.")]),
        ];
        let app = app(script, &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_one(&app, &cookie).await;
        let (status, body) = play_text(&app, &cookie, &timeline, "I look around.", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let view = settled_turn(&app, &cookie, &timeline).await;
        assert_eq!(view["turn"]["state"], "closed");
        assert_eq!(view["turn"]["narration"], "The room settles into quiet.");
        assert!(view["turn"]["fault"].is_null());
        assert!(view["turn"]["question"].is_null());
    }

    #[tokio::test]
    async fn a_question_shows_and_only_its_own_token_answers_it() {
        let script = vec![
            output("r0", vec![call_event("c0", ASK_PLAYER_TOOL, json!({"question": "Which way?"}))]),
            output("r1", vec![call_event("c1", END_TURN_TOOL, json!({}))]),
            output("proj-0", vec![text_event("You choose.")]),
        ];
        let app = app(script, &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_one(&app, &cookie).await;
        play_text(&app, &cookie, &timeline, "A crossroads.", None).await;
        let view = settled_turn(&app, &cookie, &timeline).await;
        assert_eq!(view["turn"]["state"], "awaiting_player");
        assert_eq!(view["turn"]["question"]["text"], "Which way?");
        let token = view["turn"]["question"]["token"].as_str().unwrap().to_owned();
        let (status, _) = play_text(&app, &cookie, &timeline, "left", Some("forged")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = play_text(&app, &cookie, &timeline, "left", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "an answer must carry its question's token");
        let (status, _) = play_text(&app, &cookie, &timeline, "left", Some(&token)).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let view = settled_turn(&app, &cookie, &timeline).await;
        assert_eq!(view["turn"]["state"], "closed");
        // The spent token names nothing now.
        let (status, _) = play_text(&app, &cookie, &timeline, "again", Some(&token)).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    /// PA.f212: a turn that died on its model says so, with a fixed line and
    /// no endpoint text. PA.f214: an empty message with no turn open is refused.
    #[tokio::test]
    async fn a_model_fault_shows_a_fault_line_and_an_empty_play_on_no_turn_is_refused() {
        let app = app(vec![], &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let timeline = begin_one(&app, &cookie).await;
        let (status, _) = play_text(&app, &cookie, &timeline, "", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "an empty opening has nothing to continue");
        let (status, _) = play_text(&app, &cookie, &timeline, "Hello?", None).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let view = settled_turn(&app, &cookie, &timeline).await;
        assert_eq!(view["turn"]["fault"], PLAY_FAULT_LINE);
        let encoded = view.to_string();
        assert!(!encoded.contains("scripted port exhausted"), "{encoded}");
    }

    #[tokio::test]
    async fn two_timelines_isolate() {
        let script = vec![
            output("r0", vec![call_event("c0", END_TURN_TOOL, json!({}))]),
            output("proj-0", vec![text_event("Only here.")]),
        ];
        let app = app(script, &["alice"]).await;
        let cookie = app.cookies[0].clone();
        let a = begin_one(&app, &cookie).await;
        let b = begin_one(&app, &cookie).await;
        assert_ne!(a, b);
        let host_a = app.state.timelines.host(&a).await.unwrap();
        let host_b = app.state.timelines.host(&b).await.unwrap();
        let before_b = host_b.world.snapshot().await.unwrap();
        let before_a = host_a.world.snapshot().await.unwrap();
        // A real kernel commit on A.
        let owner = principal(&crate::app_session::secret_hash("heimdall-account:alice"));
        host_a
            .world
            .submit_principal(
                ghostlight::PrincipalCommandIntent {
                    id: ghostlight::CommandId::new(),
                    world_id: before_a.world_id,
                    expected_revision: before_a.revision,
                    body: ghostlight::CommandBody::AdvanceTime {
                        minutes: ghostlight::TickMinutes::new(5).unwrap(),
                    },
                },
                &owner,
            )
            .await
            .unwrap();
        play_text(&app, &cookie, &a, "I wait.", None).await;
        settled_turn(&app, &cookie, &a).await;
        let after_b = host_b.world.snapshot().await.unwrap();
        assert_eq!(before_b.revision, after_b.revision);
        assert_eq!(before_b.state_digest, after_b.state_digest);
        assert!(host_a.world.snapshot().await.unwrap().revision > before_a.revision);
        let (_, _, view_b) = call(&app, Method::GET, &format!("/api/turn/{b}"), Some(&cookie), None).await;
        assert!(view_b["turn"].is_null(), "a turn on A must not appear on B");
    }

    #[tokio::test]
    async fn one_pointer_across_devices() {
        let script = vec![output("r0", vec![call_event("c0", ASK_PLAYER_TOOL, json!({"question": "Which way?"}))])];
        let app = app(script, &["alice", "alice", "mallory"]).await;
        let (phone, pc) = (app.cookies[0].clone(), app.cookies[1].clone());
        let timeline = begin_one(&app, &phone).await;
        let (_, _, me) = call(&app, Method::GET, "/api/me", Some(&pc), None).await;
        assert_eq!(me["currentTimeline"], timeline.as_str());
        play_text(&app, &phone, &timeline, "A crossroads.", None).await;
        let on_phone = settled_turn(&app, &phone, &timeline).await;
        let (_, _, on_pc) = call(&app, Method::GET, &format!("/api/turn/{timeline}"), Some(&pc), None).await;
        assert_eq!(on_phone["turn"]["question"], on_pc["turn"]["question"]);
        assert_eq!(on_pc["turn"]["state"], "awaiting_player");
        let (_, _, other) = call(&app, Method::GET, "/api/me", Some(&app.cookies[2]), None).await;
        assert!(other["currentTimeline"].is_null());
    }

    #[tokio::test]
    async fn the_stream_serves_only_the_owner() {
        let app = app(vec![], &["alice", "mallory"]).await;
        let timeline = begin_one(&app, &app.cookies[0].clone()).await;
        let uri = format!("/api/turn/{timeline}/stream");
        let (status, _, _) = call(&app, Method::GET, &uri, Some(&app.cookies[1]), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let response = app
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&uri)
                    .header(header::COOKIE, format!("{COOKIE_NAME}={}", app.cookies[0]))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "text/event-stream");
    }

    /// Invites are minted on the operator's socket; the HTTP router has no
    /// invite path, from any peer, so the reverse proxy has nothing to forward.
    #[tokio::test]
    async fn no_http_path_mints_an_invite_even_from_loopback() {
        let app = app(vec![], &[]).await;
        for peer in ["127.0.0.1:1234", "203.0.113.9:1234"] {
            for uri in ["/admin/invite", "/invite", "/api/invite", "/api/admin/invite", "/admin"] {
                for method in [Method::POST, Method::GET] {
                    let mut request = Request::builder()
                        .method(method.clone())
                        .uri(uri)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(json!({"hours": 2}).to_string()))
                        .unwrap();
                    request.extensions_mut().insert(axum::extract::ConnectInfo(
                        peer.parse::<std::net::SocketAddr>().unwrap(),
                    ));
                    let response = app.router.clone().oneshot(request).await.unwrap();
                    assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {uri} from {peer}");
                }
            }
        }
    }

    async fn raw(app: &App, method: Method, uri: &str, peer: &str, proxy_header: Option<(&str, &str)>) -> (StatusCode, HeaderMap, String) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some((name, value)) = proxy_header {
            request = request.header(name, value);
        }
        let mut request = request.body(Body::empty()).unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(peer.parse::<std::net::SocketAddr>().unwrap()));
        let response = app.router.clone().oneshot(request).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, headers, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// `/cultnet/snapshot` is Idunn's route observation: it answers a direct
    /// loopback caller and finds no route for anything that came through the
    /// reverse proxy, which reaches the daemon from loopback too.
    #[tokio::test]
    async fn the_route_observation_is_not_reachable_through_the_proxy() {
        let app = app(vec![], &[]).await;
        for header in ["x-real-ip", "x-forwarded-for", "x-forwarded-proto", "x-forwarded-host", "forwarded"] {
            let (status, _, _) =
                raw(&app, Method::POST, "/cultnet/snapshot", "127.0.0.1:1", Some((header, "203.0.113.9"))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{header} from the proxy on loopback");
        }
        let (status, _, _) = raw(&app, Method::POST, "/cultnet/snapshot", "203.0.113.9:1", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "a non-loopback peer");
        let (status, _, _) = raw(&app, Method::POST, "/cultnet/snapshot", "127.0.0.1:1", None).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "a direct loopback caller reaches the handler");
    }

    /// The page is three embedded files with a script-free policy. Its script
    /// renders server text only as text, and no file names the connector key.
    #[tokio::test]
    async fn the_page_is_served_unauthenticated_under_a_strict_policy() {
        let app = app(vec![], &[]).await;
        for (uri, kind) in [("/", "text/html"), ("/page.css", "text/css"), ("/page.js", "text/javascript")] {
            let (status, headers, body) = raw(&app, Method::GET, uri, "203.0.113.9:1", Some(("x-real-ip", "203.0.113.9"))).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert!(headers[header::CONTENT_TYPE].to_str().unwrap().starts_with(kind), "{uri}");
            let policy = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
            assert!(policy.contains("script-src 'self'") && !policy.contains("unsafe-"), "{policy}");
            assert!(!body.contains("connection-ghostlight") && !body.contains("CREDENTIALS_DIRECTORY"), "{uri}");
            if uri == "/" {
                assert!(!body.contains("<script>") && !body.contains(" onclick="), "no inline script in the page");
            }
            assert!(!body.contains("style: \"") && !body.contains(" style=\""), "{uri}: inline styles are blocked by the policy");
            if uri == "/page.js" {
                for sink in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval(", "new Function"] {
                    assert!(!body.contains(sink), "the script must not use {sink}");
                }
            }
        }
        let (status, _, _) = raw(&app, Method::GET, "/page.js", "203.0.113.9:1", None).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn answer_token_admits_only_two_present_and_equal_tokens() {
        assert!(answer_token_admits(Some("a"), Some("a")));
        assert!(!answer_token_admits(Some("a"), Some("b")));
        assert!(!answer_token_admits(None, Some("a")));
        assert!(!answer_token_admits(None, None));
        assert!(!answer_token_admits(Some(""), None));
    }

    /// The Eve surface, the mesh publisher and the static host do not return.
    /// Heimdall's and Idunn's own Odin and CultMesh discovery code is the
    /// restored sign-in and presence machinery, not the surface.
    #[test]
    fn no_eve_surface_code_returns() {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let production = text.split("\n#[cfg(test)]").next().unwrap();
            for line in production.lines().filter(|line| !line.trim_start().starts_with("//")) {
                let eve_word = line
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|word| word == "eve" || word == "Eve");
                if eve_word
                    || line.contains("ServeDir")
                    || line.contains("MeshPublisher")
                    || line.contains("mesh::")
                    || line.contains("/api/eve")
                    || line.contains("gamecult.eve")
                {
                    found.push(format!("{}: {line}", path.display()));
                }
            }
        }
        assert!(found.is_empty(), "{found:#?}");
    }

    #[test]
    fn the_connector_key_credential_is_named_in_one_production_file() {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let production = text.split("\n#[cfg(test)]").next().unwrap();
            if production.contains("GHOSTLIGHT_CONNECTOR_KEY_FILE") {
                files.push(path.file_name().unwrap().to_string_lossy().into_owned());
            }
        }
        assert_eq!(files, vec!["runtime.rs".to_owned()]);
    }

    /// A probe for the page, not part of the suite: serves the real router over
    /// a scripted model so a browser can be pointed at it. `GHOSTLIGHT_PROBE_PORT`
    /// names the loopback port, `GHOSTLIGHT_PROBE_SECONDS` how long it serves,
    /// and `GHOSTLIGHT_PROBE_MODE=seeding` leaves a vault Begin seeding for good.
    /// `/probe/login` sets alice's session cookie, standing in for Heimdall.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn serve_the_page_for_a_browser_probe() {
        struct NoVaults;
        impl crate::begin::Vaults for NoVaults {
            fn offers(&self) -> Vec<crate::begin::VaultOffer> {
                vec![]
            }
            fn open(&self, _: &str, _: Option<&str>) -> anyhow::Result<crate::begin::VaultSeed> {
                anyhow::bail!("no vault")
            }
            fn evidence(&self, _: &str, _: Option<&str>) -> anyhow::Result<Arc<dyn ghostlight::EvidenceSource>> {
                anyhow::bail!("no vault")
            }
        }
        let seeding = std::env::var("GHOSTLIGHT_PROBE_MODE").as_deref() == Ok("seeding");
        let port: u16 = std::env::var("GHOSTLIGHT_PROBE_PORT").unwrap().parse().unwrap();
        let seconds: u64 = std::env::var("GHOSTLIGHT_PROBE_SECONDS").map_or(1200, |value| value.parse().unwrap());
        let narration = "The ash on the road is warm underfoot, and the gate ahead stands open as if it had been waiting. \
Smoke leans from the chimneys of the low town beyond it. A woman at the toll hut watches you without pretending not to.\n\n\
\"You are late,\" she says, and does not say for what. Behind her a child counts coins into a tin, loudly, so you will hear.";
        let script = vec![
            output("r0", vec![call_event("c0", END_TURN_TOOL, json!({}))]),
            output("proj-0", vec![text_event(narration)]),
            output("r1", vec![call_event("c1", ASK_PLAYER_TOOL, json!({"question": "Which way do you take?"}))]),
            output("r2", vec![call_event("c2", END_TURN_TOOL, json!({}))]),
            output("proj-1", vec![text_event("You take the lower road, and the dogs do not bark.")]),
        ];
        // "long": forty closed turns, enough to page the scrollback past one page.
        let script = if std::env::var("GHOSTLIGHT_PROBE_MODE").as_deref() == Ok("long") {
            (0..40)
                .flat_map(|n| {
                    [
                        output(&format!("r{n}"), vec![call_event(&format!("c{n}"), END_TURN_TOOL, json!({}))]),
                        output(&format!("p{n}"), vec![text_event(&format!("Narration {n}: the road goes on, and so do you."))]),
                    ]
                })
                .collect()
        } else {
            script
        };
        let mut app = if seeding { app_over(deferred_rig(), &["alice"]).await } else { app(script, &["alice"]).await };
        if !seeding {
            app.state.vaults = Arc::new(NoVaults);
        }
        let cookie = app.cookies[0].clone();
        let router = service_router(app.state.clone()).route(
            "/probe/login",
            axum::routing::get(move || {
                let cookie = cookie.clone();
                async move {
                    (
                        StatusCode::SEE_OTHER,
                        [
                            (header::LOCATION, "/".to_owned()),
                            (header::SET_COOKIE, format!("{COOKIE_NAME}={cookie}; Path=/; HttpOnly; SameSite=Lax")),
                        ],
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let serve = axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>());
        let _ = tokio::time::timeout(Duration::from_secs(seconds), serve).await;
    }
}
