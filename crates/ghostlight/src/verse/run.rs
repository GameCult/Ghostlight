//! The manual verse run: the tick driver and its record.
//!
//! One invocation advances the world tick by tick. A tick reads the world,
//! opens (or finds open) its tick document, which freezes one planned wave
//! (`plan_wave` over the derived hierarchy, with no focus), runs the frozen
//! cells through the wave runner (`run_frozen_cells`), advances the clock once
//! by the frozen span, and checkpoints. The driver owns the order of those
//! steps and nothing else: the planner chooses nodes and cells, cells decide
//! what factions do, the recording port owns spend, the kernel owns time.
//!
//! A tick is named by the world's clock-advance count, never by `now`. The
//! resume point is the open tick document (world, ordinal), written before the
//! tick's first cell and read by any later run: it froze the span, the knobs
//! and the cells (each with its node and distance) when the tick opened, so a
//! run under another span or knobs finishes the open tick as it was opened and
//! applies its own config from the next tick it opens. A tick whose cells did not all finish never
//! advances the clock, so the same ordinal, cells and command ids come back,
//! the controller-work rows pick up where they stopped, and the kernel answers
//! every re-submission with the original receipt. A run record reports a run
//! and is never read to resume one.
//!
//! A run starts only when it is invoked: nothing here waits, schedules or
//! repeats.

use super::calls::{RecordingInferencePort, WaveSpend, canonical};
use crate::cover::TickIndex;
use crate::wave::{
    Deferral, FrozenCell, Focus, GestaltKnobs, GestaltKnobsError, Refusal, RefusalReason, UnattributedCall,
    WaveClock, WaveOutcome, WaveStop, plan_wave, run_frozen_cells,
};
use crate::{
    AgencyGraph, CommandId, ControllerRunner, DecisionOpportunity, FictionalMinutes, Hierarchy, MailboxError,
    NodeAnchor, NodeId, OperatorEvent, RenderPath, SubjectId, TickMinutes, WorldId, WorldMailbox,
    WorldSnapshot,
};
use chrono::Utc;
use cultcache_rs::{CacheBackingStore, CultCacheEnvelope, OwnedRedbMessagePackBackingStore};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ops::ControlFlow, path::Path, sync::Mutex};
use thiserror::Error;

/// The run record document's schema.
pub const RUN_RECORD_SCHEMA: &str = "ghostlight.verse_run.v2";
const RUN_ROW: &str = "verse_run.v2";
/// The tick document's schema.
pub const TICK_RECORD_SCHEMA: &str = "ghostlight.verse_tick.v3";
const TICK_ROW: &str = "verse_tick.v3";
/// The schemas later ones replaced. No store holding one is read: the verse store
/// has never held a live run, so there is no migration, and a retired row is
/// refused by name.
const RETIRED_SCHEMAS: [&str; 3] = [
    "ghostlight.verse_run.v1",
    "ghostlight.verse_tick.v1",
    "ghostlight.verse_tick.v2",
];
const CLOCK_NAMESPACE: &str = "ghostlight.verse.clock";

/// Why a run could not be recorded or started. Every variant names a kind of
/// fault; none carries a value the run held.
#[derive(Debug, Error)]
pub enum VerseRunError {
    #[error("the run record store could not be read or written")]
    Store,
    #[error("the run record store holds a row that is not a canonical run record")]
    Corrupt,
    #[error("a run record's sequence is not an existing run or the next in its world")]
    OutOfSequence,
    #[error("the recording port belongs to another run")]
    PortNotThisRun,
    #[error("the run's configuration is not the one its claim recorded")]
    ConfigNotThisClaim,
    #[error("the world is not at the revision its claim was made from")]
    WorldMovedSinceClaim,
    #[error("the knobs are not valid: {0}")]
    Knobs(#[from] GestaltKnobsError),
    #[error("the run store holds a row of a retired schema (v1 run or tick); it is not migrated")]
    RetiredSchema,
    #[error(transparent)]
    Mailbox(#[from] MailboxError),
}

/// Where a run stands. `Running` is only ever the record of a run in flight,
/// or of one whose process died before it could say how it ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    Running,
    Completed,
    /// A provider call could pass the token cap, so the run ended before the
    /// open tick's clock advance.
    BudgetExhausted,
    /// The run ended without finishing its open tick. `reason` is a fixed code
    /// naming the kind of fault, never a value.
    Failed {
        reason: String,
    },
    /// The caller asked the run to end after a finished tick.
    Stopped,
}

/// A tick as the run left it. A closed tick has all its cells run and the
/// clock advanced by the tick's frozen span. The tick a run ended inside is
/// recorded too, unclosed, so what its cells committed is not lost; a later
/// run finds that tick's document open and works in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickCheckpoint {
    /// The tick's ordinal, as its tick document names it.
    pub tick: u64,
    pub closed: bool,
    pub cells: u32,
    /// Every command the tick's cells hold a receipt for, in cell order. A
    /// decline is a commit, so it is listed.
    pub committed: Vec<CommandId>,
    pub refusals: Vec<Refusal>,
    /// The calls grouped cells received that named no handle, in cell order.
    pub unattributed: Vec<UnattributedCall>,
    /// Tokens the recording port charged during the tick.
    pub tokens: u64,
}

