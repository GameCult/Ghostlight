//! The Dungeon's world waves: after a closed turn the timeline plans one wave
//! of the gestalt hierarchy, freezes it, runs it through the controller organ,
//! and keeps what moved so the DM's next opening view can say so.
//!
//! The planner and the wave runner are the library's (`plan_wave`,
//! `run_frozen_cells`), the same ones the verse tick drives. What is the
//! Dungeon's is whose knobs they are (the DM's, persisted per timeline in
//! `knobs`), when a wave runs (after a closed turn, in the background window,
//! under the sweep lock) and who owns time: never a wave. The player's own room
//! is the DM's `react`, so a wave gives its people no turn. A wave plans over the clock as the DM
//! left it, so with no time passed nothing is due and no call is made.
//!
//! A wave is frozen under its closed turn's log `seq` before its first
//! inference and closed once with its report; a wave left open (a process that
//! died, a fault that left a cell pending) is finished as frozen before any new
//! wave is planned, under the window ledger it opened in, so its cells
//! re-submit the command ids they first held.

use crate::{
    knobs::Target,
    run_ahead::{focus_of, player_places},
    timelines::TimelineHost,
};
use anyhow::{Context, ensure};
use chrono::Utc;
use cultcache_rs::{CacheBackingStore, CultCacheEnvelope, OwnedRedbMessagePackBackingStore};
use ghostlight::{
    Deferral, FictionalMinutes, FrozenCell, InferencePort, LaneTokens, NodeId, RecordedKnobs, TickIndex,
    WaveClock, WaveSpend, WaveStop, act_line, acts_since, deferred_nodes, node_reports, plan_wave,
    run_frozen_cells,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use tokio::sync::Mutex;

const TYPE: &str = "ghostlight.dungeon_wave.v2";

/// The acts one opening view lists, and the characters one act line keeps: the
/// view is a digest, and the kernel holds the rest.
const VIEW_ACTS: usize = 24;
const VIEW_LINE_CHARS: usize = 280;

/// What a node's turn moved, as the DM reads it: frozen when the wave closed,
/// so the labels and lines are what the world said then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NodeMoved {
    pub(crate) label: String,
    pub(crate) distance: u8,
    pub(crate) acts: Vec<String>,
    /// Tokens the node's calls were charged.
    pub(crate) tokens: u64,
}

/// A node due that took no turn, or not all of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NodeWaiting {
    pub(crate) label: String,
    pub(crate) reason: Deferral,
}

/// A wave as it ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaveReport {
    pub(crate) nodes: Vec<NodeMoved>,
    pub(crate) waiting: Vec<NodeWaiting>,
    /// True when the window's wave allowance ran out before the last cell.
    pub(crate) out_of_allowance: bool,
    /// Asked-for targets that had no turn to take.
    pub(crate) nothing_stirred: Vec<String>,
}

/// One wave, document `ghostlight.dungeon_wave.v2`, keyed by the `seq` of the
/// closed turn it followed. Opened once with its cells and closed once with its
/// report; never reopened or deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaveRecord {
    pub(crate) turn_seq: u64,
    /// The world revision the wave opened at: also the window ledger it spends
    /// in and the revision its acts are read past.
    pub(crate) revision: u64,
    pub(crate) opened_now: u64,
    pub(crate) knobs: RecordedKnobs,
    /// The window allowances in force when the wave planned, kept as the
    /// record; the window the wave runs in follows the knobs as they stand.
    pub(crate) allowances: LaneTokens,
    /// The DM's focus entries holding when the wave planned, and the nodes the
    /// DM asked to run in it.
    pub(crate) focus: Vec<Target>,
    pub(crate) forced: Vec<Target>,
    /// Labels of the asked-for targets no one had a turn to take for, frozen
    /// with the plan: the DM's next view says nothing stirred there.
    pub(crate) quiet: Vec<String>,
    pub(crate) cells: Vec<FrozenCell>,
    /// What the plan left out, frozen with the cells.
    pub(crate) deferred: Vec<(NodeId, Deferral)>,
    pub(crate) report: Option<WaveReport>,
    /// The turn whose opening view carried the report.
    pub(crate) seen_by: Option<String>,
}

fn key_of(seq: u64) -> String {
    format!("{seq:012}")
}

/// The timeline's waves in one CultCache file.
pub(crate) struct WaveStore {
    store: OwnedRedbMessagePackBackingStore,
    waves: BTreeMap<u64, WaveRecord>,
}

pub(crate) type WaveLog = Arc<Mutex<WaveStore>>;

impl WaveStore {
    pub(crate) fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let store = OwnedRedbMessagePackBackingStore::new(path.as_ref())?;
        store.validate_path_identity().context("wave store path identity is invalid")?;
        let mut waves = BTreeMap::new();
        for row in store.pull_all()? {
            ensure!(row.r#type == TYPE, "the wave store holds a foreign record");
            let record: WaveRecord = rmp_serde::from_slice(&row.payload).context("a wave did not decode")?;
            ensure!(row.key == key_of(record.turn_seq), "a wave sits under the wrong key");
            waves.insert(record.turn_seq, record);
        }
        Ok(Self { store, waves })
    }

