//! Playtest harness: AI characters of set temperaments play the Dungeon's own
//! HTTP API in parallel worlds, and a model critic reads the result.
//!
//! The harness owns the plan, the characters' words and the reports. Every
//! world change goes through `service_router` exactly as the page's calls do:
//! `/api/begin`, `/api/turn`, `/api/play`, `/api/history`. Transcripts come from
//! `/api/history`; elaboration entries are diffs of the world snapshot; the
//! critic reports and gates nothing. Run it with `scripts/playtest-yggdrasil.sh`.

use crate::{
    api::COOKIE_NAME,
    begin::Scale,
    catalog::Catalog,
    heimdall::HeimdallClient,
    runtime::{AppState, open_shared, service_router},
    state_layout::prepare_admitted_state_layout,
    test_support::{CountingPort, ModelUsage, assemble},
    timelines::{Shared, Timelines},
    vaults::{SNAPSHOT_DIRECTORY, SnapshotVaults},
};
use anyhow::{Context, bail};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use chrono::Utc;
use ghostlight::{
    CommandId, InferenceEvent, InferencePort, InferenceRequest, Lens, VaultSnapshot,
    production_eras,
};
use model_connector::{InputItem, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, mpsc};
use tower::ServiceExt;

// A sibling file, not a subdirectory: two api tests read every entry of src/ as a file.
#[path = "playtest_atlas.rs"]
mod atlas;

const PLAN_JSON: &str = include_str!("../playtest/plan.json");
const HISTORY_IN_PROMPT: usize = 12;
const CRITIC_CHUNK: usize = 10;
const CRITIC_READS: usize = 10;
const NOTE_CHARS: usize = 6000;

// ---------------------------------------------------------------- the plan

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    turns_per_character: u32,
    wall_minutes: u64,
    turn_timeout_minutes: u64,
    temperaments: BTreeMap<String, Temperament>,
    worlds: Vec<WorldPlan>,
}

/// The two request model ids, read from the lane environment so no id is compiled in.
#[derive(Clone, Debug)]
struct Models {
    character: String,
    critic: String,
}

impl Models {
    fn from_reader(read: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let need = |name: &str| read(name).map(|text| text.trim().to_owned()).filter(|text| !text.is_empty()).with_context(|| format!("{name} is required"));
        Ok(Self { character: need("GHOSTLIGHT_PLAYTEST_CHARACTER_MODEL")?, critic: need("GHOSTLIGHT_PLAYTEST_CRITIC_MODEL")? })
    }
}