/// The knobs as a record carries them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedKnobs {
    /// Band periods in fictional minutes, by distance.
    pub bands: Vec<u32>,
    pub depth: u8,
    pub max_node_turns: u16,
    pub cells: u16,
    pub constituent_cap: u16,
    pub urgency_slots: u16,
}

impl RecordedKnobs {
    fn of(knobs: &GestaltKnobs) -> Self {
        Self {
            bands: knobs.bands.iter().map(|band| band.minutes()).collect(),
            depth: knobs.depth,
            max_node_turns: knobs.max_node_turns,
            cells: knobs.cover.cells,
            constituent_cap: knobs.cover.constituent_cap,
            urgency_slots: knobs.cover.urgency_slots,
        }
    }
}

/// What closed a tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TickClose {
    /// The run with this sequence submitted the tick's clock advance.
    Clock { run: u64 },
    /// A later run found the world's ordinal past the tick with the document
    /// still open: its clock landed and the close was lost, or another clock
    /// writer moved time.
    World,
}

/// What a tick decided when it opened. Document `ghostlight.verse_tick.v3`,
/// keyed (world, ordinal). Written once before the tick's first cell, closed
/// once, never reopened or deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerseTick {
    pub world_id: WorldId,
    pub ordinal: u64,
    pub opened_now: u64,
    pub opened_revision: u64,
    pub span_minutes: u32,
    pub knobs: RecordedKnobs,
    pub oversubscribed: bool,
    pub cells: Vec<FrozenCell>,
    /// The nodes the plan left out, with why: not due, or past the node-turn
    /// bound. Written with the cells so a resumed tick reports what its wave
    /// left out, not what a re-plan would.
    pub deferred: Vec<(NodeId, Deferral)>,
    pub opened_by_run: u64,
    pub closed: Option<TickClose>,
}

/// One invocation of the verse runner: what it was asked, what it did.
/// Document `ghostlight.verse_run.v2`, keyed (world, run sequence).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerseRunRecord {
    pub world_id: WorldId,
    pub sequence: u64,
    pub token_cap: u64,
    pub ticks_requested: u32,
    pub tick_span_minutes: u32,
    pub knobs: RecordedKnobs,
    /// The world's revision when the run began.
    pub start_revision: u64,
    pub checkpoints: Vec<TickCheckpoint>,
    pub status: RunStatus,
}

impl VerseRunRecord {
    /// The ticks this run finished: every cell run and the clock advanced.
    pub fn ticks_closed(&self) -> usize {
        self.checkpoints.iter().filter(|c| c.closed).count()
    }
}

/// What a caller asks of one run. The token cap is not here: the recording
/// port owns it.
#[derive(Clone, Debug)]
pub struct VerseRunConfig {
    pub ticks: u32,
    pub tick_span: TickMinutes,
    pub knobs: GestaltKnobs,
}

/// What one node's turn did in a tick, as the operator reads it.
#[derive(Clone, Debug)]
pub struct NodeReport {
    /// The node's anchor's label; `-` when the world no longer names the
    /// anchor, and for acts no frozen cell claims.
    pub label: String,
    /// Hierarchy distance from the focus when the wave was planned; none for
    /// acts no frozen cell claims.
    pub distance: Option<u8>,
    /// The acts the node's members committed, from the operator log.
    pub acts: Vec<OperatorEvent>,
    pub refusals: Vec<Refusal>,
    /// Tokens charged while the node's cells ran in this invocation.
    pub spent: u64,
}

/// A node that took no turn, or not all of it, as the operator reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeferredNode {
    pub label: String,
    pub reason: Deferral,
}

/// A tick as the operator reads it, including the one a run ended inside.
#[derive(Clone, Debug)]
pub struct TickReport {
    pub checkpoint: TickCheckpoint,
    /// The tick's nodes in run order, each with its acts and refusals.
    pub nodes: Vec<NodeReport>,
    /// The labels of the subjects the checkpoint's refusals name, from the
    /// snapshot the tick opened on.
    pub labels: BTreeMap<SubjectId, String>,
    /// What this invocation's calls for the tick's cells cost, by lane and node.
    pub spend: WaveSpend,
    /// Nodes that took no turn this tick, and why: the plan left them out, or
    /// the window's allowance ran out first.
    pub deferred: Vec<DeferredNode>,
    pub spent: u64,
    pub remaining: u64,
}

impl TickReport {
    /// Every act the tick committed, grouped by node in run order.
    pub fn acts(&self) -> impl Iterator<Item = &OperatorEvent> {
        self.nodes.iter().flat_map(|node| node.acts.iter())
    }
}