    fn put(&mut self, record: WaveRecord) -> anyhow::Result<()> {
        let row = CultCacheEnvelope {
            key: key_of(record.turn_seq),
            r#type: TYPE.into(),
            payload: rmp_serde::to_vec_named(&record)?,
            stored_at: Utc::now().to_rfc3339(),
            schema_id: Some(TYPE.into()),
        };
        self.store.validate_path_identity().context("wave store ownership was lost")?;
        self.store.push(&row)?;
        self.waves.insert(record.turn_seq, record);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn wave(&self, turn_seq: u64) -> Option<WaveRecord> {
        self.waves.get(&turn_seq).cloned()
    }

    /// Every node turn the closed waves report, as its distance from the focus
    /// and the tokens it was charged.
    pub(crate) fn node_turns(&self) -> Vec<(u8, u64)> {
        self.waves
            .values()
            .filter_map(|wave| wave.report.as_ref())
            .flat_map(|report| report.nodes.iter().map(|node| (node.distance, node.tokens)))
            .collect()
    }

    pub(crate) fn contains(&self, turn_seq: u64) -> bool {
        self.waves.contains_key(&turn_seq)
    }

    /// Freezes a wave. A turn's wave is frozen once.
    pub(crate) fn open_wave(&mut self, record: WaveRecord) -> anyhow::Result<()> {
        ensure!(!self.contains(record.turn_seq), "that turn's wave is already frozen");
        ensure!(record.report.is_none() && record.seen_by.is_none(), "a wave opens unreported");
        self.put(record)
    }

    /// Closes a wave with its report. A wave closes once.
    pub(crate) fn close_wave(&mut self, turn_seq: u64, report: WaveReport) -> anyhow::Result<()> {
        let mut record = self.waves.get(&turn_seq).cloned().context("no such wave")?;
        ensure!(record.report.is_none(), "that wave is already closed");
        record.report = Some(report);
        self.put(record)
    }

    /// The waves still open, oldest first.
    pub(crate) fn open_waves(&self) -> Vec<WaveRecord> {
        self.waves.values().filter(|record| record.report.is_none()).cloned().collect()
    }

    /// The closed waves `viewer`'s opening view carries, oldest first: those no
    /// turn has carried yet, marked as this turn's, and those already marked as
    /// this turn's, so asking again answers the same.
    pub(crate) fn take_unseen(&mut self, viewer: &str) -> anyhow::Result<Vec<WaveRecord>> {
        let mut taken = Vec::new();
        let keys: Vec<u64> = self.waves.keys().copied().collect();
        for key in keys {
            let mut record = self.waves[&key].clone();
            if record.report.is_none() {
                continue;
            }
            match record.seen_by.as_deref() {
                Some(seen) if seen == viewer => {}
                Some(_) => continue,
                None => {
                    record.seen_by = Some(viewer.to_owned());
                    self.put(record.clone())?;
                }
            }
            taken.push(record);
        }
        Ok(taken)
    }
}

/// The section of the DM's opening view for waves it has not seen: what moved
/// off-screen, by node, and which due nodes did not run. Empty when there is
/// nothing to say, so a table with no waves opens as it always did.
pub(crate) fn offscreen_view(waves: &[WaveRecord]) -> String {
    let reports: Vec<&WaveReport> = waves.iter().filter_map(|wave| wave.report.as_ref()).collect();
    let mut lines: Vec<String> = Vec::new();
    let mut shown = 0usize;
    let mut more = 0usize;
    for report in &reports {
        for node in &report.nodes {
            let mut acts = Vec::new();
            for act in &node.acts {
                if shown >= VIEW_ACTS {
                    more += 1;
                } else {
                    shown += 1;
                    acts.push(act.chars().take(VIEW_LINE_CHARS).collect::<String>());
                }
            }
            if !acts.is_empty() {
                lines.push(format!("- {} (distance {}): {}", node.label, node.distance, acts.join("; ")));
            }
        }
    }
    let mut out = String::new();
    let mut quiet: Vec<&str> = Vec::new();
    for label in reports.iter().flat_map(|report| report.nothing_stirred.iter()) {
        if !quiet.contains(&label.as_str()) {
            quiet.push(label);
        }
    }
    for label in quiet {
        out.push_str(&format!("Nothing stirred at {label}: you asked for its turn and no one there had one to take.\n"));
    }
    if !out.is_empty() {
        out.push('\n');
    }
    if !lines.is_empty() {
        out.push_str("Off-screen since your last turn (the world beyond the room moved; the player knows none of it unless it reaches them):\n");
        for line in &lines {
            out.push_str(line);
            out.push('\n');
        }
        if more > 0 {
            out.push_str(&format!("- and {more} more acts the world holds\n"));
        }
        out.push('\n');
    }
    let mut waiting: Vec<String> = Vec::new();
    for report in &reports {
        for node in &report.waiting {
            let why = match node.reason {
                Deferral::OverBound => "over the node-turn bound",
                Deferral::Allowance => "past the allowance",
                Deferral::NotDue => continue,
            };
            let entry = format!("{} ({why})", node.label);
            if !waiting.contains(&entry) {
                waiting.push(entry);
            }
        }
    }
    if !waiting.is_empty() {
        out.push_str(&format!("Due but not run, and still due next time: {}\n\n", waiting.join(", ")));
    }
    out
}

/// Runs the timeline's world after a closed turn, `turn_seq` being its log
/// entry: finishes any wave left open, then plans and runs the wave the clock
/// makes due. Holds the sweep lock, so it never overlaps a run-ahead sweep, and
/// waits for it rather than dropping the wave a sweep would have blocked.
pub(crate) async fn run_waves(host: &TimelineHost, turn_seq: u64) {
    let _running = host.sweeping.lock().await;
    if let Err(error) = move_world(host, turn_seq).await {
        tracing::warn!(%error, turn_seq, "a world wave could not run");
    }
}

async fn move_world(host: &TimelineHost, turn_seq: u64) -> anyhow::Result<()> {
    let open = host.waves.lock().await.open_waves();
    for record in open {
        if !finish(host, record).await? {
            return Ok(());
        }
    }
    if host.waves.lock().await.contains(turn_seq) {
        return Ok(());
    }
    let planned = plan(host, turn_seq).await?;
    if let Some(record) = &planned {
        host.waves.lock().await.open_wave(record.clone())?;
    }
    // The asked-for nodes belong to the wave that planned them, run or not.
    {
        let mut knobs = host.knobs.lock().await;
        let mut next = knobs.current();
        if !next.forced.is_empty() {
            next.forced.clear();
            knobs.replace(next)?;
        }
    }
    if let Some(record) = planned {
        finish(host, record).await?;
    }
    Ok(())
}

/// The wave the clock makes due, frozen but not yet opened; none when nothing
/// is due. A voice the world has never given an opportunity is attended at the
/// clock's origin, so a world's people are first due when their band's period
/// has passed, and a wave never turns a world whose clock has not moved.
async fn plan(host: &TimelineHost, turn_seq: u64) -> anyhow::Result<Option<WaveRecord>> {
    let world = host.world.snapshot().await?;
    let mut opportunities = host.world.opportunities().await?;
    let graph = host.world.agency_graph().await?;
    let mut hierarchy = host.world.hierarchy().await?;
    // The player's room is the DM's `react`: a wave turning its people too would
    // give them a second voice in the same moment.
    let room = player_places(&world);
    opportunities.retain(|opportunity| {
        !world.place_of(opportunity.scope.subject_id).is_some_and(|place| room.contains(&place))
    });
    for opportunity in &opportunities {
        hierarchy
            .last_attended
            .entry(opportunity.scope.subject_id)
            .or_insert(FictionalMinutes(0));
    }
    let dm = host.knobs.lock().await.current();
    let knobs = dm.gestalt()?;
    let forced: Vec<NodeId> = dm.forced.iter().filter_map(|target| target.node(&hierarchy)).collect();
    let wave = plan_wave(
        WaveClock {
            world: world.world_id,
            ordinal: TickIndex(turn_seq),
            now: FictionalMinutes(world.now.0),
        },
        &hierarchy,
        &opportunities,
        &graph,
        &focus_of(&world, &hierarchy, &dm),
        &forced,
        &knobs,
    )?;
    let cells = wave.frozen();
    // An asked-for target whose node neither takes a turn nor waits has no one
    // there to act.
    let quiet: Vec<String> = dm
        .forced
        .iter()
        .filter(|target| {
            target.node(&hierarchy).is_none_or(|node| {
                !wave.turns.iter().any(|turn| turn.node == node) && !wave.deferred.iter().any(|(id, _)| *id == node)
            })
        })
        .map(|target| target.label(&world))
        .collect();
    if cells.is_empty() && quiet.is_empty() {
        return Ok(None);
    }
    Ok(Some(WaveRecord {
        turn_seq,
        revision: world.revision,
        opened_now: world.now.0,
        knobs: RecordedKnobs::of(&knobs),
        allowances: dm.allowances,
        focus: dm.standing(world.now.0).map(|lease| lease.target).collect(),
        forced: dm.forced.clone(),
        quiet,
        cells,
        deferred: wave.deferred,
        report: None,
        seen_by: None,
    }))
}

/// Runs an open wave's frozen cells under the window ledger it opened in and
/// closes it with its report. False when a cell did not finish and the wave
/// stays open: its unreached members resume at the next trigger.
async fn finish(host: &TimelineHost, record: WaveRecord) -> anyhow::Result<bool> {
    let world = host.world.snapshot().await?;
    let window = Arc::new(host.window(record.revision, &world, host.knobs.lock().await.current().allowances)?);
    let port: Arc<dyn InferencePort> = window.clone();
    let runner = host.controllers.through(port);
    let ordinal = TickIndex(record.turn_seq);
    let outcome = run_frozen_cells(&host.world, &runner, ordinal, &record.cells).await;
    if let Some(WaveStop::Fault(code)) = outcome.stop {
        tracing::warn!(code, turn_seq = record.turn_seq, "a world wave stopped with cells unfinished");
        return Ok(false);
    }
    let Some(acts) = acts_since(host.world.operator_log().await, record.revision) else {
        return Ok(false);
    };
    let after = host.world.snapshot().await?;
    let hierarchy = host.world.hierarchy().await?;
    let spend = WaveSpend::of(&window.records()?, world.world_id, ordinal, &record.cells)?;
    let nodes = node_reports(&record.cells, &outcome, acts, &spend, &after, &hierarchy)
        .into_iter()
        .filter_map(|node| {
            Some(NodeMoved {
                label: node.label,
                distance: node.distance?,
                acts: node.acts.iter().map(act_line).collect(),
                tokens: node.spent,
            })
        })
        .collect();
    let waiting = deferred_nodes(&record.deferred, &record.cells, &outcome, &after, &hierarchy)
        .into_iter()
        .map(|node| NodeWaiting { label: node.label, reason: node.reason })
        .collect();
    let report = WaveReport {
        nodes,
        waiting,
        out_of_allowance: outcome.stop == Some(WaveStop::Budget),
        nothing_stirred: record.quiet.clone(),
    };
    host.waves.lock().await.close_wave(record.turn_seq, report)?;
    Ok(true)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        catalog::timeline_id,
        knobs::{self, DmKnobs, KnobStore, Lease},
        play::tests::{ScriptedPort, call_event, output, text_event},
        state_layout::{prepare_admitted_state_layout, prepare_timeline_directory},
        timelines::{Shared, Timelines},
    };
    use ghostlight::{
        CommandBody, CommandId, ControllerModels, CreateWorldIntent, InferenceFault, InferenceOutput,
        InferenceEvent, InferencePurpose, Lens, LensWeights, PlayPort, PreparedInference, PrincipalCommandIntent,
        TickMinutes, VerifiedPrincipalEvidence, WorldMailbox, decode_authoring_calls, id_text,
    };
    use std::path::PathBuf;
    use tokio::sync::{Notify, Semaphore, mpsc};
    use uuid::Uuid;

