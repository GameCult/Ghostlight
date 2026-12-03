//! The Dungeon's world waves: after a closed turn the timeline plans one wave
//! of the gestalt hierarchy, freezes it, runs it through the controller organ,
//! and keeps what moved so the DM's next opening view can say so.
//!
//! The planner and the wave runner are the library's (`plan_wave`,
//! `run_frozen_cells`), the same ones the verse tick drives. What is the
//! Dungeon's is who sets the knobs (constants here until the DM can), when a
//! wave runs (after a closed turn, in the background window, under the sweep
//! lock) and who owns time: never a wave. A wave plans over the clock as the DM
//! left it, so with no time passed nothing is due and no call is made.
//!
//! A wave is frozen under its closed turn's log `seq` before its first
//! inference and closed once with its report; a wave left open (a process that
//! died, a fault that left a cell pending) is finished as frozen before any new
//! wave is planned, under the window ledger it opened in, so its cells
//! re-submit the command ids they first held.

use crate::{begin::Scale, run_ahead::focus_of, timelines::TimelineHost};
use anyhow::{Context, ensure};
use chrono::Utc;
use cultcache_rs::{CacheBackingStore, CultCacheEnvelope, OwnedRedbMessagePackBackingStore};
use ghostlight::{
    CoverBudget, Deferral, FictionalMinutes, FrozenCell, GestaltKnobs, InferencePort, NodeId,
    RecordedKnobs, TickIndex, TickMinutes, WaveClock, WaveSpend, WaveStop, act_line, acts_since,
    deferred_nodes, node_reports, plan_wave, run_frozen_cells,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use tokio::sync::Mutex;

const TYPE: &str = "ghostlight.dungeon_wave.v1";

/// The acts one opening view lists, and the characters one act line keeps: the
/// view is a digest, and the kernel holds the rest.
const VIEW_ACTS: usize = 24;
const VIEW_LINE_CHARS: usize = 280;

/// The standing knobs of a Dungeon wave: bands of an hour, six hours, a day and
/// a week by distance from the player's place, the focus opened two nodes up,
/// four node turns a wave, and each node's cover at four cells of six. The
/// allowances are `Scale::window`'s. The DM sets these from `dm-gestalt-knobs`.
pub(crate) fn default_knobs() -> GestaltKnobs {
    let band = |minutes| TickMinutes::new(minutes).expect("a band is inside the clock's span");
    GestaltKnobs {
        bands: vec![band(60), band(360), band(1440), band(10_080)],
        depth: 2,
        max_node_turns: 4,
        cover: CoverBudget {
            cells: 4,
            constituent_cap: 6,
            urgency_slots: 1,
        },
    }
}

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
}

/// One wave, document `ghostlight.dungeon_wave.v1`, keyed by the `seq` of the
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
pub(crate) async fn run_waves(host: &TimelineHost, scale: &Scale, turn_seq: u64) {
    let _running = host.sweeping.lock().await;
    if let Err(error) = move_world(host, scale, turn_seq).await {
        tracing::warn!(%error, turn_seq, "a world wave could not run");
    }
}

async fn move_world(host: &TimelineHost, scale: &Scale, turn_seq: u64) -> anyhow::Result<()> {
    let open = host.waves.lock().await.open_waves();
    for record in open {
        if !finish(host, scale, record).await? {
            return Ok(());
        }
    }
    if host.waves.lock().await.contains(turn_seq) {
        return Ok(());
    }
    let Some(record) = plan(host, turn_seq).await? else {
        return Ok(());
    };
    host.waves.lock().await.open_wave(record.clone())?;
    finish(host, scale, record).await?;
    Ok(())
}