impl std::fmt::Display for RunStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => f.write_str("Running"),
            Self::Completed => f.write_str("Completed"),
            Self::BudgetExhausted => f.write_str("BudgetExhausted"),
            Self::Failed { reason } => write!(f, "Failed ({reason})"),
            Self::Stopped => f.write_str("Stopped"),
        }
    }
}

/// The tick as the operator reads it: a header, then per node its label,
/// distance and spend, one line per committed act (who, which verb, how it
/// renders, what its roles are bound to, what was said or shown) and one per
/// refusal, then the spend.
impl std::fmt::Display for TickReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let checkpoint = &self.checkpoint;
        writeln!(
            f,
            "tick {} {}: {} cells, {} acts, {} refused",
            checkpoint.tick,
            if checkpoint.closed { "closed" } else { "open" },
            checkpoint.cells,
            self.acts().count(),
            checkpoint.refusals.len()
        )?;
        for node in &self.nodes {
            match node.distance {
                Some(distance) => {
                    writeln!(f, "  node {} (distance {distance}): {} tokens", node.label, node.spent)?
                }
                None => writeln!(f, "  node {}: {} tokens", node.label, node.spent)?,
            }
            for act in &node.acts {
                let path = match act.render_path {
                    Some(RenderPath::ShipAction) => "ship_action",
                    Some(RenderPath::Conversation) => "conversation",
                    None => "-",
                };
                write!(f, "    {} {} [{path}]", act.speaker_label, act.verb)?;
                for role in &act.roles {
                    write!(f, " {}={}", role.role, role.target)?;
                }
                if let Some(speech) = &act.speech {
                    write!(f, " says {:?}", speech.as_str())?;
                }
                if let Some(display) = &act.display {
                    write!(f, " shows {:?}", display.as_str())?;
                }
                writeln!(f)?;
            }
            for refusal in &node.refusals {
                let reason = match refusal.reason {
                    RefusalReason::Interrupted => "interrupted",
                    RefusalReason::WorldRejected => "world_rejected",
                    RefusalReason::OpportunityGone => "opportunity_gone",
                    RefusalReason::ScopeMoved => "scope_moved",
                    RefusalReason::ProposalUndecodable => "proposal_undecodable",
                    RefusalReason::RowDisagreesWithCell => "row_disagrees_with_cell",
                    RefusalReason::CallUnattributed => "call_unattributed",
                };
                let label = self.labels.get(&refusal.subject).map_or("-", String::as_str);
                writeln!(f, "    refused: cell {} {label} {reason}", refusal.cell)?;
            }
        }
        for call in &checkpoint.unattributed {
            writeln!(f, "  note: cell {} call names no handle: tool {:?}", call.cell, call.tool)?;
        }
        for (reason, name) in [
            (Deferral::NotDue, "not due"),
            (Deferral::OverBound, "over the node-turn bound"),
            (Deferral::Allowance, "past the allowance"),
        ] {
            let labels: Vec<&str> = self
                .deferred
                .iter()
                .filter(|node| node.reason == reason)
                .map(|node| node.label.as_str())
                .collect();
            if !labels.is_empty() {
                writeln!(f, "  deferred ({name}): {}", labels.join(", "))?;
            }
        }
        writeln!(
            f,
            "  tokens: {} this tick, {} spent, {} remaining",
            checkpoint.tokens, self.spent, self.remaining
        )
    }
}

#[derive(Clone, Debug)]
pub struct RunOutcome {
    pub record: VerseRunRecord,
}

fn row_key(world: WorldId, sequence: u64) -> String {
    format!("{}/{sequence:020}", world.key())
}

fn tick_key(world: WorldId, ordinal: u64) -> String {
    format!("{}/{ordinal:020}", world.key())
}

fn tick_row(tick: &VerseTick) -> Result<CultCacheEnvelope, VerseRunError> {
    Ok(CultCacheEnvelope {
        key: tick_key(tick.world_id, tick.ordinal),
        r#type: TICK_ROW.into(),
        payload: rmp_serde::to_vec_named(tick).map_err(|_| VerseRunError::Store)?,
        stored_at: Utc::now().to_rfc3339(),
        schema_id: Some(TICK_RECORD_SCHEMA.into()),
    })
}

fn run_row(record: &VerseRunRecord) -> Result<CultCacheEnvelope, VerseRunError> {
    Ok(CultCacheEnvelope {
        key: row_key(record.world_id, record.sequence),
        r#type: RUN_ROW.into(),
        payload: rmp_serde::to_vec_named(record).map_err(|_| VerseRunError::Store)?,
        stored_at: Utc::now().to_rfc3339(),
        schema_id: Some(RUN_RECORD_SCHEMA.into()),
    })
}