    fn models() -> ControllerModels {
        ControllerModels {
            projector: crate::test_support::TEST_LANE_MODEL.into(),
            persona: crate::test_support::TEST_LANE_MODEL.into(),
            interpreter: crate::test_support::TEST_LANE_MODEL.into(),
            operational_agent: crate::test_support::TEST_LANE_MODEL.into(),
            elaborator: crate::test_support::TEST_LANE_MODEL.into(),
        }
    }

    fn principal() -> VerifiedPrincipalEvidence {
        VerifiedPrincipalEvidence::new("waves-account", Utc::now() + chrono::Duration::hours(4))
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Warden {
        InTheRoom,
        AtTheGate,
        AtTheWatchedGate,
    }

    /// One timeline whose world holds a player and a `Warden` an operational
    /// agent decides for, on a state root the test can reopen.
    pub(crate) struct Fixture {
        _directory: tempfile::TempDir,
        root: PathBuf,
        pub(crate) id: String,
    }

    impl Fixture {
        /// The Warden stands in a gatehouse down the road from the player, out of
        /// the player's room, and the DM is watching the gatehouse: a lease that
        /// never ends, so his node is open and one band from nothing.
        pub(crate) async fn new() -> Self {
            Self::build(Warden::AtTheWatchedGate).await
        }

        /// The same, with nobody watching the gatehouse.
        async fn unwatched() -> Self {
            Self::build(Warden::AtTheGate).await
        }

        /// The Warden stands in the player's own room.
        async fn in_the_room() -> Self {
            Self::build(Warden::InTheRoom).await
        }

        async fn build(warden: Warden) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(directory.path()).unwrap();
            prepare_admitted_state_layout(&root).unwrap();
            let uuid = Uuid::new_v4();
            let id = timeline_id(uuid);
            let timeline = prepare_timeline_directory(&root, &uuid.hyphenated().to_string()).unwrap();
            let (world, task) = WorldMailbox::open(timeline.join("world.cc")).unwrap();
            let who = principal();
            let receipt = world
                .create(
                    CreateWorldIntent {
                        id: CommandId::new(),
                        title: "Waves".into(),
                        brief: "A table for world waves.".into(),
                        human_subject_label: "Player".into(),
                        narrative_persona_label: None,
                        operational_agent_label: Some("Warden".into()),
                        targets: BTreeMap::new(),
                        jurisdictions: Vec::new(),
                        lens_weights: LensWeights::new(BTreeMap::from([(Lens::Hearth, 1)])),
                        era: None,
                    },
                    &who,
                )
                .await
                .unwrap();
            for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
                let revision = world.snapshot().await.unwrap().revision;
                world
                    .submit_principal(
                        PrincipalCommandIntent {
                            id: CommandId::new(),
                            world_id: receipt.world_id,
                            expected_revision: revision,
                            body,
                        },
                        &who,
                    )
                    .await
                    .unwrap();
            }
            let mut watched = None;
            if warden != Warden::InTheRoom {
                let snapshot = world.snapshot().await.unwrap();
                let warden = snapshot.subjects.iter().find(|subject| subject.label == "Warden").unwrap().id;
                let commons = snapshot.place_of(warden).unwrap();
                let commons = id_text(commons);
                let warden = id_text(warden);
                let declare_place = serde_json::json!({"handle": "gate", "label": "Gatehouse", "container": null}).to_string();
                let declare_route = serde_json::json!({
                    "handle": "road",
                    "label": "The Road",
                    "from": {"ref": "existing", "value": commons},
                    "to": {"ref": "draft", "value": "gate"},
                    "access": {"access": "public"},
                    "cost": 1,
                })
                .to_string();
                let relocate = serde_json::json!({
                    "subject": {"ref": "existing", "value": warden},
                    "via": {"ref": "draft", "value": "road"},
                })
                .to_string();
                let decoded = decode_authoring_calls(&[
                    ("declare_place", declare_place.as_str()),
                    ("declare_route", declare_route.as_str()),
                    ("relocate", relocate.as_str()),
                ])
                .unwrap();
                PlayPort::new(world.clone()).submit_patch(CommandId::new(), decoded.patch).await.unwrap();
                watched = world.snapshot().await.unwrap().places.iter().find(|place| place.label == "Gatehouse").map(|place| place.id);
            }
            drop(world);
            task.await.unwrap();
            if let (Warden::AtTheWatchedGate, Some(gate)) = (warden, watched) {
                let mut store = KnobStore::open(timeline.join("gestalt-knobs.cc")).unwrap();
                let mut doc = store.current();
                doc.focus.push(Lease { target: Target::Place(gate), until: u64::MAX });
                store.replace(doc).unwrap();
            }
            Self {
                _directory: directory,
                root,
                id,
            }
        }

