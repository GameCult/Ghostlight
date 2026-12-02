//! The Deru API: JSON over HTTPS behind the Heimdall session cookie.
//!
//! Handlers hold no game state and call no model. They read the catalog and
//! the turn record, and every command goes through `begin` or
//! `PlayTable::admit`/`execute`, the only writers.

use crate::{
    begin::{BeginRequest, begin},
    play::{Admission, OpenQuestion, PlayError, PlayRequest, PlayTurnState, PlayTurnView},
    runtime::AppState,
};
use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use ghostlight::{CommandId, VerifiedPrincipalEvidence};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{convert::Infallible, net::SocketAddr, time::Duration};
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
        .route("/api/auth/begin", post(auth_begin))
        .route("/api/auth/complete", post(auth_complete))
        .route("/api/auth/logout", post(auth_logout))
        .route("/admin/invite", post(mint_invite))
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
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .map(str::trim)
        .find_map(|cookie| cookie.strip_prefix(&format!("{COOKIE_NAME}=")))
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

async fn me(headers: HeaderMap, State(state): State<AppState>) -> Response {
    let Some(principal) = authenticated_principal(&headers, &state).await else {
        return reply(StatusCode::OK, json!({"signedIn": false}));
    };
    let catalog = state.catalog.lock().await;
    let player = catalog.player(principal.account_subject_hash());
    reply(
        StatusCode::OK,
        json!({
            "signedIn": true,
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
            json!({
                "timeline": timeline.id,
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
    reply(StatusCode::OK, json!({"vaults": state.vaults.names()}))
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
        &principal,
        BeginRequest {
            key: body.key,
            title: body.title,
            name: body.name,
            brief: body.brief,
            vault: body.vault,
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
        let current = catalog.player(&account).and_then(|player| player.timeline.as_deref());
        if current != Some(body.timeline.as_str())
            && let Err(error) = catalog.set_current(&account, &body.timeline)
        {
            tracing::warn!(%error, "the player's pointer could not move");
        }
    }
    let host = match state.timelines.host(&body.timeline).await {
        Ok(host) => host,
        Err(error) => {
            tracing::error!(%error, timeline = %body.timeline, "the timeline could not open");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the timeline could not open");
        }
    };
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
    let _ = host.changes.send(());
    let spawned = host.clone();
    tokio::spawn(async move {
        if let Err(error) = spawned.play.execute(admitted, &principal).await {
            let turn_id = spawned.play.current_turn_view().await.map(|view| view.turn_id);
            tracing::warn!(%error, ?turn_id, "a play turn ended in error");
        }
        let _ = spawned.changes.send(());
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
}

async fn auth_begin(State(state): State<AppState>, Json(body): Json<AuthBeginBody>) -> Response {
    match state.heimdall.begin(&body.key).await {
        Ok(receipt)
            if receipt.status == "pending"
                && !receipt.handle.is_empty()
                && receipt
                    .expires_at
                    .parse::<DateTime<Utc>>()
                    .is_ok_and(|expiry| expiry > Utc::now()) =>
        {
            reply(
                StatusCode::OK,
                json!({
                    "handle": receipt.handle,
                    "url": receipt.navigation.url,
                    "allowedOrigins": receipt.navigation.allowed_origins,
                }),
            )
        }
        Ok(_) => refuse(StatusCode::BAD_GATEWAY, "Heimdall returned an invalid authentication attempt."),
        Err(error) => refuse(StatusCode::BAD_GATEWAY, error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthCompleteBody {
    handle: String,
    key: String,
    /// The invite token the sign-in link carried, if any.
    #[serde(default)]
    invite: Option<String>,
}

async fn auth_complete(
    State(state): State<AppState>,
    Json(body): Json<AuthCompleteBody>,
) -> Response {
    if body.handle.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "Authentication completion omitted its opaque handle.");
    }
    let completion = match state.heimdall.complete(&body.handle, &body.key).await {
        Ok(value) => value,
        Err(error) => return refuse(StatusCode::FORBIDDEN, error),
    };
    if completion.status == "pending" {
        return reply(StatusCode::ACCEPTED, json!({"status": "pending"}));
    }
    if completion.status != "authenticated" || completion.handle.as_deref() != Some(body.handle.as_str()) {
        let message = completion
            .error
            .clone()
            .unwrap_or_else(|| "Heimdall denied access.".into());
        return reply(StatusCode::FORBIDDEN, json!({"status": "denied", "error": message}));
    }
    let admission = match state.heimdall.verify_completion(completion).await {
        Ok(admission) => admission,
        Err(error) => return reply(StatusCode::FORBIDDEN, json!({"status": "denied", "error": error.to_string()})),
    };
    // No account and no live invite: refused, never enrolled. The invite is
    // consumed only with the account it creates.
    match state
        .catalog
        .lock()
        .await
        .sign_in(admission.account_id(), body.invite.as_deref(), Utc::now())
    {
        Ok(Ok(_)) => {}
        Ok(Err(refusal)) => {
            return reply(StatusCode::FORBIDDEN, json!({"status": "refused", "error": refusal.to_string()}));
        }
        Err(error) => {
            tracing::error!(%error, "the account catalog could not record a sign-in");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the sign-in could not be recorded");
        }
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
                return reply(StatusCode::FORBIDDEN, json!({"status": "denied", "error": error.to_string()}));
            }
        }
    };
    let mut response = reply(StatusCode::OK, json!({"status": "authenticated"}));
    response
        .headers_mut()
        .insert(header::SET_COOKIE, session_cookie(&token, expires_at, Utc::now()));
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InviteBody {
    hours: u32,
}

/// The operator's mint: loopback only, like the daemon's other service doors.
/// Returns the token once; the catalog keeps only its hash.
async fn mint_invite(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
    Json(body): Json<InviteBody>,
) -> Response {
    if !peer.ip().is_loopback() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if body.hours == 0 || body.hours > 24 * 30 {
        return refuse(StatusCode::BAD_REQUEST, "an invite lives between 1 hour and 30 days");
    }
    match state
        .catalog
        .lock()
        .await
        .mint_invite(Utc::now(), chrono::Duration::hours(i64::from(body.hours)))
    {
        Ok(token) => reply(StatusCode::OK, json!({"invite": token})),
        Err(error) => {
            tracing::error!(%error, "an invite could not be minted");
            refuse(StatusCode::INTERNAL_SERVER_ERROR, "the invite could not be minted")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app_session::AppSessionOwner,
        begin::tests::{Rig, one_vault, principal, rig},
        heimdall::{HeimdallClient, VerifiedSessionAdmission},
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

    struct App {
        router: Router,
        state: AppState,
        rig: Rig,
        cookies: Vec<String>,
    }

    /// An app over a scripted model with one signed-in session per entry of
    /// `accounts` (the same account twice is the same player on two devices).
    async fn app(script: Vec<ghostlight::InferenceOutput>, accounts: &[&str]) -> App {
        let rig = rig(script);
        let key = rig.directory.path().join("session.key");
        std::fs::write(&key, [17_u8; 32]).unwrap();
        let mut sessions =
            AppSessionOwner::open(rig.directory.path().join("service/app-sessions-v2.cc"), &key)
                .unwrap();
        let cookies = accounts
            .iter()
            .enumerate()
            .map(|(index, account)| {
                sessions
                    .create_session(VerifiedSessionAdmission::fixture(
                        *account,
                        format!("heimdall-session-{index}"),
                        1,
                        Utc::now() + chrono::Duration::hours(1),
                        Utc::now() + chrono::Duration::days(1),
                        "fixture-refresh",
                    ))
                    .unwrap()
            })
            .collect();
        let (fatal, _) = tokio::sync::mpsc::unbounded_channel();
        let state = AppState {
            catalog: rig.catalog.clone(),
            timelines: rig.timelines.clone(),
            vaults: one_vault(),
            sessions: Arc::new(Mutex::new(sessions)),
            heimdall: Arc::new(HeimdallClient::fixture()),
            runtime_id: "ghostlight-test".into(),
            runtime_health: None,
            fatal,
        };
        App {
            router: service_router(state.clone()),
            state,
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

    #[tokio::test]
    async fn a_sign_in_heimdall_cannot_confirm_mints_no_session() {
        let app = app(vec![], &[]).await;
        let (status, headers, _) = call(
            &app,
            Method::POST,
            "/api/auth/complete",
            None,
            Some(json!({"handle": "attempt", "key": "k", "invite": "any"})),
        )
        .await;
        assert_ne!(status, StatusCode::OK);
        assert!(headers.get(header::SET_COOKIE).is_none());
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

    #[tokio::test]
    async fn the_invite_mint_is_loopback_only_and_its_token_enrols_once() {
        let app = app(vec![], &[]).await;
        let mint = |peer: &str| {
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/admin/invite")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"hours": 2}).to_string()))
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
            request
        };
        let refused = app.router.clone().oneshot(mint("203.0.113.9:1234")).await.unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let minted = app.router.clone().oneshot(mint("127.0.0.1:1234")).await.unwrap();
        assert_eq!(minted.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&to_bytes(minted.into_body(), 1 << 20).await.unwrap()).unwrap();
        let token = body["invite"].as_str().unwrap();
        let mut catalog = app.state.catalog.lock().await;
        assert!(catalog.sign_in("google:deru", Some(token), Utc::now()).unwrap().is_ok());
        assert!(catalog.sign_in("google:other", Some(token), Utc::now()).unwrap().is_err());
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
            if production.contains("connector-key") {
                files.push(path.file_name().unwrap().to_string_lossy().into_owned());
            }
        }
        assert_eq!(files, vec!["runtime.rs".to_owned()]);
    }
}