/// A run's number and cap, claimed from the run store before anything of the
/// run exists. The call ledger's run id derives from it ([`call_run_id`]), and
/// [`run_manual`] runs only the record it names. Not `Clone`: a claim runs once
/// or is abandoned.
#[derive(Debug)]
pub struct RunClaim {
    world_id: WorldId,
    sequence: u64,
    token_cap: u64,
}

impl RunClaim {
    /// The run's number, the one [`call_run_id`] names.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
}

/// Every row of the file, split by type.
struct Rows {
    runs: Vec<VerseRunRecord>,
    ticks: Vec<VerseTick>,
}

/// Run records and tick documents in one CultCache file. A run is claimed
/// when it begins and saved again each time it moves, so a row is replaced by
/// its own later state. A tick is opened once and closed once, and only by the tick
/// driver: the writers are private to this module.
///
/// ```compile_fail
/// fn wedge(store: &ghostlight::VerseRunStore, world: ghostlight::WorldId) {
///     store.close_ticks_before(world, 1).unwrap();
/// }
/// ```
pub struct VerseRunStore {
    store: Mutex<OwnedRedbMessagePackBackingStore>,
}

impl VerseRunStore {
    /// Opens the file, creating it empty when absent. Every row must be a
    /// canonical run record of this schema under its own key.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, VerseRunError> {
        let store = OwnedRedbMessagePackBackingStore::new(path.as_ref())
            .map_err(|_| VerseRunError::Store)?;
        store
            .validate_path_identity()
            .map_err(|_| VerseRunError::Store)?;
        let opened = Self {
            store: Mutex::new(store),
        };
        opened.records()?;
        Ok(opened)
    }

    fn records(&self) -> Result<Rows, VerseRunError> {
        let rows = self
            .store
            .lock()
            .map_err(|_| VerseRunError::Store)?
            .pull_all()
            .map_err(|_| VerseRunError::Store)?;
        let mut runs = Vec::new();
        let mut ticks = Vec::new();
        for row in &rows {
            match (row.r#type.as_str(), row.schema_id.as_deref()) {
                (RUN_ROW, Some(RUN_RECORD_SCHEMA)) => {
                    let record: VerseRunRecord =
                        canonical(row).map_err(|_| VerseRunError::Corrupt)?;
                    if row.key != row_key(record.world_id, record.sequence)
                        || record.sequence == 0
                    {
                        return Err(VerseRunError::Corrupt);
                    }
                    runs.push(record);
                }
                (TICK_ROW, Some(TICK_RECORD_SCHEMA)) => {
                    let tick: VerseTick = canonical(row).map_err(|_| VerseRunError::Corrupt)?;
                    if row.key != tick_key(tick.world_id, tick.ordinal) {
                        return Err(VerseRunError::Corrupt);
                    }
                    ticks.push(tick);
                }
                (_, Some(schema)) if RETIRED_SCHEMAS.contains(&schema) => {
                    return Err(VerseRunError::RetiredSchema);
                }
                _ => return Err(VerseRunError::Corrupt),
            }
        }
        runs.sort_by_key(|record| (record.world_id.key(), record.sequence));
        ticks.sort_by_key(|tick| (tick.world_id.key(), tick.ordinal));
        Ok(Rows { runs, ticks })
    }

    /// The sequence the next claim of this world takes. Sequences count from
    /// one. Private: a caller never chooses a run's number, `claim` does.
    fn next_sequence(&self, world: WorldId) -> Result<u64, VerseRunError> {
        Ok(self
            .records()?
            .runs
            .iter()
            .filter(|record| record.world_id == world)
            .map(|record| record.sequence)
            .max()
            .unwrap_or(0)
            + 1)
    }

    /// Every run of the world, in sequence.
    pub fn runs(&self, world: WorldId) -> Result<Vec<VerseRunRecord>, VerseRunError> {
        Ok(self
            .records()?
            .runs
            .into_iter()
            .filter(|record| record.world_id == world)
            .collect())
    }

    /// The tick document of (world, ordinal), when one was opened.
    pub fn tick(&self, world: WorldId, ordinal: u64) -> Result<Option<VerseTick>, VerseRunError> {
        Ok(self
            .records()?
            .ticks
            .into_iter()
            .find(|tick| tick.world_id == world && tick.ordinal == ordinal))
    }

    /// Writes a tick document that does not exist yet, open. The store's own
    /// insert-if-absent decides, so two opens of one ordinal cannot both win.
    /// Private: the tick driver is the only writer of tick rows.
    fn open_tick(&self, tick: &VerseTick) -> Result<(), VerseRunError> {
        if tick.closed.is_some() {
            return Err(VerseRunError::OutOfSequence);
        }
        let row = tick_row(tick)?;
        let inserted = self
            .store
            .lock()
            .map_err(|_| VerseRunError::Store)?
            .insert_entry_if_absent(row)
            .map_err(|_| VerseRunError::Store)?;
        if inserted {
            Ok(())
        } else {
            Err(VerseRunError::OutOfSequence)
        }
    }

    /// Closes an open tick document. Private, like every tick writer.
    fn close_tick(
        &self,
        world: WorldId,
        ordinal: u64,
        close: TickClose,
    ) -> Result<(), VerseRunError> {
        let Some(mut tick) = self.tick(world, ordinal)? else {
            return Err(VerseRunError::OutOfSequence);
        };
        if tick.closed.is_some() {
            return Err(VerseRunError::OutOfSequence);
        }
        tick.closed = Some(close);
        self.put_tick(&tick)
    }

    /// Closes, as the world's, every open tick of the world below `ordinal`.
    fn close_ticks_before(&self, world: WorldId, ordinal: u64) -> Result<(), VerseRunError> {
        for mut tick in self.records()?.ticks {
            if tick.world_id == world && tick.ordinal < ordinal && tick.closed.is_none() {
                tick.closed = Some(TickClose::World);
                self.put_tick(&tick)?;
            }
        }
        Ok(())
    }

    fn put_tick(&self, tick: &VerseTick) -> Result<(), VerseRunError> {
        let row = tick_row(tick)?;
        self.store
            .lock()
            .map_err(|_| VerseRunError::Store)?
            .push(&row)
            .map_err(|_| VerseRunError::Store)
    }

    /// Claims the next run of the snapshot's world: writes its `Running`
    /// record, with the cap and config it was claimed under, in one insert that
    /// cannot overwrite a record. The returned claim is the only way to run it;
    /// a claim that never runs stays `Running` (a process that died) or is
    /// ended by [`abandon`](Self::abandon), and its number is never issued
    /// again.
    pub fn claim(
        &self,
        snapshot: &WorldSnapshot,
        token_cap: u64,
        config: &VerseRunConfig,
    ) -> Result<RunClaim, VerseRunError> {
        config.knobs.validate()?;
        let record = VerseRunRecord {
            world_id: snapshot.world_id,
            sequence: self.next_sequence(snapshot.world_id)?,
            token_cap,
            ticks_requested: config.ticks,
            tick_span_minutes: config.tick_span.minutes(),
            knobs: RecordedKnobs::of(&config.knobs),
            start_revision: snapshot.revision,
            checkpoints: Vec::new(),
            status: RunStatus::Running,
        };
        self.insert_run(&record)?;
        Ok(RunClaim {
            world_id: record.world_id,
            sequence: record.sequence,
            token_cap,
        })
    }

    /// Writes a run record that does not exist yet. The store's own
    /// insert-if-absent decides, so two claims of one sequence cannot both win.
    fn insert_run(&self, record: &VerseRunRecord) -> Result<(), VerseRunError> {
        let inserted = self
            .store
            .lock()
            .map_err(|_| VerseRunError::Store)?
            .insert_entry_if_absent(run_row(record)?)
            .map_err(|_| VerseRunError::Store)?;
        if inserted {
            Ok(())
        } else {
            Err(VerseRunError::OutOfSequence)
        }
    }

    /// Ends a claim that never ran: its record becomes `Failed { reason }`.
    pub fn abandon(&self, claim: RunClaim, reason: &'static str) -> Result<(), VerseRunError> {
        let mut record = self.claimed(&claim)?;
        record.status = failed(reason);
        self.save(&record)
    }

    /// The record a claim names.
    fn claimed(&self, claim: &RunClaim) -> Result<VerseRunRecord, VerseRunError> {
        self.records()?
            .runs
            .into_iter()
            .find(|record| record.world_id == claim.world_id && record.sequence == claim.sequence)
            .ok_or(VerseRunError::OutOfSequence)
    }

    /// Replaces a claimed record with its later state. A sequence with no
    /// record is refused: only `claim` creates one.
    fn save(&self, record: &VerseRunRecord) -> Result<(), VerseRunError> {
        self.claimed(&RunClaim {
            world_id: record.world_id,
            sequence: record.sequence,
            token_cap: record.token_cap,
        })?;
        self.store
            .lock()
            .map_err(|_| VerseRunError::Store)?
            .push(&run_row(record)?)
            .map_err(|_| VerseRunError::Store)
    }
}