        /// The timelines of one process life over `inference`, and the signal
        /// that a world owner stopped.
        pub(crate) fn open(&self, inference: Arc<dyn InferencePort>) -> (Timelines, mpsc::UnboundedReceiver<String>) {
            let (fatal, stopped) = mpsc::unbounded_channel();
            let timelines = Timelines::new(
                self.root.clone(),
                Shared {
                    inference,
                    models: models(),
                    play_model: crate::test_support::TEST_LANE_MODEL.into(),
                    permits: Arc::new(Semaphore::new(2)),
                },
                fatal,
            );
            (timelines, stopped)
        }
    }

    fn speaks(receipt: &str, text: &str) -> InferenceOutput {
        output(receipt, vec![call_event("act", "speak", serde_json::json!({"text": text}))])
    }

    pub(crate) async fn advance(host: &TimelineHost, minutes: u32) {
        host.world
            .submit_clock(CommandId::new(), TickMinutes::new(minutes).unwrap())
            .await
            .unwrap();
    }

    /// Sets what the timeline's lanes may spend in a window.
    async fn allow(host: &TimelineHost, set: impl FnOnce(&mut LaneTokens)) {
        let mut store = host.knobs.lock().await;
        let mut doc = store.current();
        set(&mut doc.allowances);
        store.replace(doc).unwrap();
    }

    async fn wave_of(host: &TimelineHost, turn_seq: u64) -> Option<WaveRecord> {
        host.waves.lock().await.waves.get(&turn_seq).cloned()
    }

    /// Spec test `a closed turn runs what is due`: once the clock has carried
    /// the Warden past its band, a closed turn runs one wave whose cell commits
    /// through the kernel, in the window's wave lane alone, and the wave never
    /// moves the clock.
    #[tokio::test]
    async fn a_closed_turn_runs_what_is_due() {
        let fixture = Fixture::new().await;
        let port = ScriptedPort::new(vec![speaks("w0", "The gate holds.")]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        advance(&host, 400).await;
        let before = host.world.snapshot().await.unwrap();

        run_waves(&host, 1).await;

        let wave = wave_of(&host, 1).await.expect("the wave was frozen under its turn");
        let report = wave.report.expect("and closed");
        assert_eq!(report.nodes.len(), 1);
        assert_eq!(report.nodes[0].distance, 0);
        assert_eq!(report.nodes[0].acts.len(), 1);
        assert!(report.nodes[0].acts[0].contains("Warden") && report.nodes[0].acts[0].contains("The gate holds."));
        assert!(report.nodes[0].tokens > 0, "the node's spend is reported");
        assert!(!report.out_of_allowance);
        assert_eq!(wave.opened_now, 400);
        assert_eq!(port.seen_requests().len(), 1);
        let log = host.world.operator_log().await.unwrap();
        assert!(log.iter().any(|act| act.speaker_label == "Warden"));
        let after = host.world.snapshot().await.unwrap();
        assert_eq!(after.now, before.now, "a wave never advances the clock");
        let window = ghostlight::RunId::new(&format!("window-{}", wave.revision)).unwrap();
        let spent = host.background.lane_spent(&window).unwrap();
        assert!(spent.wave > 0 && spent.elaboration == 0, "the wave spent in its own lane: {spent:?}");
    }

    /// Spec test `no time, no calls`, and its edge: the world's people are
    /// attended at the clock's origin, so nothing is due before the nearest
    /// band's period has passed and a closed turn calls no model.
    #[tokio::test]
    async fn no_time_no_calls() {
        let fixture = Fixture::new().await;
        let port = ScriptedPort::new(vec![speaks("w0", "The gate holds.")]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        run_waves(&host, 1).await;
        run_waves(&host, 2).await;
        assert!(port.seen_requests().is_empty(), "no time passed, so nothing was due");
        advance(&host, 59).await;
        run_waves(&host, 3).await;
        assert!(port.seen_requests().is_empty(), "one minute short of the band");
        assert!(wave_of(&host, 3).await.is_none(), "an empty wave is not frozen");
        advance(&host, 1).await;
        run_waves(&host, 4).await;
        assert_eq!(port.seen_requests().len(), 1, "the band's period has passed");
    }

    /// A voice attended since is not due again until its band has passed again.
    #[tokio::test]
    async fn an_attended_voice_waits_out_its_band_again() {
        let fixture = Fixture::new().await;
        let port = ScriptedPort::new(vec![speaks("w0", "First."), speaks("w1", "Second.")]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        advance(&host, 400).await;
        run_waves(&host, 1).await;
        run_waves(&host, 2).await;
        assert_eq!(port.seen_requests().len(), 1, "the Warden took its turn at 400 and is not due at 400");
        advance(&host, 60).await;
        run_waves(&host, 3).await;
        assert_eq!(port.seen_requests().len(), 2);
    }

    /// A turn's wave is frozen once: asking again for the same turn plans
    /// nothing new and calls nothing.
    #[tokio::test]
    async fn a_turns_wave_is_frozen_once() {
        let fixture = Fixture::new().await;
        let port = ScriptedPort::new(vec![speaks("w0", "First."), speaks("w1", "Again.")]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        advance(&host, 400).await;
        run_waves(&host, 1).await;
        advance(&host, 400).await;
        run_waves(&host, 1).await;
        assert_eq!(port.seen_requests().len(), 1);
        let mut waves = host.waves.lock().await;
        assert!(waves.contains(1) && !waves.contains(7));
        let record = waves.waves[&1].clone();
        assert!(waves.open_wave(record.clone()).is_err(), "a frozen wave is not frozen again");
        assert!(waves.close_wave(1, record.report.clone().unwrap()).is_err(), "a closed wave is not closed again");
    }

    /// Spec test `restart finishes the open wave`: a wave whose cell did not
    /// finish stays open, a new process life finishes it as frozen under the
    /// ledger it opened in, and the resumed call is the cell's own command.
    #[tokio::test]
    async fn restart_finishes_the_open_wave_under_its_own_command_ids() {
        let fixture = Fixture::new().await;
        let down = ScriptedPort::new(vec![]);
        down.push_answer(Err(InferenceFault::retryable("the connector is down")));
        let (timelines, mut stopped) = fixture.open(down.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        advance(&host, 400).await;
        run_waves(&host, 1).await;
        let open = wave_of(&host, 1).await.unwrap();
        assert!(open.report.is_none(), "a cell that did not finish leaves the wave open");
        assert_eq!(host.waves.lock().await.open_waves().len(), 1);
        // A wave left open holds the world's next one back: the open wave is
        // finished first, and a trigger that cannot finish it plans nothing.
        down.push_answer(Err(InferenceFault::retryable("the connector is still down")));
        run_waves(&host, 2).await;
        assert!(wave_of(&host, 2).await.is_none(), "no second wave while one is open");
        assert_eq!(host.waves.lock().await.open_waves().len(), 1);
        drop(host);
        drop(timelines);
        stopped.recv().await.expect("the world owner stopped with the process");

        let up = ScriptedPort::new(vec![speaks("w0", "The gate holds.")]);
        let (timelines, _stopped) = fixture.open(up.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        run_waves(&host, 2).await;
        let finished = wave_of(&host, 1).await.unwrap();
        assert!(finished.report.is_some(), "the open wave was finished");
        assert_eq!(finished.cells, open.cells, "as frozen");
        assert_eq!(finished.revision, open.revision);
        assert!(wave_of(&host, 2).await.is_none(), "the Warden was just attended: nothing new is due");
        let world = host.world.snapshot().await.unwrap().world_id;
        let window = ghostlight::RunId::new(&format!("window-{}", open.revision)).unwrap();
        let spend = WaveSpend::of(&host.background.records(&window).unwrap(), world, TickIndex(1), &open.cells).unwrap();
        assert_eq!(spend.nodes[0].calls, 1, "the resumed call carries the frozen cell's command id");
    }

    /// An allowance that cannot cover a call closes the wave with its nodes
    /// reported as waiting, never dropped, and the provider is not called.
    #[tokio::test]
    async fn an_exhausted_wave_allowance_defers_the_node_and_reports_it() {
        let fixture = Fixture::new().await;
        let port = ScriptedPort::new(vec![speaks("w0", "Unheard.")]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        allow(&host, |allowances| allowances.wave = 0).await;
        advance(&host, 400).await;
        run_waves(&host, 1).await;
        assert!(port.seen_requests().len() <= 1);
        let report = wave_of(&host, 1).await.unwrap().report.expect("a budget stop closes the wave");
        assert!(report.out_of_allowance);
        assert!(
            report.waiting.iter().any(|node| node.reason == Deferral::Allowance),
            "the node past the allowance is reported: {report:?}"
        );
        let log = host.world.operator_log().await.unwrap();
        assert!(log.iter().all(|act| act.speaker_label != "Warden"), "nothing was committed");
    }

    fn moved(label: &str, acts: &[&str]) -> NodeMoved {
        NodeMoved {
            label: label.into(),
            distance: 1,
            acts: acts.iter().map(|act| (*act).to_owned()).collect(),
            tokens: 7,
        }
    }

    fn record(turn_seq: u64, report: Option<WaveReport>) -> WaveRecord {
        WaveRecord {
            turn_seq,
            revision: 1,
            opened_now: 0,
            knobs: DmKnobs::default().knobs,
            allowances: DmKnobs::default().allowances,
            focus: Vec::new(),
            forced: Vec::new(),
            quiet: Vec::new(),
            cells: Vec::new(),
            deferred: Vec::new(),
            report,
            seen_by: None,
        }
    }

    #[test]
    fn the_view_names_what_moved_by_node_and_what_waits() {
        let report = WaveReport {
            nodes: vec![moved("Ironmarket Guild", &["Brask speak says \"Hold the gate.\""]), moved("Quiet Hall", &[])],
            waiting: vec![
                NodeWaiting { label: "Crown".into(), reason: Deferral::OverBound },
                NodeWaiting { label: "Council".into(), reason: Deferral::Allowance },
                NodeWaiting { label: "Hamlet".into(), reason: Deferral::NotDue },
            ],
            out_of_allowance: false,
            nothing_stirred: Vec::new(),
        };
        let view = offscreen_view(&[record(1, Some(report))]);
        assert!(view.contains("Off-screen since your last turn"));
        assert!(view.contains("- Ironmarket Guild (distance 1): Brask speak says \"Hold the gate.\"\n"));
        assert!(!view.contains("Quiet Hall"), "a node that did nothing is not news");
        assert!(view.contains("Due but not run, and still due next time: Crown (over the node-turn bound), Council (past the allowance)\n"));
        assert!(!view.contains("Hamlet"), "a node not yet due is not waiting");
        assert!(!view.contains("more acts"), "nothing was cut, so nothing is counted: {view}");
        assert_eq!(offscreen_view(&[]), "");
        assert_eq!(offscreen_view(&[record(2, None)]), "", "an open wave has nothing to say yet");
    }

    /// A wave is carried by one turn's opening view: the first to ask takes it,
    /// asking again answers the same, and every other turn finds it taken.
    #[test]
    fn a_wave_belongs_to_the_one_view_that_took_it() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = WaveStore::open(directory.path().join("waves.cc")).unwrap();
        for seq in [1, 2] {
            store.open_wave(record(seq, None)).unwrap();
        }
        store.close_wave(1, WaveReport { nodes: Vec::new(), waiting: Vec::new(), out_of_allowance: false, nothing_stirred: Vec::new() }).unwrap();
        assert!(store.take_unseen("first").unwrap().iter().map(|wave| wave.turn_seq).eq([1]), "an open wave is not carried");
        assert!(store.take_unseen("first").unwrap().iter().map(|wave| wave.turn_seq).eq([1]), "asking again answers the same");
        assert!(store.take_unseen("second").unwrap().is_empty(), "a taken wave is not carried twice");
        store.close_wave(2, WaveReport { nodes: Vec::new(), waiting: Vec::new(), out_of_allowance: false, nothing_stirred: Vec::new() }).unwrap();
        assert!(store.take_unseen("second").unwrap().iter().map(|wave| wave.turn_seq).eq([2]));
    }

    /// Waves are keyed by their turn and survive the process: two waves reopen
    /// as two, each as it was closed, each marked as its viewer left it.
    #[test]
    fn waves_survive_a_reopen_each_under_its_own_turn() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("waves.cc");
        {
            let mut store = WaveStore::open(&path).unwrap();
            store.open_wave(record(3, None)).unwrap();
            store.open_wave(record(4, None)).unwrap();
            store.close_wave(4, WaveReport { nodes: vec![moved("Guild", &["acts"])], waiting: Vec::new(), out_of_allowance: false, nothing_stirred: Vec::new() }).unwrap();
            store.take_unseen("viewer").unwrap();
        }
        let store = WaveStore::open(&path).unwrap();
        assert_eq!(store.open_waves().iter().map(|wave| wave.turn_seq).collect::<Vec<_>>(), [3]);
        let closed = store.wave(4).unwrap();
        assert_eq!(closed.report.unwrap().nodes[0].label, "Guild");
        assert_eq!(closed.seen_by.as_deref(), Some("viewer"));
        assert!(store.wave(3).unwrap().seen_by.is_none());
    }

    #[test]
    fn the_view_is_a_digest_not_the_ledger() {
        let long = "x".repeat(VIEW_LINE_CHARS + 50);
        let many: Vec<String> = (0..VIEW_ACTS + 3).map(|n| format!("act {n} {long}")).collect();
        let acts: Vec<&str> = many.iter().map(String::as_str).collect();
        let report = WaveReport { nodes: vec![moved("Guild", &acts)], waiting: Vec::new(), out_of_allowance: false, nothing_stirred: Vec::new() };
        let view = offscreen_view(&[record(1, Some(report))]);
        assert!(view.contains("- and 3 more acts the world holds"), "{view}");
        assert!(!view.contains(&long), "each act keeps its first {VIEW_LINE_CHARS} characters");
        assert!(view.contains(&format!("act 0 {}", "x".repeat(VIEW_LINE_CHARS - "act 0 ".len()))));
        assert!(view.contains(&format!("act {} ", VIEW_ACTS - 1)));
        assert!(!view.contains(&format!("act {VIEW_ACTS} ")));
    }

    /// Spec test `the DM sees what moved`: the next turn's opening prompt names
    /// the off-screen acts and the deferred nodes, once, and the turn after it
    /// opens without them.
    #[tokio::test]
    async fn the_dm_sees_what_moved_once() {
        let fixture = Fixture::new().await;
        let port = ScriptedPort::new(vec![
            speaks("w0", "The gate holds."),
            output("r0", vec![call_event("c0", crate::play::END_TURN_TOOL, serde_json::json!({}))]),
            output("proj-0", vec![text_event("You wait.")]),
            output("r1", vec![call_event("c1", crate::play::END_TURN_TOOL, serde_json::json!({}))]),
            output("proj-1", vec![text_event("You wait again.")]),
        ]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        advance(&host, 400).await;
        run_waves(&host, 1).await;
        {
            let mut waves = host.waves.lock().await;
            waves.open_wave(record(2, None)).unwrap();
            let report = WaveReport {
                nodes: Vec::new(),
                waiting: vec![NodeWaiting { label: "Crown".into(), reason: Deferral::OverBound }],
                out_of_allowance: false,
                nothing_stirred: Vec::new(),
            };
            waves.close_wave(2, report).unwrap();
        }
        let who = principal();
        host.play.run(&who, Uuid::new_v4().to_string(), "I wait.".into()).await.unwrap();
        let first = serde_json::to_string(&port.seen_requests()[1]).unwrap();
        assert!(first.contains("Off-screen since your last turn"), "{first}");
        assert!(first.contains("Warden") && first.contains("The gate holds."));
        assert!(first.contains("Crown (over the node-turn bound)"));
        assert!(
            first.find("Off-screen since").unwrap() < first.find("The player writes:").unwrap(),
            "the view opens before the player's words"
        );
        assert!(first.contains("The world beyond the room, and the gears you may turn"), "{first}");
        assert!(first.contains("60, 360, 1440, 10080") && first.contains("Depth 2"), "the knobs as they stand");
        assert!(first.contains("wave 200000 tokens, elaboration 200000 tokens"));
        assert!(first.contains("The player's focus runs The Commons > world."), "the focus path by label");
        let charged = wave_of(&host, 1).await.unwrap().report.unwrap().nodes[0].tokens;
        assert!(charged > 1);
        assert!(
            first.contains(&format!("band 0: {charged} tokens over 1 node turns")),
            "what the wave's node turn cost, on average, in its band"
        );
        host.play.run(&who, Uuid::new_v4().to_string(), "I wait again.".into()).await.unwrap();
        let second = serde_json::to_string(&port.seen_requests()[3]).unwrap();
        assert!(!second.contains("Off-screen since your last turn") && !second.contains("Crown"), "{second}");
    }

    /// A DM round that makes `calls` and ends the turn, and the narration after.
    fn dm_turn_script(calls: Vec<(&str, serde_json::Value)>) -> Vec<InferenceOutput> {
        let mut events: Vec<InferenceEvent> = calls
            .into_iter()
            .enumerate()
            .map(|(number, (name, arguments))| call_event(&format!("c{number}"), name, arguments))
            .collect();
        events.push(call_event("end", crate::play::END_TURN_TOOL, serde_json::json!({})));
        vec![output("r0", events), output("proj-0", vec![text_event("You wait.")])]
    }

    /// Spec test `tune persists`: a depth the DM tuned survives a process
    /// restart, and the next wave records the knobs it planned under.
    #[tokio::test]
    async fn a_tuned_depth_survives_a_restart_and_is_recorded_in_the_next_wave() {
        let fixture = Fixture::new().await;
        let port = ScriptedPort::new(dm_turn_script(vec![(
            crate::play::TUNE_TOOL,
            serde_json::json!({"depth": 3, "bands": [10, 60], "wave_allowance": 90000}),
        )]));
        let (timelines, mut stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        assert_eq!(host.knobs.lock().await.current().knobs, DmKnobs::default().knobs, "a Begin's knobs until the DM tunes");
        host.play.run(&principal(), Uuid::new_v4().to_string(), "I wait.".into()).await.unwrap();
        assert_eq!(host.knobs.lock().await.current().knobs.depth, 3);
        drop(host);
        drop(timelines);
        stopped.recv().await.expect("the world owner stopped with the process");

        let up = ScriptedPort::new(vec![speaks("w0", "The gate holds.")]);
        let (timelines, _stopped) = fixture.open(up.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        let kept = host.knobs.lock().await.current();
        assert_eq!((kept.knobs.depth, kept.knobs.bands.clone(), kept.allowances.wave), (3, vec![10, 60], 90_000));
        advance(&host, 20).await;
        run_waves(&host, 1).await;
        let wave = wave_of(&host, 1).await.expect("the Warden was due past the tuned band");
        assert_eq!((wave.knobs.depth, wave.knobs.bands.clone()), (3, vec![10, 60]));
        assert_eq!(wave.allowances.wave, 90_000, "the wave records the allowances its ledger opened with");
    }

    /// Spec test `lease closes lazily`: a DM focus entry holds for the waves
    /// inside its lease and is gone from the first wave after it; the document
    /// keeps the entry until the DM next tunes.
    #[tokio::test]
    async fn a_dm_focus_entry_closes_in_the_first_wave_after_its_lease() {
        let fixture = Fixture::new().await;
        let port = ScriptedPort::new(vec![speaks("w0", "One."), speaks("w1", "Two."), speaks("w2", "Three.")]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        let world = host.world.snapshot().await.unwrap();
        let gate = world.places.iter().find(|place| place.label == "Gatehouse").unwrap().id;
        {
            let mut store = host.knobs.lock().await;
            let asked = serde_json::json!({
                "bands": [10],
                "focus_add": [{"target": id_text(gate), "lease_minutes": 60}],
            });
            let (next, _) = knobs::tune(&store.current(), &asked.to_string(), &world, world.now.0).unwrap();
            store.replace(next).unwrap();
        }
        for (minutes, turn) in [(20, 1), (20, 2), (30, 3)] {
            advance(&host, minutes).await;
            run_waves(&host, turn).await;
        }
        let held = vec![Target::Place(gate)];
        assert_eq!(wave_of(&host, 1).await.unwrap().focus, held, "inside the lease, at minute 20");
        assert_eq!(wave_of(&host, 2).await.unwrap().focus, held, "inside the lease, at minute 40");
        assert!(wave_of(&host, 3).await.unwrap().focus.is_empty(), "at minute 70 the lease has ended");

        let hierarchy = host.world.hierarchy().await.unwrap();
        let dm = host.knobs.lock().await.current();
        assert_eq!(dm.focus.len(), 1, "demotion is lazy: the entry stays until the next tune");
        let looks_at_gate = |now: u64| {
            let mut then = world.clone();
            then.now = FictionalMinutes(now);
            focus_of(&then, &hierarchy, &dm).places.contains(&gate)
        };
        let commons = player_places(&world)[0];
        let mut also = dm.clone();
        also.focus = vec![Lease { target: Target::Place(commons), until: u64::MAX }];
        assert_eq!(focus_of(&world, &hierarchy, &also).places, vec![commons], "the player's own place is not listed twice");
        assert!(looks_at_gate(59), "a lease of 60 holds at minute 59");
        assert!(!looks_at_gate(60), "and has ended at minute 60");
    }

    /// What `run_world` of the gatehouse does to a timeline whose clock
    /// has not moved, with the wave lane allowing `wave` tokens: the wave it
    /// froze, whether the Warden acted, and the knobs after.
    async fn forced_wave(wave: u64) -> (WaveRecord, bool, DmKnobs, u64) {
        let fixture = Fixture::unwatched().await;
        let port = ScriptedPort::new(vec![]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        allow(&host, |allowances| allowances.wave = wave).await;
        let world = host.world.snapshot().await.unwrap();
        let gate = id_text(world.places.iter().find(|place| place.label == "Gatehouse").unwrap().id);
        for answer in dm_turn_script(vec![(crate::play::RUN_WORLD_TOOL, serde_json::json!({"targets": [gate]}))]) {
            port.push_answer(Ok(answer));
        }
        port.push_answer(Ok(speaks("w0", "The gate holds.")));
        host.play.run(&principal(), Uuid::new_v4().to_string(), "I wait.".into()).await.unwrap();
        assert_eq!(host.knobs.lock().await.current().forced.len(), 1, "queued until a wave takes it");
        let seq = host.play.last_logged().await;
        run_waves(&host, seq).await;
        let log = host.world.operator_log().await.unwrap();
        let wave = wave_of(&host, seq).await.expect("the asked-for node froze a wave though nothing was due");
        let acted = log.iter().any(|act| act.speaker_label == "Warden");
        let window = ghostlight::RunId::new(&format!("window-{}", wave.revision)).unwrap();
        let spent = host.background.lane_spent(&window).unwrap().wave;
        (wave, acted, host.knobs.lock().await.current(), spent)
    }

    /// Spec test `run_world forces within allowance`: a node the DM named runs
    /// in the post-turn wave though its band has not passed, and the wave takes
    /// the request with it.
    #[tokio::test]
    async fn run_world_runs_a_node_that_is_not_due() {
        let (wave, acted, after, spent) = forced_wave(200_000).await;
        let report = wave.report.expect("closed");
        assert_eq!(report.nodes.len(), 1);
        assert_eq!(report.nodes[0].label, "Gatehouse");
        assert!(acted, "the Warden took the turn the DM asked for");
        assert_eq!(wave.opened_now, 0, "no time had passed: only the DM's ask made it due");
        assert_eq!(wave.forced.len(), 1);
        assert!(after.forced.is_empty(), "the wave took the request");
        assert!(spent > 0, "the turn was charged to the wave lane");
    }

    /// The same ask with the wave allowance spent: the node is reported
    /// deferred for the allowance, no provider is called for it and the request
    /// is still the wave's, not carried to the next.
    #[tokio::test]
    async fn a_run_world_past_the_allowance_is_reported_deferred() {
        let (wave, acted, after, spent) = forced_wave(0).await;
        let report = wave.report.expect("a budget stop closes the wave");
        assert!(report.out_of_allowance);
        assert!(report.waiting.iter().any(|node| node.reason == Deferral::Allowance), "{report:?}");
        assert!(!acted && spent == 0, "the call was refused before the provider: nothing committed, nothing spent");
        assert!(after.forced.is_empty());
    }

    /// The player's room is the DM's `react`: a wave gives its people no turn,
    /// forced or due.
    #[tokio::test]
    async fn a_wave_gives_no_turn_to_the_players_room() {
        let fixture = Fixture::in_the_room().await;
        let port = ScriptedPort::new(vec![speaks("w0", "Doubled.")]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        let world = host.world.snapshot().await.unwrap();
        let mut doc = host.knobs.lock().await.current();
        doc.knobs.bands = vec![1];
        let room = serde_json::json!({"targets": [id_text(player_places(&world)[0])]}).to_string();
        doc.forced = knobs::run_world(&room, &world).unwrap();
        host.knobs.lock().await.replace(doc).unwrap();
        advance(&host, 400).await;
        run_waves(&host, 1).await;
        assert!(port.seen_requests().is_empty(), "the Warden stands in the player's room");
        let wave = wave_of(&host, 1).await.expect("an asked-for target nobody could act for is still told");
        let report = wave.report.expect("closed");
        assert!(report.nodes.is_empty() && wave.cells.is_empty());
        assert_eq!(report.nothing_stirred, vec!["The Commons".to_owned()]);
        assert!(host.knobs.lock().await.current().forced.is_empty(), "the wave took the request");
        let view = offscreen_view(&[wave_of(&host, 1).await.unwrap()]);
        assert!(view.contains("Nothing stirred at The Commons"), "{view}");
        assert!(!view.contains("Off-screen since"), "{view}");
    }

    /// Only the target no one could act for is told: the gatehouse took its
    /// turn, the player's room had no one to give one.
    #[tokio::test]
    async fn only_the_target_nobody_could_act_for_is_told() {
        let fixture = Fixture::unwatched().await;
        let port = ScriptedPort::new(vec![speaks("w0", "The gate holds.")]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        let world = host.world.snapshot().await.unwrap();
        let ids: Vec<String> = world.places.iter().map(|place| id_text(place.id)).collect();
        let mut doc = host.knobs.lock().await.current();
        doc.forced = knobs::run_world(&serde_json::json!({"targets": ids}).to_string(), &world).unwrap();
        host.knobs.lock().await.replace(doc).unwrap();
        run_waves(&host, 1).await;
        let wave = wave_of(&host, 1).await.unwrap();
        assert_eq!(wave.quiet, vec!["The Commons".to_owned()], "the gatehouse had a Warden");
        assert_eq!(wave.report.unwrap().nodes.len(), 1);
    }

    /// A tune made while the window at the current revision is open binds it:
    /// the allowance that refused a wave is raised and the next wave at the
    /// same revision runs, spending what the ledger already held on top.
    #[tokio::test]
    async fn an_allowance_tuned_mid_window_binds_the_open_window() {
        let fixture = Fixture::new().await;
        let port = ScriptedPort::new(vec![speaks("w0", "The gate holds.")]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        allow(&host, |allowances| allowances.wave = 0).await;
        advance(&host, 400).await;
        run_waves(&host, 1).await;
        let refused = wave_of(&host, 1).await.unwrap().report.unwrap();
        assert!(refused.out_of_allowance && refused.nodes.iter().all(|node| node.acts.is_empty()), "{refused:?}");
        let revision = wave_of(&host, 1).await.unwrap().revision;
        allow(&host, |allowances| allowances.wave = 200_000).await;
        run_waves(&host, 2).await;
        let wave = wave_of(&host, 2).await.expect("the Warden was still due");
        assert_eq!(wave.revision, revision, "the same world revision, so the same open window");
        let report = wave.report.unwrap();
        assert!(!report.out_of_allowance && report.nodes.len() == 1, "{report:?}");
        let window = ghostlight::RunId::new(&format!("window-{revision}")).unwrap();
        assert!(host.background.lane_spent(&window).unwrap().wave > 0);
        // Lowered under what the window holds, the lane is exhausted, not broken.
        allow(&host, |allowances| allowances.wave = 1).await;
        let world = host.world.snapshot().await.unwrap();
        let window = host.window(revision, &world, host.knobs.lock().await.current().allowances);
        assert!(window.is_ok(), "a lowered allowance opens the window");
    }

    /// A port that holds the operational agent's call until the test lets it
    /// go, and answers every other call from its script.
    struct HeldPort {
        inner: Arc<ScriptedPort>,
        entered: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl InferencePort for HeldPort {
        fn prepare(&self, request: ghostlight::InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            self.inner.prepare(request)
        }

        async fn infer(&self, request: PreparedInference) -> Result<InferenceOutput, InferenceFault> {
            if request.purpose == InferencePurpose::OperationalAgent {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.infer(request).await
        }
    }

    /// Spec test `background never blocks play`: a play turn is accepted, runs
    /// and closes while a wave sits inside a model call.
    #[tokio::test]
    async fn background_never_blocks_play() {
        let fixture = Fixture::new().await;
        let held = Arc::new(HeldPort {
            inner: ScriptedPort::new(vec![
                output("r0", vec![call_event("c0", crate::play::END_TURN_TOOL, serde_json::json!({}))]),
                output("proj-0", vec![text_event("You wait.")]),
                speaks("w0", "The gate holds."),
            ]),
            entered: Notify::new(),
            release: Notify::new(),
        });
        let (timelines, _stopped) = fixture.open(held.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        advance(&host, 400).await;
        let waving = {
            let host = host.clone();
            tokio::spawn(async move { run_waves(&host, 1).await })
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), held.entered.notified())
            .await
            .expect("the wave reached the model");
        assert!(host.sweeping.try_lock().is_err(), "the wave holds the sweep lock");

        let who = principal();
        let ran = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            host.play.run(&who, Uuid::new_v4().to_string(), "I wait.".into()),
        )
        .await
        .expect("the play turn did not wait for the wave");
        ran.unwrap();
        assert!(!waving.is_finished(), "the wave is still inside its call");

        held.release.notify_one();
        waving.await.unwrap();
        assert!(wave_of(&host, 1).await.unwrap().report.is_some());
    }
}