/// The wave the clock makes due, frozen but not yet opened; none when nothing
/// is due. A voice the world has never given an opportunity is attended at the
/// clock's origin, so a world's people are first due when their band's period
/// has passed, and a wave never turns a world whose clock has not moved.
async fn plan(host: &TimelineHost, turn_seq: u64) -> anyhow::Result<Option<WaveRecord>> {
    let world = host.world.snapshot().await?;
    let opportunities = host.world.opportunities().await?;
    let graph = host.world.agency_graph().await?;
    let mut hierarchy = host.world.hierarchy().await?;
    for opportunity in &opportunities {
        hierarchy
            .last_attended
            .entry(opportunity.scope.subject_id)
            .or_insert(FictionalMinutes(0));
    }
    let knobs = default_knobs();
    let wave = plan_wave(
        WaveClock {
            world: world.world_id,
            ordinal: TickIndex(turn_seq),
            now: FictionalMinutes(world.now.0),
        },
        &hierarchy,
        &opportunities,
        &graph,
        &focus_of(&world),
        &knobs,
    )?;
    let cells = wave.frozen();
    if cells.is_empty() {
        return Ok(None);
    }
    Ok(Some(WaveRecord {
        turn_seq,
        revision: world.revision,
        opened_now: world.now.0,
        knobs: RecordedKnobs::of(&knobs),
        cells,
        deferred: wave.deferred,
        report: None,
        seen_by: None,
    }))
}