enum TickEnd {
    /// Every cell finished and the clock advanced.
    Closed,
    /// The run ends inside this tick with this status.
    Open(RunStatus),
}

/// The run status a wave's stop ends the run with.
fn status_of(stop: WaveStop) -> RunStatus {
    match stop {
        WaveStop::Budget => RunStatus::BudgetExhausted,
        WaveStop::Fault(code) => failed(code),
    }
}

fn failed(reason: &str) -> RunStatus {
    RunStatus::Failed {
        reason: reason.to_owned(),
    }
}

/// Runs `config.ticks` ticks from the world's present clock under the cap the
/// recording port was opened with. `observe` sees each tick as it ends,
/// including the one a run ends inside, and may stop the run after a finished
/// tick by breaking. `claim` is the run's number from
/// [`VerseRunStore::claim`]; the port must have been opened for it
/// ([`call_run_id`]) under the cap the claim recorded, and `config` is the one
/// the claim was made with. A claim this refuses is abandoned, so a refused
/// start binds nothing.
pub async fn run_manual(
    mailbox: &WorldMailbox,
    runner: &ControllerRunner,
    port: &RecordingInferencePort,
    store: &VerseRunStore,
    claim: RunClaim,
    config: &VerseRunConfig,
    mut observe: impl FnMut(&TickReport) -> ControlFlow<()>,
) -> Result<RunOutcome, VerseRunError> {
    let begun = match mailbox.snapshot().await {
        Ok(begun) => begun,
        Err(error) => {
            store.abandon(claim, "world_unavailable")?;
            return Err(error.into());
        }
    };
    if port.run_id() != &call_run_id(claim.sequence)
        || port.cap() != claim.token_cap
        || begun.world_id != claim.world_id
    {
        store.abandon(claim, "port_not_this_run")?;
        return Err(VerseRunError::PortNotThisRun);
    }
    let sequence = claim.sequence;
    let mut record = store.claimed(&claim)?;
    if config.knobs.validate().is_err() || !record_matches(&record, config) {
        store.abandon(claim, "config_not_this_claim")?;
        return Err(VerseRunError::ConfigNotThisClaim);
    }
    // The record names the revision the run started from, so the run starts
    // from it.
    if record.start_revision != begun.revision {
        store.abandon(claim, "world_moved_since_claim")?;
        return Err(VerseRunError::WorldMovedSinceClaim);
    }

    let mut spent_before = port.spent();
    for completed in 0..config.ticks {
        let (end, report) = run_tick(
            mailbox,
            runner,
            port,
            store,
            sequence,
            config,
            spent_before,
            || mailbox.operator_log(),
        )
        .await;
        spent_before = port.spent();
        match end {
            TickEnd::Open(status) => {
                record.status = status;
                if let Some(report) = report {
                    record.checkpoints.push(report.checkpoint.clone());
                    store.save(&record)?;
                    let _ = observe(&report);
                } else {
                    store.save(&record)?;
                }
                return Ok(RunOutcome { record });
            }
            TickEnd::Closed => {
                let report = report.expect("a closed tick has its report");
                record.checkpoints.push(report.checkpoint.clone());
                store.save(&record)?;
                if observe(&report).is_break() && completed + 1 < config.ticks {
                    record.status = RunStatus::Stopped;
                    store.save(&record)?;
                    return Ok(RunOutcome { record });
                }
            }
        }
    }
    record.status = RunStatus::Completed;
    store.save(&record)?;
    Ok(RunOutcome { record })
}