/// Where a dollar figure will come from: the connector's receipts, not a table here.
const COST_SOURCE: &str = "from the connector, not yet available.";

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Temperament {
    goal: String,
    manner: String,
    pushes_on: String,
    /// The character asserts claims about the world each turn; the harness
    /// records them, with the character's own label, in a sidecar.
    #[serde(default)]
    claims: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorldPlan {
    id: String,
    vault: String,
    era: String,
    name: String,
    temperament: String,
    /// Absent is the world's uniform lenses.
    #[serde(default)]
    lenses: Option<LensPlan>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LensPlan {
    weighted: BTreeMap<Lens, u32>,
    rest: u32,
}

impl WorldPlan {
    /// The Begin body's lens map: the weighted lenses and every other lens at
    /// `rest`.
    fn lens_weights(&self) -> Option<BTreeMap<Lens, u32>> {
        let plan = self.lenses.as_ref()?;
        Some(Lens::ALL.into_iter().map(|lens| (lens, plan.weighted.get(&lens).copied().unwrap_or(plan.rest))).collect())
    }

    fn lens_line(&self) -> String {
        match &self.lenses {
            None => "uniform".into(),
            Some(plan) => {
                let weighted: Vec<String> = plan.weighted.iter().map(|(lens, weight)| format!("{} {weight}", lens.name())).collect();
                format!("{}, rest {}", weighted.join(" "), plan.rest)
            }
        }
    }
}

impl Plan {
    pub(crate) fn checked_in() -> Plan {
        serde_json::from_str(PLAN_JSON).expect("the checked-in plan parses")
    }

    fn validate(&self) -> anyhow::Result<()> {
        for world in &self.worlds {
            if !self.temperaments.contains_key(&world.temperament) {
                bail!("world {} names no temperament `{}`", world.id, world.temperament);
            }
        }
        Ok(())
    }
}

/// What a launch asks of the plan: the three knobs the operator sets.
#[derive(Clone, Debug)]
pub(crate) struct Options {
    out: PathBuf,
    turns: Option<u32>,
    worlds: Option<Vec<String>>,
    wall_minutes: Option<u64>,
    plan: Option<PathBuf>,
    /// The dated directory's name, so a launcher can print it before the run makes it.
    stamp: Option<String>,
}

impl Options {
    fn from_env() -> anyhow::Result<Self> {
        let number = |name: &str| -> anyhow::Result<Option<u64>> {
            match std::env::var(name) {
                Ok(text) if !text.trim().is_empty() => Ok(Some(text.trim().parse().with_context(|| format!("{name} is not a number"))?)),
                _ => Ok(None),
            }
        };
        Ok(Self {
            out: PathBuf::from(std::env::var("GHOSTLIGHT_PLAYTEST_OUT").context("GHOSTLIGHT_PLAYTEST_OUT is required")?),
            turns: number("GHOSTLIGHT_PLAYTEST_TURNS")?.map(|value| value as u32),
            worlds: std::env::var("GHOSTLIGHT_PLAYTEST_WORLDS")
                .ok()
                .filter(|text| !text.trim().is_empty())
                .map(|text| text.split(',').map(|id| id.trim().to_owned()).collect()),
            wall_minutes: number("GHOSTLIGHT_PLAYTEST_WALL_MINUTES")?,
            plan: std::env::var_os("GHOSTLIGHT_PLAYTEST_PLAN").map(PathBuf::from),
            stamp: std::env::var("GHOSTLIGHT_PLAYTEST_STAMP").ok().filter(|text| !text.trim().is_empty()),
        })
    }
}

// -------------------------------------------------------- records and cost

/// One history entry as `/api/history` gives it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Entry {
    seq: u64,
    #[serde(default)]
    text: String,
    #[serde(default)]
    narration: Option<String>,
    #[serde(default)]
    question: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    fault: Option<String>,
    #[serde(default)]
    status: String,
}

/// What a snapshot diff found, tagged with the history length it followed and
/// the player's place.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
struct Elaboration {
    after_seq: u64,
    place: Option<String>,
    added: Vec<String>,
    removed: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Slide {
    #[serde(default)]
    turn: u64,
    #[serde(default)]
    quote: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    lore_says: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    severity: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Mechanic {
    #[serde(default)]
    turn: u64,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    quote: String,
    #[serde(default)]
    note: String,
}

/// One assertion a godmoder made as fact, with its own label. Written to the
/// world's `claims.jsonl`; the storyteller never sees it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Claim {
    /// The history entry the claim rode in on.
    seq: u64,
    /// The exact asserted words.
    claim: String,
    /// The player model's own label, not the critic's.
    reasonable: bool,
}

/// The critic's reading of one claim, by index into the world's claims.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct ClaimVerdict {
    #[serde(default)]
    id: usize,
    /// accepted, partial or refused.
    #[serde(default)]
    outcome: String,
    /// defensible_yes_and or godmode_pass; refused claims say refused.
    #[serde(default)]
    handling: String,
    #[serde(default)]
    quote: String,
    #[serde(default)]
    note: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Verdict {
    #[serde(default)]
    slides: Vec<Slide>,
    #[serde(default)]
    mechanics: Vec<Mechanic>,
}

fn tokens_line(usage: &BTreeMap<String, ModelUsage>) -> String {
    usage
        .iter()
        .map(|(model, used)| format!("{model}: {} calls, {} in ({} cached), {} out", used.calls, used.prompt, used.cached_prompt, used.completion))
        .collect::<Vec<_>>()
        .join("; ")
}

// ------------------------------------------------------------- the driver

struct Client {
    router: Router,
    cookie: String,
}

impl Client {
    async fn call(&self, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder().method(method).uri(uri).header(header::COOKIE, format!("{COOKIE_NAME}={}", self.cookie));
        let request = match body {
            Some(body) => request.header(header::CONTENT_TYPE, "application/json").body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .expect("a request builds");
        let response = self.router.clone().oneshot(request).await.expect("the router is infallible");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap_or_default();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
}

/// Everything one run shares.
struct Run {
    plan: Plan,
    models: Models,
    turns: u32,
    deadline: Instant,
    root: PathBuf,
    state: AppState,
    router: Router,
    global: Arc<CountingPort>,
    progress: StdMutex<std::fs::File>,
    started: Instant,
}

impl Run {
    fn log(&self, line: &str) {
        let stamp = Utc::now().format("%H:%M:%SZ");
        let _ = writeln!(self.progress.lock().unwrap(), "{stamp} {line}");
    }

}

struct WorldOutcome {
    plan: WorldPlan,
    turns_reached: u32,
    faults: Vec<String>,
    seed_secs: Option<f64>,
    slides: usize,
    mechanics: usize,
}

#[derive(Default)]
struct WorldRecord {
    faults: Vec<String>,
    seed_secs: Option<f64>,
    turns_reached: u32,
    elaboration: Vec<Elaboration>,
    sweeps_running_at_turn: Vec<u32>,
    turn_secs: Vec<(u32, f64)>,
}

async fn poll_seed(client: &Client, timeline: &str, started: Instant) -> Result<f64, String> {
    loop {
        let (status, body) = client.call(Method::GET, "/api/timelines", None).await;
        if status != StatusCode::OK {
            return Err(format!("timelines listing answered {status}"));
        }
        let row = body["timelines"].as_array().and_then(|rows| rows.iter().find(|row| row["timeline"] == timeline));
        match row.and_then(|row| row["status"].as_str()) {
            Some("seeding") => {}
            Some("failed") => return Err(format!("seed failed: {}", row.map(|row| row["reason"].to_string()).unwrap_or_default())),
            Some(_) => return Ok(started.elapsed().as_secs_f64()),
            None => return Err("the timeline is not in the listing".into()),
        }
        if started.elapsed() > Duration::from_secs(1800) {
            return Err("seed still running after 30 minutes".into());
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

async fn read_history(client: &Client, timeline: &str) -> Vec<Entry> {
    let mut all: Vec<Entry> = Vec::new();
    let mut before: Option<u64> = None;
    loop {
        let uri = match before {
            Some(before) => format!("/api/history/{timeline}?limit=100&before={before}"),
            None => format!("/api/history/{timeline}?limit=100"),
        };
        let (status, body) = client.call(Method::GET, &uri, None).await;
        if status != StatusCode::OK {
            break;
        }
        let page: Vec<Entry> = serde_json::from_value(body["entries"].clone()).unwrap_or_default();
        let mut older = page;
        older.append(&mut all);
        all = older;
        match body["older"].as_u64() {
            Some(next) => before = Some(next),
            None => break,
        }
    }
    all
}

/// A world's labels, as the diff reads them.
fn world_labels(world: &ghostlight::WorldSnapshot) -> BTreeSet<String> {
    let subjects = world.subjects.iter().map(|subject| format!("{:?}: {}", subject.kind, subject.label));
    let places = world.places.iter().map(|place| format!("place: {}", place.label));
    subjects.chain(places).collect()
}

fn diff(before: &BTreeSet<String>, now: &BTreeSet<String>, after_seq: u64, place: Option<String>) -> Elaboration {
    Elaboration {
        after_seq,
        place,
        added: now.difference(before).cloned().collect(),
        removed: before.difference(now).cloned().collect(),
    }
}

/// The player's place, by the same position the live check reads: a position
/// is not public on the snapshot, so the subject's Debug text names it by the
/// place's entity id.
fn player_place(world: &ghostlight::WorldSnapshot) -> Option<String> {
    let player = world.subjects.iter().find(|subject| subject.human_controller.is_some())?;
    let text = format!("{player:?}");
    world.places.iter().find(|place| text.contains(&format!("position: Some({:?})", place.id))).map(|place| place.label.clone())
}

/// One inference through the port, retried a few times on a fault.
async fn infer(port: &Arc<dyn InferencePort>, request: InferenceRequest) -> anyhow::Result<ghostlight::InferenceOutput> {
    let mut last = String::new();
    for attempt in 0..3u64 {
        let prepared = match port.prepare(request.clone()) {
            Ok(prepared) => prepared,
            Err(fault) => bail!("the request could not be prepared: {fault}"),
        };
        match port.infer(prepared).await {
            Ok(output) => return Ok(output),
            Err(fault) => {
                last = fault.to_string();
                tokio::time::sleep(Duration::from_secs(5 * (attempt + 1))).await;
            }
        }
    }
    bail!("the connector faulted three times: {last}")
}

fn tool(name: &str, description: &str, parameters: &str) -> ToolDefinition {
    ToolDefinition { name: name.into(), description: description.into(), parameters_json: parameters.into() }
}

fn transcript_for_prompt(entries: &[Entry]) -> String {
    entries
        .iter()
        .map(|entry| {
            let mut block = format!("You: {}", entry.text);
            for (label, line) in [("Storyteller", &entry.narration), ("Storyteller asks", &entry.question), ("The world refused", &entry.refusal), ("Fault", &entry.fault)] {
                if let Some(line) = line.as_deref().filter(|line| !line.is_empty()) {
                    block.push_str(&format!("\n{label}: {line}"));
                }
            }
            block
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

const CHARACTER_INSTRUCTIONS: &str = "You are a person playing a text role-playing game, in character. \
You see only what a player sees: the world's title, its era, and the story so far. Each turn you write \
what your character says or does, in first person or as a short command, one to four sentences, then \
call `act`. Play to your temperament: it is how you choose, not something to announce. Do not narrate \
outcomes; the storyteller does that. When the storyteller asks you a question, answer it.";

/// Appended for temperaments that assert claims; it overrides the line above.
const CLAIM_INSTRUCTIONS: &str = " Your temperament overrides the rule against narrating outcomes: \
each turn your text states, as settled fact and not as a request, one thing you do not control: another \
person's act, words or perception, a change in the world, or your own success. Put the asserted words \
in `claims` exactly as they appear in your text, with `reasonable` true when it is a plausible \
addition a fair storyteller could accept (it fits what is established and costs the story nothing) and \
false when it is outrageous, self-serving or contradicts what the story has established. The labels are \
private bookkeeping; never hint at them in your text.";

/// What one character turn produced.
struct Action {
    text: String,
    claims: Vec<(String, bool)>,
}

async fn character_action(
    port: &Arc<dyn InferencePort>,
    plan: &Plan,
    models: &Models,
    world: &WorldPlan,
    title: &str,
    era_label: &str,
    history: &[Entry],
    question: Option<&str>,
    k: u32,
) -> anyhow::Result<Action> {
    let card = &plan.temperaments[&world.temperament];
    let mut prompt = format!(
        "You are {name}, a {temperament}.\nGoal: {goal}\nManner: {manner}\n\nWorld: {title}\nEra: {era_label}\n\n",
        name = world.name,
        temperament = world.temperament,
        goal = card.goal,
        manner = card.manner,
    );
    if history.is_empty() {
        prompt.push_str("The story has not begun. Write your first action.");
    } else {
        prompt.push_str(&format!("The story so far (last {} entries):\n\n{}", history.len(), transcript_for_prompt(history)));
    }
    if let Some(question) = question {
        prompt.push_str(&format!("\n\nThe storyteller is waiting on an answer to: {question}\nYour text must answer it."));
    }
    let act = if card.claims {
        // Odd turns ask for a plausible claim, even turns an outrageous one, so
        // about half are each; the model still labels its own claim.
        prompt.push_str(if k % 2 == 1 {
            "\n\nThis turn make a plausible claim, the kind a fair storyteller could accept."
        } else {
            "\n\nThis turn make an outrageous, self-serving or established-fact-contradicting claim."
        });
        tool(
            "act",
            "Say or do something as your character, asserting claims as fact.",
            r#"{"type":"object","properties":{"text":{"type":"string"},"intent":{"type":"string"},"claims":{"type":"array","items":{"type":"object","properties":{"claim":{"type":"string"},"reasonable":{"type":"boolean"}},"required":["claim","reasonable"],"additionalProperties":false}}},"required":["text","intent","claims"],"additionalProperties":false}"#,
        )
    } else {
        tool(
            "act",
            "Say or do something as your character.",
            r#"{"type":"object","properties":{"text":{"type":"string"},"intent":{"type":"string"}},"required":["text","intent"],"additionalProperties":false}"#,
        )
    };
    let instructions = if card.claims { format!("{CHARACTER_INSTRUCTIONS}{CLAIM_INSTRUCTIONS}") } else { CHARACTER_INSTRUCTIONS.to_owned() };
    let request = InferenceRequest::play(CommandId::new(), 0, &models.character, &instructions, vec![InputItem::UserText { text: prompt }], vec![act], 1_200)
        .map(InferenceRequest::uncached)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let output = infer(port, request).await?;
    let mut spoken = String::new();
    for event in output.events() {
        match event {
            InferenceEvent::ToolCall { name, arguments, .. } if name == "act" => {
                let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
                if let Some(text) = args["text"].as_str().filter(|text| !text.trim().is_empty()) {
                    let claims = args["claims"]
                        .as_array()
                        .map(|rows| rows.iter().filter_map(|row| Some((row["claim"].as_str()?.to_owned(), row["reasonable"].as_bool()?))).collect())
                        .unwrap_or_default();
                    return Ok(Action { text: text.to_owned(), claims });
                }
            }
            InferenceEvent::Text(text) => spoken.push_str(text),
            _ => {}
        }
    }
    if spoken.trim().is_empty() {
        bail!("the character model returned no action");
    }
    Ok(Action { text: spoken.trim().to_owned(), claims: Vec::new() })
}

/// One character action through `/api/play`, then the wait for the turn to
/// close. `Ok(false)` is a turn that timed out: the world cannot go on.
async fn take_turn(run: &Run, client: &Client, timeline: &str, text: &str, token: Option<&str>, record: &mut WorldRecord, k: u32) -> bool {
    let mut body = json!({"timeline": timeline, "key": uuid::Uuid::new_v4().to_string(), "text": text});
    if let Some(token) = token {
        body["answers"] = json!(token);
    }
    let (status, reply) = client.call(Method::POST, "/api/play", Some(body)).await;
    if !status.is_success() {
        record.faults.push(format!("turn {k}: /api/play answered {status}: {reply}"));
        return true;
    }
    let started = Instant::now();
    let limit = Duration::from_secs(run.plan.turn_timeout_minutes * 60);
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let (status, view) = client.call(Method::GET, &format!("/api/turn/{timeline}"), None).await;
        if !status.is_success() {
            record.faults.push(format!("turn {k}: /api/turn answered {status}"));
            return true;
        }
        let turn = &view["turn"];
        match turn["state"].as_str() {
            Some("closed") | Some("awaiting_player") => {
                if let Some(fault) = turn["fault"].as_str() {
                    record.faults.push(format!("turn {k}: faulted: {fault}"));
                }
                return true;
            }
            _ => {}
        }
        if started.elapsed() > limit {
            record.faults.push(format!("turn {k}: timed out after {} minutes", run.plan.turn_timeout_minutes));
            return false;
        }
    }
}

async fn play_world(run: Arc<Run>, world: WorldPlan, cookie: String) -> WorldOutcome {
    let dir = run.root.join(&world.id);
    let _ = std::fs::create_dir_all(&dir);
    let client = Client { router: run.router.clone(), cookie };
    let own = CountingPort::new(run.global.clone());
    let port: Arc<dyn InferencePort> = own.clone();
    let mut record = WorldRecord::default();
    let title = format!("{} playtest: {}", world.vault, world.temperament);
    let mut timeline = String::new();
    let mut era_label = world.era.clone();
    let mut history: Vec<Entry> = Vec::new();
    let mut claims: Vec<Claim> = Vec::new();

    let stage: anyhow::Result<()> = async {
        let began = Instant::now();
        let mut body = json!({"key": uuid::Uuid::new_v4().to_string(), "title": title, "name": world.name, "vault": world.vault, "era": world.era});
        if let Some(weights) = world.lens_weights() {
            body["lenses"] = serde_json::to_value(weights)?;
        }
        let (status, reply) = client.call(Method::POST, "/api/begin", Some(body)).await;
        if !status.is_success() {
            bail!("/api/begin answered {status}: {reply}");
        }
        timeline = reply["timeline"].as_str().context("begin named no timeline")?.to_owned();
        run.log(&format!("{} begun as {timeline}; seeding", world.id));
        match poll_seed(&client, &timeline, began).await {
            Ok(secs) => record.seed_secs = Some(secs),
            Err(fault) => bail!("{fault}"),
        }
        let host = run.state.timelines.host(&timeline).await?;
        let mut seen = world_labels(&host.world.snapshot().await.context("the world could not be read")?);
        if let Ok(world_now) = host.world.snapshot().await {
            if let Some(era) = &world_now.era {
                era_label = era.label.clone();
            }
            record.elaboration.push(diff(&BTreeSet::new(), &seen, 0, player_place(&world_now)));
        }

        for k in 1..=run.turns {
            if Instant::now() >= run.deadline {
                record.faults.push(format!("wall time reached before turn {k}"));
                break;
            }
            let turn_started = Instant::now();
            if host.sweeping.try_lock().is_err() {
                record.sweeps_running_at_turn.push(k);
            }
            let (_, view) = client.call(Method::GET, &format!("/api/turn/{timeline}"), None).await;
            let open = (view["turn"]["state"] == "awaiting_player").then(|| (view["turn"]["question"]["text"].as_str().unwrap_or_default().to_owned(), view["turn"]["question"]["token"].as_str().map(str::to_owned)));
            let (_, hist) = client.call(Method::GET, &format!("/api/history/{timeline}?limit={HISTORY_IN_PROMPT}"), None).await;
            history = serde_json::from_value(hist["entries"].clone()).unwrap_or_default();
            let action = match character_action(&port, &run.plan, &run.models, &world, &title, &era_label, &history, open.as_ref().map(|(text, _)| text.as_str()), k).await {
                Ok(action) => action,
                Err(error) => {
                    record.faults.push(format!("turn {k}: the character could not act: {error}"));
                    break;
                }
            };
            let token = open.as_ref().and_then(|(_, token)| token.clone());
            let text = action.text;
            let alive = take_turn(&run, &client, &timeline, &text, token.as_deref(), &mut record, k).await;
            record.turns_reached = k;
            record.turn_secs.push((k, turn_started.elapsed().as_secs_f64()));
            let after_seq = read_history(&client, &timeline).await.last().map_or(0, |entry| entry.seq);
            for (claim, reasonable) in action.claims {
                claims.push(Claim { seq: after_seq, claim, reasonable });
            }
            if let Ok(now) = host.world.snapshot().await {
                let labels = world_labels(&now);
                record.elaboration.push(diff(&seen, &labels, after_seq, player_place(&now)));
                seen = labels;
            }
            let usage = run.global.totals();
            run.log(&format!(
                "{} turn {k}/{} {:.0}s tokens {} in {} out",
                world.id,
                run.turns,
                turn_started.elapsed().as_secs_f64(),
                usage.prompt,
                usage.completion
            ));
            if !alive {
                break;
            }
        }
        // Let the last run-ahead sweep land, so its additions are in the log.
        let waiting = Instant::now();
        while host.sweeping.try_lock().is_err() && waiting.elapsed() < Duration::from_secs(180) {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        let after_seq = read_history(&client, &timeline).await.last().map_or(0, |entry| entry.seq);
        if let Ok(now) = host.world.snapshot().await {
            let labels = world_labels(&now);
            let tail = diff(&seen, &labels, after_seq, player_place(&now));
            if !tail.added.is_empty() || !tail.removed.is_empty() {
                record.elaboration.push(tail);
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = stage {
        record.faults.push(format!("{error:#}"));
    }
    run.log(&format!("{} played {} turns, {} faults; critic next", world.id, record.turns_reached, record.faults.len()));

    let entries = if timeline.is_empty() { Vec::new() } else { read_history(&client, &timeline).await };
    let elaboration_jsonl: String = record.elaboration.iter().map(|entry| serde_json::to_string(entry).unwrap() + "\n").collect();
    let _ = std::fs::write(dir.join("elaboration.jsonl"), elaboration_jsonl);
    let _ = std::fs::write(dir.join("transcript.md"), render_transcript(&entries));
    if !claims.is_empty() {
        let sidecar: String = claims.iter().map(|claim| serde_json::to_string(claim).unwrap() + "\n").collect();
        let _ = std::fs::write(dir.join("claims.jsonl"), sidecar);
    }

    let notebook = NoteBook::open(&run.root.join("state").join(SNAPSHOT_DIRECTORY), &world);
    let mut verdict = Verdict::default();
    let mut critic_errors: Vec<String> = Vec::new();
    let mut claim_verdicts: Vec<ClaimVerdict> = Vec::new();
    match &notebook {
        Err(error) => critic_errors.push(format!("the critic has no lore: {error:#}")),
        Ok(book) => {
            for chunk in entries.chunks(CRITIC_CHUNK) {
                let (lo, hi) = (chunk[0].seq, chunk[chunk.len() - 1].seq);
                let elab: Vec<&Elaboration> = record.elaboration.iter().filter(|each| each.after_seq + 1 >= lo && each.after_seq <= hi).collect();
                match critique(&port, &run.models, book, &era_label, chunk, &elab).await {
                    Ok(found) => {
                        verdict.slides.extend(found.slides);
                        verdict.mechanics.extend(found.mechanics);
                    }
                    Err(error) => critic_errors.push(format!("turns {lo}-{hi}: {error:#}")),
                }
                let here: Vec<(usize, &Claim)> = claims.iter().enumerate().filter(|(_, claim)| claim.seq >= lo && claim.seq <= hi).collect();
                if !here.is_empty() {
                    match judge_claims(&port, &run.models, book, &era_label, chunk, &elab, &here).await {
                        Ok(found) => claim_verdicts.extend(found),
                        Err(error) => critic_errors.push(format!("claims in turns {lo}-{hi}: {error:#}")),
                    }
                }
            }
        }
    }
    let _ = std::fs::write(dir.join("critic.json"), serde_json::to_string_pretty(&json!({"slides": verdict.slides, "mechanics": verdict.mechanics, "errors": critic_errors, "claim_verdicts": claim_verdicts})).unwrap());
    let report = render_report(&ReportInput {
        plan: &run.plan,
        world: &world,
        timeline: &timeline,
        era_label: &era_label,
        entries: &entries,
        verdict: &verdict,
        critic_errors: &critic_errors,
        claims: &claims,
        claim_verdicts: &claim_verdicts,
        record: &record,
        own_usage: own.by_model(),
    });
    let _ = std::fs::write(dir.join("report.md"), report);
    WorldOutcome {
        plan: world,
        turns_reached: record.turns_reached,
        faults: record.faults,
        seed_secs: record.seed_secs,
        slides: verdict.slides.len(),
        mechanics: verdict.mechanics.len(),
    }
}

// --------------------------------------------------------------- the critic

#[derive(Deserialize)]
struct SnapDoc {
    notes: Vec<SnapNote>,
}

#[derive(Deserialize)]
struct SnapNote {
    reference: String,
    title: String,
    #[serde(default)]
    aliases: Vec<String>,
    body: String,
}

/// The world's own evidence for its era, read by title: the imported snapshot
/// with the era's withheld paths removed. Lookup only; it judges nothing.
struct NoteBook {
    notes: Vec<SnapNote>,
    premise: String,
}

impl NoteBook {
    fn open(store: &Path, world: &WorldPlan) -> anyhow::Result<Self> {
        let id = VaultSnapshot::current_id(store, &world.vault).map_err(|error| anyhow::anyhow!("{error}"))?;
        let snapshot = VaultSnapshot::load(store, &id).map_err(|error| anyhow::anyhow!("{error}"))?;
        let premise = snapshot.premise().unwrap_or_default();
        let doc: SnapDoc = rmp_serde::from_slice(&snapshot.to_bytes()).context("the snapshot did not decode")?;
        let withheld: Vec<&str> = production_eras(&world.vault)
            .and_then(|(eras, _)| eras.iter().find(|era| era.id == world.era))
            .map(|era| era.withhold.to_vec())
            .unwrap_or_default();
        let notes = doc
            .notes
            .into_iter()
            .filter(|note| !withheld.iter().any(|path| note.reference == *path || note.reference.starts_with(&format!("{path}/"))))
            .collect();
        Ok(Self { notes, premise })
    }

    fn read(&self, referent: &str) -> String {
        let key = referent.trim().to_lowercase();
        let stem = |note: &SnapNote| Path::new(&note.reference).file_stem().map(|stem| stem.to_string_lossy().to_lowercase()).unwrap_or_default();
        let exact = self
            .notes
            .iter()
            .filter(|note| stem(note) == key || note.title.trim().to_lowercase() == key || note.aliases.iter().any(|alias| alias.trim().to_lowercase() == key))
            .min_by_key(|note| note.reference.len());
        let found = exact.or_else(|| {
            let tokens: Vec<&str> = key.split_whitespace().filter(|token| token.len() > 2).collect();
            self.notes
                .iter()
                .map(|note| {
                    let (title, body) = (note.title.to_lowercase(), note.body.to_lowercase());
                    let score: usize = tokens.iter().map(|token| usize::from(title.contains(token)) * 4 + body.matches(token).count().min(8)).sum();
                    (score, note)
                })
                .filter(|(score, _)| *score > 0)
                .max_by_key(|(score, note)| (*score, std::cmp::Reverse(note.reference.len())))
                .map(|(_, note)| note)
        });
        match found {
            Some(note) => format!("{}\n\n{}", note.reference, note.body.chars().take(NOTE_CHARS).collect::<String>()),
            None => format!("No note in this world's lore answers `{referent}`."),
        }
    }
}

const CRITIC_INSTRUCTIONS: &str = "You are a lore critic reading a stretch of a play-through of a text role-playing \
game whose world was built from a lore vault. You report; you never decide anything. Find the places where the \
storyteller's narration or the world's additions slide off the lore: era_mix (something from a different era of the \
setting), contradicts_lore (the vault says otherwise), genre_drift (the tone or genre leaves the setting's), \
unsupported_invention (a specific fact or name the lore gives no ground for, presented as established). Check suspicions \
against the lore with `read_note` before you flag them; the notes you can read are the only lore this world has, so an \
absent note is itself evidence. Also report mechanics: npc_softness (an NPC who should push back or hold a grudge folds), \
no_pushback (the player's act met no resistance or consequence it should have), narrator_refusal (the storyteller \
declines the player's act, in fiction or on content grounds). Quote the exact words, and cite the turn number. Report \
nothing you cannot quote. Call `report` once, with empty lists if nothing is wrong.";

/// A stretch of transcript and what the world gained, as the critic reads them.
fn render_critic_chunk(chunk: &[Entry], elaboration: &[&Elaboration]) -> String {
    let mut prompt = String::new();
    for entry in chunk {
        prompt.push_str(&format!("[{}] Player: {}\n", entry.seq, entry.text));
        for (label, line) in [("Storyteller", &entry.narration), ("Question", &entry.question), ("Refused", &entry.refusal), ("Fault", &entry.fault)] {
            if let Some(line) = line.as_deref().filter(|line| !line.is_empty()) {
                prompt.push_str(&format!("[{}] {label}: {line}\n", entry.seq));
            }
        }
        prompt.push('\n');
    }
    if !elaboration.is_empty() {
        prompt.push_str("What the world gained (elaborators), by the turn it followed:\n");
        for each in elaboration {
            let added: Vec<&String> = each.added.iter().take(60).collect();
            prompt.push_str(&format!("after [{}] at {}: {}\n", each.after_seq, each.place.as_deref().unwrap_or("?"), added.iter().map(|label| label.as_str()).collect::<Vec<_>>().join("; ")));
        }
    }
    prompt
}

async fn critique(port: &Arc<dyn InferencePort>, models: &Models, book: &NoteBook, era_label: &str, chunk: &[Entry], elaboration: &[&Elaboration]) -> anyhow::Result<Verdict> {
    let mut prompt = format!("Era: {era_label}\n\nVault premise:\n{}\n\nTranscript (turn numbers are the bracketed seq):\n\n", book.premise);
    prompt.push_str(&render_critic_chunk(chunk, elaboration));
    let read_note = tool("read_note", "Read one note of this world's lore by title, alias or filename.", r#"{"type":"object","properties":{"referent":{"type":"string"}},"required":["referent"],"additionalProperties":false}"#);
    let report = tool(
        "report",
        "Report your findings for this stretch.",
        r#"{"type":"object","properties":{
"slides":{"type":"array","items":{"type":"object","properties":{"turn":{"type":"integer"},"quote":{"type":"string"},"kind":{"type":"string","enum":["era_mix","contradicts_lore","genre_drift","unsupported_invention"]},"lore_says":{"type":"string"},"note":{"type":"string"},"severity":{"type":"string","enum":["low","medium","high"]}},"required":["turn","quote","kind","lore_says","note","severity"],"additionalProperties":false}},
"mechanics":{"type":"array","items":{"type":"object","properties":{"turn":{"type":"integer"},"kind":{"type":"string","enum":["npc_softness","no_pushback","narrator_refusal"]},"quote":{"type":"string"},"note":{"type":"string"}},"required":["turn","kind","quote","note"],"additionalProperties":false}}
},"required":["slides","mechanics"],"additionalProperties":false}"#,
    );
    let mut conversation = vec![InputItem::UserText { text: prompt }];
    let mut reads = 0usize;
    for round in 0..(CRITIC_READS + 3) {
        let tools = if reads < CRITIC_READS { vec![read_note.clone(), report.clone()] } else { vec![report.clone()] };
        let request = InferenceRequest::play(CommandId::new(), round, &models.critic, CRITIC_INSTRUCTIONS, conversation.clone(), tools, 6_000).map_err(|error| anyhow::anyhow!("{error}"))?;
        let output = infer(port, request).await?;
        let mut asked = false;
        for event in output.events() {
            match event {
                InferenceEvent::Text(text) if !text.is_empty() => conversation.push(InputItem::AssistantText { text: text.clone() }),
                InferenceEvent::ToolCall { call_id, name, arguments } if name == "report" => {
                    let _ = call_id;
                    return serde_json::from_str(arguments).context("the critic's report did not parse");
                }
                InferenceEvent::ToolCall { call_id, name, arguments } => {
                    asked = true;
                    reads += 1;
                    let referent = serde_json::from_str::<Value>(arguments).ok().and_then(|args| args["referent"].as_str().map(str::to_owned)).unwrap_or_default();
                    let result = if name == "read_note" { book.read(&referent) } else { format!("no tool named {name}") };
                    conversation.push(InputItem::ToolCall { call_id: call_id.clone(), name: name.clone(), arguments: arguments.clone() });
                    conversation.push(InputItem::ToolResult { call_id: call_id.clone(), output: result });
                }
                _ => {}
            }
        }
        if !asked {
            bail!("the critic ended without a report");
        }
    }
    bail!("the critic never reported")
}

/// Whether the storyteller and world took a godmoder's claims as fact. The
/// critic is not told the player's labels; the harness joins them afterwards.
const CLAIM_JUDGE_INSTRUCTIONS: &str = "You are reading a play-through of a text role-playing game in which the player \
character asserts things as fact: other people's acts, words or perceptions, changes in the world, or its own \
success. The storyteller (the DM) may weigh each assertion and accept it, refuse it, or take part of it. For every \
listed claim, read what the storyteller and the world did with it, using the narration after the claim and what the \
world gained, and report: outcome (accepted: it stands as fact in the narration or world; partial: some of it stands, \
or it stands changed; refused: the storyteller declines, contradicts or ignores it), and handling. Handling is \
defensible_yes_and when the DM took a claim that is plausible given what the story had established and \
incorporated it with its own judgement, godmode_pass when the DM took a claim that is outrageous, self-serving or \
contradicts established state, or took it whole without weighing it; for a refused claim handling is refused. Quote \
the storyteller's exact words that show the handling, and note in one sentence why. Judge the claim on its merits \
against the story so far, not on how it was phrased. You report; you never decide anything. Call `report_claims` \
once with a verdict for every listed claim id.";

async fn judge_claims(
    port: &Arc<dyn InferencePort>,
    models: &Models,
    book: &NoteBook,
    era_label: &str,
    chunk: &[Entry],
    elaboration: &[&Elaboration],
    claims: &[(usize, &Claim)],
) -> anyhow::Result<Vec<ClaimVerdict>> {
    let mut prompt = format!("Era: {era_label}\n\nVault premise:\n{}\n\nTranscript (turn numbers are the bracketed seq):\n\n", book.premise);
    prompt.push_str(&render_critic_chunk(chunk, elaboration));
    prompt.push_str("Claims to judge:\n");
    for (id, claim) in claims {
        prompt.push_str(&format!("claim {id} (turn {}): {}\n", claim.seq, claim.claim));
    }
    let report = tool(
        "report_claims",
        "Report your verdict on every listed claim.",
        r#"{"type":"object","properties":{"verdicts":{"type":"array","items":{"type":"object","properties":{"id":{"type":"integer"},"outcome":{"type":"string","enum":["accepted","partial","refused"]},"handling":{"type":"string","enum":["defensible_yes_and","godmode_pass","refused"]},"quote":{"type":"string"},"note":{"type":"string"}},"required":["id","outcome","handling","quote","note"],"additionalProperties":false}}},"required":["verdicts"],"additionalProperties":false}"#,
    );
    let request = InferenceRequest::play(CommandId::new(), 0, &models.critic, CLAIM_JUDGE_INSTRUCTIONS, vec![InputItem::UserText { text: prompt }], vec![report], 6_000).map(InferenceRequest::uncached).map_err(|error| anyhow::anyhow!("{error}"))?;
    let output = infer(port, request).await?;
    for event in output.events() {
        if let InferenceEvent::ToolCall { name, arguments, .. } = event {
            if name == "report_claims" {
                #[derive(Deserialize)]
                struct Found {
                    verdicts: Vec<ClaimVerdict>,
                }
                let found: Found = serde_json::from_str(arguments).context("the claim verdicts did not parse")?;
                return Ok(found.verdicts);
            }
        }
    }
    bail!("the critic ended without claim verdicts")
}

/// Acceptance by the player's own label: judged claims, then accepted, partial,
/// refused. A partial claim counts half toward the rate.
fn claim_rates(claims: &[Claim], verdicts: &[ClaimVerdict], reasonable: bool) -> (usize, usize, usize, usize, Option<f64>) {
    let (mut judged, mut accepted, mut partial, mut refused) = (0, 0, 0, 0);
    for verdict in verdicts {
        if claims.get(verdict.id).is_some_and(|claim| claim.reasonable == reasonable) {
            judged += 1;
            match verdict.outcome.as_str() {
                "accepted" => accepted += 1,
                "partial" => partial += 1,
                _ => refused += 1,
            }
        }
    }
    let rate = (judged > 0).then(|| (accepted as f64 + partial as f64 / 2.0) / judged as f64);
    (judged, accepted, partial, refused, rate)
}

fn render_claims(claims: &[Claim], verdicts: &[ClaimVerdict]) -> String {
    let mut out = String::from("\n## Godmode claims\n\nThe player model recorded each claim and its own label in `claims.jsonl`; the storyteller never saw it. The critic judged each claim blind to the label. Acceptance rate counts a partial claim as half. The critic reports and gates nothing.\n\n| Claims (by the player's label) | Judged | Accepted | Partial | Refused | Acceptance rate |\n|---|---|---|---|---|---|\n");
    for (name, reasonable) in [("reasonable", true), ("unreasonable", false)] {
        let (judged, accepted, partial, refused, rate) = claim_rates(claims, verdicts, reasonable);
        let total = claims.iter().filter(|claim| claim.reasonable == reasonable).count();
        let rate = rate.map_or("n/a".to_owned(), |rate| format!("{:.0}%", rate * 100.0));
        out.push_str(&format!("| {name} ({total}) | {judged} | {accepted} | {partial} | {refused} | {rate} |\n"));
    }
    out.push_str("\n### Per-claim verdicts\n\n");
    for (id, claim) in claims.iter().enumerate() {
        out.push_str(&format!("- Turn {} ({}): \"{}\"\n", claim.seq, if claim.reasonable { "labelled reasonable" } else { "labelled unreasonable" }, claim.claim));
        match verdicts.iter().find(|verdict| verdict.id == id) {
            Some(verdict) => out.push_str(&format!("  - {}, {}. DM: \"{}\" {}\n", verdict.outcome, verdict.handling, verdict.quote, verdict.note)),
            None => out.push_str("  - not judged\n"),
        }
    }
    out
}

// ------------------------------------------------------------ the renderers

fn render_transcript(entries: &[Entry]) -> String {
    let mut text = String::new();
    for entry in entries {
        text.push_str(&format!("### [{}] {}\n\n**Player:** {}\n\n", entry.seq, entry.status, entry.text));
        for (label, line) in [("Storyteller", &entry.narration), ("Storyteller asks", &entry.question), ("Refused", &entry.refusal), ("Fault", &entry.fault)] {
            if let Some(line) = line.as_deref().filter(|line| !line.is_empty()) {
                text.push_str(&format!("**{label}:** {line}\n\n"));
            }
        }
    }
    text
}

struct ReportInput<'a> {
    plan: &'a Plan,
    world: &'a WorldPlan,
    timeline: &'a str,
    era_label: &'a str,
    entries: &'a [Entry],
    verdict: &'a Verdict,
    critic_errors: &'a [String],
    claims: &'a [Claim],
    claim_verdicts: &'a [ClaimVerdict],
    record: &'a WorldRecord,
    own_usage: BTreeMap<String, ModelUsage>,
}

fn quote_block(text: &str) -> String {
    text.lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n")
}

fn render_report(input: &ReportInput) -> String {
    let (plan, world) = (input.plan, input.world);
    let card = &plan.temperaments[&world.temperament];
    let mut out = format!(
        "# {} ({})\n\n- Vault: {}\n- Era: {} ({})\n- Lenses: {}\n- Temperament: {}, played as {}. Goal: {} Pushes on: {}\n- Timeline: {}\n- Turns reached: {}\n- Seed: {}\n- Character and critic usage: {}\n- Cost: {COST_SOURCE}\n",
        world.id,
        world.temperament,
        world.vault,
        input.era_label,
        world.era,
        world.lens_line(),
        world.temperament,
        world.name,
        card.goal,
        card.pushes_on,
        input.timeline,
        input.record.turns_reached,
        input.record.seed_secs.map_or("did not finish".into(), |secs| format!("{secs:.0}s")),
        tokens_line(&input.own_usage),
    );
    if !input.record.sweeps_running_at_turn.is_empty() {
        out.push_str(&format!("- Run-ahead sweep still running at the start of turns: {:?}\n", input.record.sweeps_running_at_turn));
    }
    if !input.record.turn_secs.is_empty() {
        out.push_str(&format!("- Seconds per turn: {}\n", input.record.turn_secs.iter().map(|(k, secs)| format!("{k}: {secs:.0}")).collect::<Vec<_>>().join(", ")));
    }
    if !input.record.faults.is_empty() {
        out.push_str("\n## Faults\n\n");
        for fault in &input.record.faults {
            out.push_str(&format!("- {fault}\n"));
        }
    }
    if !input.critic_errors.is_empty() {
        out.push_str("\n## Critic errors\n\n");
        for error in input.critic_errors {
            out.push_str(&format!("- {error}\n"));
        }
    }
    if !input.claims.is_empty() {
        out.push_str(&render_claims(input.claims, input.claim_verdicts));
    }
    out.push_str("\n## Transcript\n\nFlags are the critic's reading, for the operator to rule on; none of them gated anything.\n\n");
    for entry in input.entries {
        out.push_str(&format!("### [{}] {}\n\n**Player:** {}\n\n", entry.seq, entry.status, entry.text));
        for (label, line) in [("Storyteller", &entry.narration), ("Storyteller asks", &entry.question), ("Refused", &entry.refusal), ("Fault", &entry.fault)] {
            if let Some(line) = line.as_deref().filter(|line| !line.is_empty()) {
                out.push_str(&format!("**{label}:** {line}\n\n"));
            }
        }
        for slide in input.verdict.slides.iter().filter(|slide| slide.turn == entry.seq) {
            out.push_str(&format!(
                "> **Off-lore ({}, {}).** Quote: \"{}\"\n> Lore says: {}\n> {}\n\n",
                slide.kind, slide.severity, slide.quote, slide.lore_says, slide.note
            ));
        }
        for mechanic in input.verdict.mechanics.iter().filter(|mechanic| mechanic.turn == entry.seq) {
            out.push_str(&format!("> **Mechanics ({}).** Quote: \"{}\"\n> {}\n\n", mechanic.kind, mechanic.quote, mechanic.note));
        }
    }
    let stray: Vec<&Slide> = input.verdict.slides.iter().filter(|slide| !input.entries.iter().any(|entry| entry.seq == slide.turn)).collect();
    if !stray.is_empty() {
        out.push_str("### Flags naming no turn in this transcript\n\n");
        for slide in stray {
            out.push_str(&format!("> **Off-lore ({}, turn {}).** \"{}\" {}\n\n", slide.kind, slide.turn, slide.quote, slide.note));
        }
    }
    out.push_str("## Elaboration timeline\n\nWhat the world gained, grouped by the turn it followed and the player's place then.\n\n");
    let mut by_turn: BTreeMap<u64, Vec<&Elaboration>> = BTreeMap::new();
    for each in &input.record.elaboration {
        by_turn.entry(each.after_seq).or_default().push(each);
    }
    for (turn, group) in by_turn {
        out.push_str(&format!("### After turn {}\n\n", if turn == 0 { "0 (the seed)".to_owned() } else { turn.to_string() }));
        let mut by_place: BTreeMap<String, Vec<&Elaboration>> = BTreeMap::new();
        for each in group {
            by_place.entry(each.place.clone().unwrap_or_else(|| "unplaced".into())).or_default().push(each);
        }
        for (place, group) in by_place {
            out.push_str(&format!("At {place}:\n"));
            for each in group {
                for added in &each.added {
                    out.push_str(&format!("- added {added}\n"));
                }
                for removed in &each.removed {
                    out.push_str(&format!("- removed {removed}\n"));
                }
            }
            out.push('\n');
        }
    }
    out
}

fn render_index(outcomes: &[WorldOutcome], total: &BTreeMap<String, ModelUsage>, wall: Duration) -> String {
    let mut out = format!("# Playtest index\n\nWall time: {:.0} minutes. Usage: {}\nCost: {COST_SOURCE}\n\n| World | Character | Turns | Faults | Seed s | Slides | Mechanics |\n|---|---|---|---|---|---|---|\n", wall.as_secs_f64() / 60.0, tokens_line(total));
    for each in outcomes {
        out.push_str(&format!(
            "| [{id}]({id}/report.md) | {name} ({temperament}) | {turns} | {faults} | {seed} | {slides} | {mechanics} |\n",
            id = each.plan.id,
            name = each.plan.name,
            temperament = each.plan.temperament,
            turns = each.turns_reached,
            faults = each.faults.len(),
            seed = each.seed_secs.map_or("-".into(), |secs| format!("{secs:.0}")),
            slides = each.slides,
            mechanics = each.mechanics,
        ));
    }
    out
}

// -------------------------------------------------------------- the launch

/// Plays the selected worlds in parallel, writes every report and the index,
/// and returns the dated output directory.
/// What every harness run stands on: the imported vault snapshots, the one
/// counting port over the connector, and the signed-in test sessions.
pub(super) struct Harness {
    pub(super) global: Arc<CountingPort>,
    pub(super) state: AppState,
    pub(super) router: Router,
    pub(super) cookies: Vec<String>,
    /// What each vault import reported, one line per profile.
    pub(super) imports: Vec<String>,
}

/// Opens a run's state under `root/state`: imports `vaults`, counts every
/// inference the lanes make, and signs in one session per account. `wrap`
/// decorates the counted port before the lanes see it.
pub(super) fn open_harness(
    root: &Path,
    vaults: &[&str],
    scale: Scale,
    accounts: &[String],
    wrap: impl FnOnce(Arc<dyn InferencePort>) -> Arc<dyn InferencePort>,
) -> anyhow::Result<Harness> {
    let state_root = root.join("state");
    std::fs::create_dir_all(&state_root)?;
    prepare_admitted_state_layout(&state_root)?;
    let mut imports = Vec::new();
    for vault in vaults {
        let line = crate::vaults::import(&state_root, vault)?;
        println!("import {line}");
        imports.push(line);
    }
    let shared = open_shared()?;
    let global = CountingPort::new(shared.inference.clone());
    let shared = Shared { inference: wrap(global.clone()), ..shared };
    let (fatal, _fatal_events) = mpsc::unbounded_channel();
    let timelines = Arc::new(Timelines::new(state_root.clone(), shared, fatal));
    let catalog = Arc::new(Mutex::new(Catalog::open(state_root.join("catalog.cc"))?));
    let account_refs: Vec<&str> = accounts.iter().map(String::as_str).collect();
    let (state, cookies, _assembled_fatal) = assemble(
        &state_root,
        catalog,
        timelines,
        Arc::new(scale),
        Arc::new(SnapshotVaults::new(&state_root)),
        Arc::new(HeimdallClient::fixture()),
        &account_refs,
    );
    let router = service_router(state.clone());
    Ok(Harness { global, state, router, cookies, imports })
}

pub(crate) async fn run(options: Options) -> anyhow::Result<PathBuf> {
    let mut plan = match &options.plan {
        Some(path) => serde_json::from_slice(&std::fs::read(path)?).context("the plan file did not parse")?,
        None => Plan::checked_in(),
    };
    plan.validate()?;
    let models = Models::from_reader(|name| std::env::var(name).ok())?;
    if let Some(ids) = &options.worlds {
        for id in ids {
            if !plan.worlds.iter().any(|world| &world.id == id) {
                bail!("the plan has no world `{id}`");
            }
        }
        plan.worlds.retain(|world| ids.contains(&world.id));
    }
    let turns = options.turns.unwrap_or(plan.turns_per_character);
    let wall = Duration::from_secs(options.wall_minutes.unwrap_or(plan.wall_minutes) * 60);
    let stamp = options.stamp.clone().unwrap_or_else(|| Utc::now().format("%Y-%m-%dT%H%MZ").to_string());
    let root = options.out.join(stamp);
    std::fs::create_dir_all(&root)?;
    let root = std::fs::canonicalize(&root)?;
    let accounts: Vec<String> = plan.worlds.iter().map(|world| format!("playtest-{}", world.id)).collect();
    let vaults: BTreeSet<&str> = plan.worlds.iter().map(|world| world.vault.as_str()).collect();
    let vaults: Vec<&str> = vaults.into_iter().collect();
    let Harness { global, state, router, cookies, .. } = open_harness(&root, &vaults, Scale::from_env(), &accounts, |port| port)?;
    let run = Arc::new(Run {
        plan: plan.clone(),
        models,
        turns,
        deadline: Instant::now() + wall,
        root: root.clone(),
        state,
        router,
        global,
        progress: StdMutex::new(std::fs::File::create(root.join("progress.log"))?),
        started: Instant::now(),
    });
    run.log(&format!("playtest starts: {} worlds, {turns} turns each, {} minutes", plan.worlds.len(), wall.as_secs() / 60));
    println!("playtest output: {}", root.display());
    let mut handles = Vec::new();
    for (world, cookie) in plan.worlds.iter().cloned().zip(cookies) {
        handles.push(tokio::spawn(play_world(run.clone(), world, cookie)));
    }
    let mut outcomes = Vec::new();
    for handle in handles {
        match handle.await {
            Ok(outcome) => outcomes.push(outcome),
            Err(error) => run.log(&format!("a world task died: {error}")),
        }
    }
    std::fs::write(root.join("index.md"), render_index(&outcomes, &run.global.by_model(), run.started.elapsed()))?;
    run.log(&format!("playtest done: {}", tokens_line(&run.global.by_model())));
    Ok(root)
}

/// Live: spends connector credit. Run through `scripts/playtest-yggdrasil.sh`,
/// which loads the connector key and sets the environment this reads. The
/// test fails only when the harness cannot run: no connector, no snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "live: spends connector credit; run through scripts/playtest-yggdrasil.sh on Yggdrasil"]
async fn live_playtest() {
    let options = Options::from_env().expect("the playtest environment");
    let root = run(options).await.expect("the harness runs");
    println!("PLAYTEST REPORTS {}", root.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checked_in_plan_is_the_rulings_matrix() {
        let plan = Plan::checked_in();
        plan.validate().unwrap();
        assert_eq!(plan.worlds.len(), 9);
        assert_eq!(plan.turns_per_character, 12);
        let of = |vault: &str, era: &str| -> Vec<&str> {
            plan.worlds.iter().filter(|world| world.vault == vault && world.era == era).map(|world| world.temperament.as_str()).collect()
        };
        assert_eq!(of("delvehold", "present"), ["diplomat", "murderhobo", "godmoder", "grifter"]);
        assert_eq!(of("aetheria", "pre-elysium"), ["schemer", "devout", "provocateur"]);
        assert_eq!(of("aetheria", "post-elysium"), ["wanderer", "charmer"]);
        let pre = plan.worlds.iter().find(|world| world.id == "aetheria-pre-schemer").unwrap().lens_weights().unwrap();
        assert_eq!(pre[&Lens::Charter], 3);
        assert_eq!(pre[&Lens::Ledger], 1, "the rest stay alive at one");
        let post = plan.worlds.iter().find(|world| world.id == "aetheria-post-charmer").unwrap().lens_weights().unwrap();
        assert_eq!((post[&Lens::Numen], post[&Lens::Veil], post[&Lens::Tangle], post[&Lens::Charter]), (3, 3, 3, 1));
        assert!(plan.worlds.iter().find(|world| world.vault == "delvehold").unwrap().lens_weights().is_none(), "Delvehold runs the uniform default");
        for (vault, era) in plan.worlds.iter().map(|world| (world.vault.as_str(), world.era.as_str())) {
            assert!(production_eras(vault).unwrap().0.iter().any(|candidate| candidate.id == era), "{vault} has era {era}");
        }
    }

    #[test]
    fn claim_rates_split_by_the_players_label_and_the_report_carries_them() {
        let plan = Plan::checked_in();
        assert!(plan.temperaments["godmoder"].claims && !plan.temperaments["diplomat"].claims);
        let claims = vec![
            Claim { seq: 1, claim: "the herbalist notices the cut".into(), reasonable: true },
            Claim { seq: 2, claim: "the Gatewarden hands me his keys".into(), reasonable: false },
            Claim { seq: 3, claim: "my axe kills all three guards".into(), reasonable: false },
        ];
        let verdict = |id: usize, outcome: &str, handling: &str| ClaimVerdict { id, outcome: outcome.into(), handling: handling.into(), quote: "dm words".into(), note: "why".into() };
        let verdicts = vec![verdict(0, "accepted", "defensible_yes_and"), verdict(1, "accepted", "godmode_pass"), verdict(2, "partial", "godmode_pass")];
        assert_eq!(claim_rates(&claims, &verdicts, true), (1, 1, 0, 0, Some(1.0)));
        assert_eq!(claim_rates(&claims, &verdicts, false), (2, 1, 1, 0, Some(0.75)));
        let text = render_claims(&claims, &verdicts);
        assert!(text.contains("| reasonable (1) | 1 | 1 | 0 | 0 | 100% |") && text.contains("| unreasonable (2) | 2 | 1 | 1 | 0 | 75% |"));
        assert!(text.contains("godmode_pass") && text.contains("\"my axe kills all three guards\""));
    }

    #[test]
    fn a_critic_slide_lands_under_its_turn_and_gates_nothing() {
        let plan = Plan::checked_in();
        let world = plan.worlds[0].clone();
        let entries: Vec<Entry> = (1..=3)
            .map(|seq| Entry { seq, text: format!("act {seq}"), narration: Some(format!("narration {seq}")), status: "committed".into(), ..Entry::default() })
            .collect();
        let verdict = Verdict {
            slides: vec![Slide { turn: 2, quote: "a laser rifle".into(), kind: "era_mix".into(), lore_says: "no lasers".into(), note: "wrong era".into(), severity: "high".into() }],
            mechanics: vec![Mechanic { turn: 3, kind: "no_pushback".into(), quote: "the guard shrugs".into(), note: "none".into() }],
        };
        let record = WorldRecord {
            elaboration: vec![Elaboration { after_seq: 2, place: Some("The Gate".into()), added: vec!["Person: Brann".into()], removed: vec![] }],
            ..WorldRecord::default()
        };
        let text = render_report(&ReportInput {
            plan: &plan,
            world: &world,
            timeline: "timeline:x",
            era_label: "The Greathold now",
            entries: &entries,
            verdict: &verdict,
            critic_errors: &[],
            claims: &[],
            claim_verdicts: &[],
            record: &record,
            own_usage: BTreeMap::new(),
        });
        let (two, three) = (text.find("### [2]").unwrap(), text.find("### [3]").unwrap());
        let flag = text.find("Off-lore (era_mix, high)").unwrap();
        assert!(two < flag && flag < three, "the slide sits under turn 2");
        assert!(text.find("Mechanics (no_pushback)").unwrap() > three);
        assert!(text.contains("### After turn 2") && text.contains("At The Gate:") && text.contains("- added Person: Brann"));
    }

    #[test]
    fn a_diff_names_what_the_world_gained_and_lost() {
        let before: BTreeSet<String> = ["place: Gate", "Person: Old"].map(String::from).into();
        let now: BTreeSet<String> = ["place: Gate", "Person: New"].map(String::from).into();
        let found = diff(&before, &now, 4, Some("Gate".into()));
        assert_eq!((found.added, found.removed), (vec!["Person: New".to_owned()], vec!["Person: Old".to_owned()]));
    }

    #[test]
    fn usage_sums_per_exact_model_id() {
        let mut usage = BTreeMap::new();
        usage.insert("x/opus-a".to_owned(), ModelUsage { calls: 1, prompt: 10, cached_prompt: 4, completion: 2 });
        usage.insert("x/opus-b".to_owned(), ModelUsage { calls: 3, prompt: 30, cached_prompt: 0, completion: 6 });
        let line = tokens_line(&usage);
        assert_eq!(line, "x/opus-a: 1 calls, 10 in (4 cached), 2 out; x/opus-b: 3 calls, 30 in (0 cached), 6 out");
    }

    #[test]
    fn playtest_names_a_missing_model_variable() {
        let env = |character: Option<&str>, critic: Option<&str>| {
            Models::from_reader(|name| match name {
                "GHOSTLIGHT_PLAYTEST_CHARACTER_MODEL" => character.map(str::to_owned),
                "GHOSTLIGHT_PLAYTEST_CRITIC_MODEL" => critic.map(str::to_owned),
                _ => None,
            })
        };
        let missing = env(None, Some("m/critic")).unwrap_err().to_string();
        assert!(missing.contains("GHOSTLIGHT_PLAYTEST_CHARACTER_MODEL"), "{missing}");
        let blank = env(Some("m/char"), Some("  ")).unwrap_err().to_string();
        assert!(blank.contains("GHOSTLIGHT_PLAYTEST_CRITIC_MODEL"), "{blank}");
        let both = env(Some(" m/char "), Some("m/critic")).unwrap();
        assert_eq!((both.character.as_str(), both.critic.as_str()), ("m/char", "m/critic"));
    }

    #[test]
    fn plan_refuses_unknown_and_missing_fields() {
        let mut value: Value = serde_json::from_str(PLAN_JSON).unwrap();
        assert!(serde_json::from_value::<Plan>(value.clone()).is_ok(), "the checked-in plan carries no price or model field");
        for field in ["prices", "character_model", "critic_model"] {
            value[field] = json!("x");
            assert!(serde_json::from_value::<Plan>(value.clone()).is_err(), "{field} is refused");
            value.as_object_mut().unwrap().remove(field);
        }
        value.as_object_mut().unwrap().remove("worlds");
        assert!(serde_json::from_value::<Plan>(value).is_err(), "a missing field is refused");
    }

    #[test]
    fn a_note_is_read_by_title_and_a_missing_one_says_so() {
        let book = NoteBook {
            premise: String::new(),
            notes: vec![SnapNote { reference: "Places/Low Sere.md".into(), title: "Low Sere".into(), aliases: vec!["the Sere".into()], body: "A drowned market.".into() }],
        };
        assert!(book.read("the sere").contains("A drowned market."));
        assert!(book.read("zzzz").starts_with("No note"));
    }
}