/// Runs an open wave's frozen cells under the window ledger it opened in and
/// closes it with its report. False when a cell did not finish and the wave
/// stays open: its unreached members resume at the next trigger.
async fn finish(host: &TimelineHost, scale: &Scale, record: WaveRecord) -> anyhow::Result<bool> {
    let world = host.world.snapshot().await?;
    let window = Arc::new(host.window(record.revision, &world, scale.window)?);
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
    };
    host.waves.lock().await.close_wave(record.turn_seq, report)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog::timeline_id,
        play::tests::{ScriptedPort, call_event, output, text_event},
        state_layout::{prepare_admitted_state_layout, prepare_timeline_directory},
        timelines::{Shared, Timelines},
    };
    use ghostlight::{
        CommandBody, CommandId, ControllerModels, CreateWorldIntent, InferenceFault, InferenceOutput,
        InferencePurpose, Lens, LensWeights, PreparedInference, PrincipalCommandIntent,
        VerifiedPrincipalEvidence, WorldMailbox,
    };
    use std::path::PathBuf;
    use tokio::sync::{Notify, Semaphore, mpsc};
    use uuid::Uuid;

    fn models() -> ControllerModels {
        ControllerModels {
            projector: "claude-sonnet-5-5".into(),
            persona: "claude-sonnet-5-5".into(),
            interpreter: "claude-haiku-5-5".into(),
            operational_agent: "claude-haiku-5-5".into(),
            elaborator: "claude-sonnet-5-5".into(),
        }
    }

    fn principal() -> VerifiedPrincipalEvidence {
        VerifiedPrincipalEvidence::new("waves-account", Utc::now() + chrono::Duration::hours(4))
    }

    /// One timeline whose world holds a player and a `Warden` an operational
    /// agent decides for, on a state root the test can reopen.
    struct Fixture {
        _directory: tempfile::TempDir,
        root: PathBuf,
        id: String,
        scale: Scale,
    }

    impl Fixture {
        async fn new() -> Self {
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
                        detail_profile: None,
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
            drop(world);
            task.await.unwrap();
            Self {
                _directory: directory,
                root,
                id,
                scale: Scale::from_reader(|_| None),
            }
        }

        /// The timelines of one process life over `inference`, and the signal
        /// that a world owner stopped.
        fn open(&self, inference: Arc<dyn InferencePort>) -> (Timelines, mpsc::UnboundedReceiver<String>) {
            let (fatal, stopped) = mpsc::unbounded_channel();
            let timelines = Timelines::new(
                self.root.clone(),
                Shared {
                    inference,
                    models: models(),
                    play_model: "claude-sonnet-5-5".into(),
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

    async fn advance(host: &TimelineHost, minutes: u32) {
        host.world
            .submit_clock(CommandId::new(), TickMinutes::new(minutes).unwrap())
            .await
            .unwrap();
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

        run_waves(&host, &fixture.scale, 1).await;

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
        run_waves(&host, &fixture.scale, 1).await;
        run_waves(&host, &fixture.scale, 2).await;
        assert!(port.seen_requests().is_empty(), "no time passed, so nothing was due");
        advance(&host, 59).await;
        run_waves(&host, &fixture.scale, 3).await;
        assert!(port.seen_requests().is_empty(), "one minute short of the band");
        assert!(wave_of(&host, 3).await.is_none(), "an empty wave is not frozen");
        advance(&host, 1).await;
        run_waves(&host, &fixture.scale, 4).await;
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
        run_waves(&host, &fixture.scale, 1).await;
        run_waves(&host, &fixture.scale, 2).await;
        assert_eq!(port.seen_requests().len(), 1, "the Warden took its turn at 400 and is not due at 400");
        advance(&host, 60).await;
        run_waves(&host, &fixture.scale, 3).await;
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
        run_waves(&host, &fixture.scale, 1).await;
        advance(&host, 400).await;
        run_waves(&host, &fixture.scale, 1).await;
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
        run_waves(&host, &fixture.scale, 1).await;
        let open = wave_of(&host, 1).await.unwrap();
        assert!(open.report.is_none(), "a cell that did not finish leaves the wave open");
        assert_eq!(host.waves.lock().await.open_waves().len(), 1);
        // A wave left open holds the world's next one back: the open wave is
        // finished first, and a trigger that cannot finish it plans nothing.
        down.push_answer(Err(InferenceFault::retryable("the connector is still down")));
        run_waves(&host, &fixture.scale, 2).await;
        assert!(wave_of(&host, 2).await.is_none(), "no second wave while one is open");
        assert_eq!(host.waves.lock().await.open_waves().len(), 1);
        drop(host);
        drop(timelines);
        stopped.recv().await.expect("the world owner stopped with the process");

        let up = ScriptedPort::new(vec![speaks("w0", "The gate holds.")]);
        let (timelines, _stopped) = fixture.open(up.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        run_waves(&host, &fixture.scale, 2).await;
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
        let mut fixture = Fixture::new().await;
        fixture.scale.window = ghostlight::LaneTokens { wave: 0, elaboration: u64::MAX };
        let port = ScriptedPort::new(vec![speaks("w0", "Unheard.")]);
        let (timelines, _stopped) = fixture.open(port.clone());
        let host = timelines.host(&fixture.id).await.unwrap();
        advance(&host, 400).await;
        run_waves(&host, &fixture.scale, 1).await;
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
            knobs: RecordedKnobs::of(&default_knobs()),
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
        store.close_wave(1, WaveReport { nodes: Vec::new(), waiting: Vec::new(), out_of_allowance: false }).unwrap();
        assert!(store.take_unseen("first").unwrap().iter().map(|wave| wave.turn_seq).eq([1]), "an open wave is not carried");
        assert!(store.take_unseen("first").unwrap().iter().map(|wave| wave.turn_seq).eq([1]), "asking again answers the same");
        assert!(store.take_unseen("second").unwrap().is_empty(), "a taken wave is not carried twice");
        store.close_wave(2, WaveReport { nodes: Vec::new(), waiting: Vec::new(), out_of_allowance: false }).unwrap();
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
            store.close_wave(4, WaveReport { nodes: vec![moved("Guild", &["acts"])], waiting: Vec::new(), out_of_allowance: false }).unwrap();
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
        let report = WaveReport { nodes: vec![moved("Guild", &acts)], waiting: Vec::new(), out_of_allowance: false };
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
        run_waves(&host, &fixture.scale, 1).await;
        {
            let mut waves = host.waves.lock().await;
            waves.open_wave(record(2, None)).unwrap();
            let report = WaveReport {
                nodes: Vec::new(),
                waiting: vec![NodeWaiting { label: "Crown".into(), reason: Deferral::OverBound }],
                out_of_allowance: false,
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
        host.play.run(&who, Uuid::new_v4().to_string(), "I wait again.".into()).await.unwrap();
        let second = serde_json::to_string(&port.seen_requests()[3]).unwrap();
        assert!(!second.contains("Off-screen since your last turn") && !second.contains("Crown"), "{second}");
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
            let scale = fixture.scale.clone();
            tokio::spawn(async move { run_waves(&host, &scale, 1).await })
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