/// Whether the record a claim wrote was made under this config.
fn record_matches(record: &VerseRunRecord, config: &VerseRunConfig) -> bool {
    record.ticks_requested == config.ticks
        && record.tick_span_minutes == config.tick_span.minutes()
        && record.knobs == RecordedKnobs::of(&config.knobs)
}

/// The key a run's provider calls are recorded under: the run's sequence, so a
/// run record and its call records name each other.
pub fn call_run_id(sequence: u64) -> super::RunId {
    super::RunId::new(&format!("run-{sequence}"))
        .expect("a decimal sequence is a canonical run id")
}

/// The id of a tick's clock advance: the world and the ordinal, nothing the
/// run holds. A retry in the same tick has the same body and is answered
/// `AlreadyApplied`.
pub(crate) fn clock_command_id(world: WorldId, ordinal: u64) -> CommandId {
    CommandId::derived(CLOCK_NAMESPACE, &[&world.text(), &ordinal.to_string()])
}

/// One tick. The report is absent only when the world or the tick document
/// could not be read at all.
async fn run_tick<ReadLog, Log>(
    mailbox: &WorldMailbox,
    runner: &ControllerRunner,
    port: &RecordingInferencePort,
    store: &VerseRunStore,
    sequence: u64,
    config: &VerseRunConfig,
    spent_before: u64,
    read_log: ReadLog,
) -> (TickEnd, Option<TickReport>)
where
    ReadLog: FnOnce() -> Log,
    Log: Future<Output = Result<Vec<OperatorEvent>, MailboxError>>,
{
    let read = async {
        let snapshot = mailbox.snapshot().await?;
        let ordinal = mailbox.clock_advances().await?;
        let opportunities = mailbox.opportunities().await?;
        let graph = mailbox.agency_graph().await?;
        let hierarchy = mailbox.hierarchy().await?;
        Ok::<_, MailboxError>((snapshot, ordinal, opportunities, graph, hierarchy))
    }
    .await;
    let Ok((snapshot, ordinal, opportunities, graph, hierarchy)) = read else {
        return (TickEnd::Open(failed("world_unavailable")), None);
    };
    let world = snapshot.world_id;
    let Ok(tick) = open_or_find(
        store,
        ordinal,
        sequence,
        config,
        &snapshot,
        &opportunities,
        &graph,
        &hierarchy,
    ) else {
        return (TickEnd::Open(failed("run_store")), None);
    };
    let index = TickIndex(ordinal);
    let Some(span) = TickMinutes::new(tick.span_minutes) else {
        return (TickEnd::Open(failed("run_store")), None);
    };

    let outcome = run_frozen_cells(mailbox, runner, index, &tick.cells).await;
    let mut open = outcome.stop.map(status_of);

    // The act listing is the tick's report to the operator: a tick whose log
    // cannot be read is not closed, and the run ends there.
    let acts = match acts_since(read_log().await, snapshot.revision) {
        Some(acts) => acts,
        None => {
            open = Some(failed("operator_log_unavailable"));
            Vec::new()
        }
    };

    // So is a tick whose calls cannot be read back: its nodes' spend is the
    // report's, and the ledger and the world must agree before time moves.
    let spend = match port
        .records()
        .ok()
        .and_then(|records| WaveSpend::of(&records, world, index, &tick.cells).ok())
    {
        Some(spend) => spend,
        None => {
            open = Some(failed("call_records_unavailable"));
            WaveSpend::default()
        }
    };

    if open.is_none() {
        if mailbox
            .submit_clock(clock_command_id(world, ordinal), span)
            .await
            .is_err()
        {
            open = Some(failed("clock_refused"));
        } else if store
            .close_tick(world, ordinal, TickClose::Clock { run: sequence })
            .is_err()
        {
            open = Some(failed("run_store"));
        }
    }

    let spent = port.spent();
    let checkpoint_closed = open.is_none();
    let mut checkpoint = TickCheckpoint {
        tick: ordinal,
        closed: checkpoint_closed,
        cells: tick.cells.len() as u32,
        committed: Vec::new(),
        refusals: Vec::new(),
        unattributed: Vec::new(),
        tokens: spent.saturating_sub(spent_before),
    };
    for node in &outcome.nodes {
        checkpoint.committed.extend(node.committed.iter().copied());
        checkpoint.refusals.extend(node.refusals.iter().copied());
        checkpoint.unattributed.extend(node.unattributed.iter().cloned());
    }
    let labels = checkpoint
        .refusals
        .iter()
        .filter_map(|refusal| {
            snapshot
                .subjects
                .iter()
                .find(|subject| subject.id == refusal.subject)
                .map(|subject| (refusal.subject, subject.label.clone()))
        })
        .collect();
    let report = TickReport {
        nodes: node_reports(&tick.cells, &outcome, acts, &spend, &snapshot, &hierarchy),
        deferred: deferred_nodes(&tick, &outcome, &snapshot, &hierarchy),
        spend,
        checkpoint,
        labels,
        spent,
        remaining: port.cap().saturating_sub(spent),
    };
    (open.map_or(TickEnd::Closed, TickEnd::Open), Some(report))
}

/// The tick's nodes in the order its frozen cells first name them, each with
/// the acts its members committed and the refusals its cells ended in. A node
/// the run never reached and that committed nothing is not listed. An act no
/// frozen cell claims is kept under a node labelled `-`, never dropped.
fn node_reports(
    frozen: &[FrozenCell],
    outcome: &WaveOutcome,
    acts: Vec<OperatorEvent>,
    spend: &WaveSpend,
    snapshot: &WorldSnapshot,
    hierarchy: &Hierarchy,
) -> Vec<NodeReport> {
    let mut order: Vec<(NodeId, u8)> = Vec::new();
    let mut home: BTreeMap<SubjectId, usize> = BTreeMap::new();
    for cell in frozen {
        let at = order
            .iter()
            .position(|(node, _)| *node == cell.node)
            .unwrap_or_else(|| {
                order.push((cell.node, cell.distance));
                order.len() - 1
            });
        home.extend(cell.members.iter().map(|member| (*member, at)));
    }
    let mut reports: Vec<NodeReport> = order
        .iter()
        .map(|(node, distance)| {
            let ran = outcome.nodes.iter().find(|ran| ran.node == *node);
            NodeReport {
                label: node_label(*node, snapshot, hierarchy),
                distance: Some(*distance),
                acts: Vec::new(),
                refusals: ran.map(|ran| ran.refusals.clone()).unwrap_or_default(),
                spent: spend
                    .nodes
                    .iter()
                    .find(|spent| spent.node == *node)
                    .map_or(0, |spent| spent.charged),
            }
        })
        .collect();
    let ran: Vec<bool> = order
        .iter()
        .map(|(node, _)| outcome.nodes.iter().any(|ran| ran.node == *node))
        .collect();
    let mut unclaimed = Vec::new();
    for act in acts {
        match home.get(&act.speaker) {
            Some(&at) => reports[at].acts.push(act),
            None => unclaimed.push(act),
        }
    }
    let mut kept: Vec<NodeReport> = reports
        .into_iter()
        .zip(ran)
        .filter(|(report, ran)| *ran || !report.acts.is_empty())
        .map(|(report, _)| report)
        .collect();
    if !unclaimed.is_empty() {
        kept.push(NodeReport {
            label: "-".into(),
            distance: None,
            acts: unclaimed,
            refusals: Vec::new(),
            spent: 0,
        });
    }
    kept
}

/// The nodes of the tick that took no turn: the plan's deferrals, frozen with
/// the tick, and, when the run stopped on its allowance, the nodes it never
/// reached and the one it stopped inside. A fault stop defers nothing.
fn deferred_nodes(
    tick: &VerseTick,
    outcome: &WaveOutcome,
    snapshot: &WorldSnapshot,
    hierarchy: &Hierarchy,
) -> Vec<DeferredNode> {
    let mut deferred: Vec<(NodeId, Deferral)> = tick.deferred.clone();
    if outcome.stop == Some(WaveStop::Budget) {
        let entered: Vec<NodeId> = outcome.nodes.iter().map(|node| node.node).collect();
        let stopped_in = entered.last().copied();
        let mut seen: Vec<NodeId> = Vec::new();
        for cell in &tick.cells {
            if seen.contains(&cell.node) {
                continue;
            }
            seen.push(cell.node);
            if !entered.contains(&cell.node) || Some(cell.node) == stopped_in {
                deferred.push((cell.node, Deferral::Allowance));
            }
        }
    }
    deferred
        .into_iter()
        .map(|(node, reason)| DeferredNode {
            label: node_label(node, snapshot, hierarchy),
            reason,
        })
        .collect()
}

/// What the operator calls a node: its anchor's label in the snapshot, `world`
/// for the root, `-` for an anchor the world no longer holds.
fn node_label(node: NodeId, snapshot: &WorldSnapshot, hierarchy: &Hierarchy) -> String {
    let subject = |id: SubjectId| {
        snapshot
            .subjects
            .iter()
            .find(|subject| subject.id == id)
            .map(|subject| subject.label.clone())
    };
    match hierarchy.nodes.get(&node).map(|node| node.anchor) {
        Some(NodeAnchor::World) => Some("world".to_owned()),
        Some(NodeAnchor::Institution(id) | NodeAnchor::Subject(id)) => subject(id),
        Some(NodeAnchor::Place(entity)) => snapshot
            .places
            .iter()
            .find(|place| place.id == entity)
            .map(|place| place.label.clone()),
        None => None,
    }
    .unwrap_or_else(|| "-".to_owned())
}

/// The acts a tick committed: the operator log's events past the tick's
/// opening revision. A log that cannot be read is `None`, never an empty tick.
fn acts_since(
    log: Result<Vec<OperatorEvent>, MailboxError>,
    since: u64,
) -> Option<Vec<OperatorEvent>> {
    log.ok().map(|log| {
        log.into_iter()
            .filter(|event| event.revision > since)
            .collect()
    })
}

/// The tick document for `ordinal`: the open one a run left, or a new one
/// frozen from a wave planned now over the derived hierarchy with no focus. An
/// open tick the world has moved past is closed as the world's first. A
/// document already closed at the world's current ordinal is a store that
/// disagrees with the world.
#[allow(clippy::too_many_arguments)]
fn open_or_find(
    store: &VerseRunStore,
    ordinal: u64,
    sequence: u64,
    config: &VerseRunConfig,
    snapshot: &WorldSnapshot,
    opportunities: &[DecisionOpportunity],
    graph: &AgencyGraph,
    hierarchy: &Hierarchy,
) -> Result<VerseTick, VerseRunError> {
    let world = snapshot.world_id;
    store.close_ticks_before(world, ordinal)?;
    if let Some(tick) = store.tick(world, ordinal)? {
        return if tick.closed.is_none() {
            Ok(tick)
        } else {
            Err(VerseRunError::OutOfSequence)
        };
    }
    let wave = plan_wave(
        WaveClock {
            world,
            ordinal: TickIndex(ordinal),
            now: FictionalMinutes(snapshot.now.0),
        },
        hierarchy,
        opportunities,
        graph,
        &Focus::default(),
        &config.knobs,
    )?;
    let tick = VerseTick {
        world_id: world,
        ordinal,
        opened_now: snapshot.now.0,
        opened_revision: snapshot.revision,
        span_minutes: config.tick_span.minutes(),
        knobs: RecordedKnobs::of(&config.knobs),
        oversubscribed: wave.turns.iter().any(|turn| turn.oversubscribed),
        cells: wave.frozen(),
        deferred: wave.deferred,
        opened_by_run: sequence,
        closed: None,
    };
    store.open_tick(&tick)?;
    Ok(tick)
}

#[cfg(test)]
mod tests;
