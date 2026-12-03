//! The wave: one pure planner that says which nodes of the hierarchy take a
//! turn now and how each node's voices partition into cells, and the one runner
//! that carries a frozen plan through the controller organ.
//!
//! This organ owns the plan and the order its cells run in, and nothing else.
//! [`plan_wave`] is pure over its
//! arguments: no clock read, no entropy, no mailbox, no filesystem, no store.
//! Due-ness is derived from the kernel's `last_opportunity_at` (carried in the
//! hierarchy as `last_attended`), so there is no schedule to keep in step with
//! the world. A [`Wave`] is derived and disposable like a cover, and it never
//! enters world state: the kernel learns a wave happened only through ordinary
//! one-opportunity submissions.
//!
//! The focus opens the hierarchy: from each focused place's governing node up
//! `depth` nodes. An open node speaks in detail for its own anchor, its loose
//! subjects and the anchors of its closed institution children. A closed
//! institution speaks only through its anchor; a closed place or the root
//! speaks for its populations and for its closed institution children, and the
//! persons under it are silent and accrue attention debt in the kernel.
//!
//! A node is due when its band's period has passed since its most neglected
//! voice was last attended; a voice never attended makes it due. Periods are
//! fictional minutes by distance from the focus, the last band covering the
//! rest. `max_node_turns` bounds how many due nodes run, nearest first; the
//! rest are reported, never dropped. Inside a node [`derive_cover`] partitions
//! the voices with the wave ordinal as its tick, so its rotation guarantee and
//! its oversubscription signal hold per node.
//!
//! A driver freezes [`Wave::frozen`] in its own document before the first
//! inference and hands the frozen cells to [`run_frozen_cells`], which binds
//! each to what the world holds now, runs it, and folds the outcome into its
//! node. The runner never advances the clock and never chooses a cell: time
//! and the document are the driver's.

use super::{
    AgencyGraph, Cell, CellId, CommandId, Constituent, CoverBudget, CoverBudgetError,
    DecisionOpportunity, EntityId, FictionalMinutes, KernelError, SubjectId, SubmitReceipt,
    TickIndex, TickMinutes, WorldId, WorldMailbox, derive_cover,
    controllers::{
        CellRun, ConstituentRefusalReason, ControllerError, ControllerPendingReason,
        ControllerRunner, InferenceFaultClass, NarrativeRun, OperationalRun,
        SubmissionDisposition,
    },
    hierarchy::{Hierarchy, Node, NodeAnchor, NodeId},
    verse::WaveSpend,
    MailboxError, OperatorEvent, RenderPath, WorldSnapshot,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// The standing knobs: how often each distance band runs, how far the focus
/// opens, how many node turns one wave may spend, and the per-node cover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GestaltKnobs {
    /// Period in fictional minutes. Index is hierarchy distance from the
    /// focus; the last band is the rest.
    pub bands: Vec<TickMinutes>,
    /// How many nodes along each focus path are open.
    pub depth: u8,
    /// N: node turns per wave.
    pub max_node_turns: u16,
    /// The cover budget each node's voices partition under.
    pub cover: CoverBudget,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GestaltKnobsError {
    #[error("a wave needs at least one rate band")]
    NoBands,
    #[error("a wave must allow at least one node turn")]
    NoNodeTurns,
    #[error(transparent)]
    Cover(#[from] CoverBudgetError),
}

impl GestaltKnobs {
    pub fn validate(&self) -> Result<(), GestaltKnobsError> {
        if self.bands.is_empty() {
            return Err(GestaltKnobsError::NoBands);
        }
        if self.max_node_turns < 1 {
            return Err(GestaltKnobsError::NoNodeTurns);
        }
        self.cover.validated()?;
        Ok(())
    }

    fn period(&self, distance: u8) -> u32 {
        let band = usize::from(distance).min(self.bands.len() - 1);
        self.bands[band].minutes()
    }
}

/// Where attention is. Both empty is the verse shape: no focus, the whole
/// tree planned from its root at the rest rate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Focus {
    pub places: Vec<EntityId>,
    pub nodes: Vec<NodeId>,
}

/// The wave's identity inputs: the world, the ordinal that rotates each node's
/// cover, and the fictional time due-ness is measured at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaveClock {
    pub world: WorldId,
    pub ordinal: TickIndex,
    pub now: FictionalMinutes,
}

/// One node's turn: its voices partitioned into cells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeTurn {
    pub node: NodeId,
    /// Hierarchy distance from the focus; with no focus, the rest band's index.
    pub distance: u8,
    pub open: bool,
    pub cells: Vec<Cell>,
    /// The cover's signal that the cap yielded inside this node.
    pub oversubscribed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Deferral {
    /// Its band's period has not passed since its most neglected voice.
    NotDue,
    /// Due, but the wave's node-turn bound ran out first.
    OverBound,
    /// Planned, but a call could pass the window's allowance before the node
    /// finished. The planner never returns this; a run that stops on budget
    /// does.
    Allowance,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wave {
    pub world: WorldId,
    pub ordinal: TickIndex,
    pub knobs: GestaltKnobs,
    /// Nearest to the focus first.
    pub turns: Vec<NodeTurn>,
    pub deferred: Vec<(NodeId, Deferral)>,
    /// Active voices that take no turn because their node is closed, by node.
    pub silent: Vec<(NodeId, Vec<SubjectId>)>,
}

/// Every node an open path or the verse shape opens, and every node's distance
/// from the focus.
fn open_and_distance(
    hierarchy: &Hierarchy,
    focus: &Focus,
    knobs: &GestaltKnobs,
) -> (BTreeSet<NodeId>, BTreeMap<NodeId, u8>) {
    let depth = usize::from(knobs.depth);
    let rest = u8::try_from(knobs.bands.len() - 1).unwrap_or(u8::MAX);
    let mut paths: Vec<Vec<NodeId>> = focus
        .places
        .iter()
        .map(|place| hierarchy.focus_path(*place))
        .collect();
    for node in &focus.nodes {
        let mut path = Vec::new();
        let mut current = hierarchy.nodes.contains_key(node).then_some(*node);
        while let Some(id) = current {
            path.push(id);
            current = hierarchy.nodes.get(&id).and_then(|record| record.parent);
        }
        paths.push(path);
    }
    paths.retain(|path| !path.is_empty());

    if paths.is_empty() {
        // The verse shape: from the root down `depth` levels, all at the rest
        // rate.
        let mut open = BTreeSet::new();
        let mut queue = VecDeque::from([(hierarchy.root(), 0usize)]);
        while let Some((id, level)) = queue.pop_front() {
            if level >= depth {
                continue;
            }
            open.insert(id);
            if let Some(node) = hierarchy.nodes.get(&id) {
                queue.extend(node.children.iter().map(|child| (*child, level + 1)));
            }
        }
        return (open, hierarchy.nodes.keys().map(|id| (*id, rest)).collect());
    }

    let open = paths
        .iter()
        .flat_map(|path| path.iter().take(depth).copied())
        .collect();
    let mut distance: BTreeMap<NodeId, u8> = BTreeMap::new();
    let mut queue = VecDeque::new();
    for path in &paths {
        if distance.insert(path[0], 0).is_none() {
            queue.push_back(path[0]);
        }
    }
    while let Some(id) = queue.pop_front() {
        let here = distance[&id];
        let node = &hierarchy.nodes[&id];
        for next in node.parent.iter().chain(node.children.iter()) {
            if !distance.contains_key(next) {
                distance.insert(*next, here.saturating_add(1));
                queue.push_back(*next);
            }
        }
    }
    (open, distance)
}

/// A closed institution child whose parent speaks for it: its anchor is one of
/// the parent's voices and it takes no turn of its own.
fn folded(hierarchy: &Hierarchy, open: &BTreeSet<NodeId>, node: &Node) -> bool {
    matches!(node.anchor, NodeAnchor::Institution(_))
        && !open.contains(&node.id)
        && node
            .parent
            .and_then(|parent| hierarchy.nodes.get(&parent))
            .is_some_and(|parent| {
                open.contains(&parent.id)
                    || !matches!(parent.anchor, NodeAnchor::Institution(_))
            })
}

/// The wave: pure over its arguments. `opportunities` arrives in the kernel's
/// attention order and is never re-sorted; `graph` is the whole agency graph,
/// restricted here to each node's voices. `forced` names nodes a driver wants
/// turned now: each is opened like a focus node, is due whatever its band, and
/// runs before every node that is not forced.
pub fn plan_wave(
    clock: WaveClock,
    hierarchy: &Hierarchy,
    opportunities: &[DecisionOpportunity],
    graph: &AgencyGraph,
    focus: &Focus,
    forced: &[NodeId],
    knobs: &GestaltKnobs,
) -> Result<Wave, GestaltKnobsError> {
    knobs.validate()?;
    let mut attended = focus.clone();
    attended.nodes.extend(forced.iter().copied());
    let (open, distance) = open_and_distance(hierarchy, &attended, knobs);
    let active: BTreeSet<SubjectId> = opportunities
        .iter()
        .filter(|opportunity| opportunity.controller_mode != super::ControllerMode::Human)
        .map(|opportunity| opportunity.scope.subject_id)
        .collect();

    // Each node that takes a turn, with the voices it speaks for.
    let mut silent: Vec<(NodeId, Vec<SubjectId>)> = Vec::new();
    let mut units: Vec<(NodeId, u8, BTreeSet<SubjectId>)> = Vec::new();
    for node in hierarchy.nodes.values() {
        if folded(hierarchy, &open, node) {
            let quiet: Vec<SubjectId> = node
                .loose
                .iter()
                .copied()
                .filter(|voice| active.contains(voice))
                .collect();
            if !quiet.is_empty() {
                silent.push((node.id, quiet));
            }
            continue;
        }
        let is_open = open.contains(&node.id);
        let closed_institution = !is_open && matches!(node.anchor, NodeAnchor::Institution(_));
        let mut voices: BTreeSet<SubjectId> = node.voice.into_iter().collect();
        let mut quiet: Vec<SubjectId> = Vec::new();
        for loose in &node.loose {
            if !closed_institution && (is_open || hierarchy.populations.contains(loose)) {
                voices.insert(*loose);
            } else {
                quiet.push(*loose);
            }
        }
        if !closed_institution {
            for child in &node.children {
                let child = &hierarchy.nodes[child];
                if folded(hierarchy, &open, child) {
                    voices.extend(child.voice);
                }
            }
        }
        voices.retain(|voice| active.contains(voice));
        quiet.retain(|voice| active.contains(voice));
        if !quiet.is_empty() {
            silent.push((node.id, quiet));
        }
        if !voices.is_empty() {
            let at = distance.get(&node.id).copied().unwrap_or(u8::MAX);
            units.push((node.id, at, voices));
        }
    }

    // Due-ness: the most neglected voice against the band's period. `None`
    // sorts first, so a never-attended voice is both due and most neglected.
    let mut due: Vec<(bool, u8, Option<FictionalMinutes>, NodeId)> = Vec::new();
    let mut deferred: Vec<(NodeId, Deferral)> = Vec::new();
    for (id, at, voices) in &units {
        let oldest = if voices.iter().all(|voice| hierarchy.last_attended.contains_key(voice)) {
            voices
                .iter()
                .filter_map(|voice| hierarchy.last_attended.get(voice).copied())
                .min()
        } else {
            None
        };
        let forced_now = forced.contains(id);
        let is_due = forced_now
            || match oldest {
                None => true,
                Some(stamp) => clock.now.since(stamp) >= u64::from(knobs.period(*at)),
            };
        if is_due {
            due.push((!forced_now, *at, oldest, *id));
        } else {
            deferred.push((*id, Deferral::NotDue));
        }
    }
    due.sort();
    let bound = usize::from(knobs.max_node_turns);
    for (_, _, _, id) in due.iter().skip(bound) {
        deferred.push((*id, Deferral::OverBound));
    }

    let mut turns = Vec::new();
    for (_, at, _, id) in due.into_iter().take(bound) {
        let voices = &units
            .iter()
            .find(|(unit, _, _)| *unit == id)
            .expect("a due node came from the units")
            .2;
        let own: Vec<DecisionOpportunity> = opportunities
            .iter()
            .filter(|opportunity| voices.contains(&opportunity.scope.subject_id))
            .cloned()
            .collect();
        let cover = derive_cover(
            clock.world,
            clock.ordinal,
            &own,
            &graph.restricted(voices),
            knobs.cover,
        );
        turns.push(NodeTurn {
            node: id,
            distance: at,
            open: open.contains(&id),
            cells: cover.cells,
            oversubscribed: cover.oversubscribed,
        });
    }

    Ok(Wave {
        world: clock.world,
        ordinal: clock.ordinal,
        knobs: knobs.clone(),
        turns,
        deferred,
        silent,
    })
}

/// Why a cell committed nothing and the run went on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefusalReason {
    /// A narrative turn the world moved under and could not lower again.
    Interrupted,
    /// The world refused the cell's submission.
    WorldRejected,
    /// The cell's subject no longer holds an opportunity.
    OpportunityGone,
    /// The cell's work was bound to a scope that has since moved. Work still
    /// reasoning is refused by the operational lane's world check before each
    /// inference round. Work whose submission body
    /// was persisted but never sent is submitted and refused by the world with
    /// `ScopeChanged`. Narrative work is never refused for a moved scope at
    /// resume: the kernel refuses it at submit and the same prose is
    /// re-lowered once, and only a second move ends it overtaken. A cell whose
    /// command already committed does not end this way: the controller answers it with its receipt whatever the scope
    /// has done since.
    ScopeMoved,
    /// A grouped member's own tool call could not be decoded and it proposed
    /// nothing else. No turn was submitted for it.
    ProposalUndecodable,
    /// A resumed cell's persisted row did not hold this member. No turn was
    /// submitted for it.
    RowDisagreesWithCell,
    /// A tool call in the member's cell named no handle and the member
    /// finished with no choice of its own, so no turn was submitted for it.
    CallUnattributed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// The cell's position in the wave's frozen cells.
    pub cell: u32,
    /// The frozen member that committed nothing. Every member of a closed
    /// tick's cells is in `committed` or here, once.
    pub subject: SubjectId,
    pub reason: RefusalReason,
}

/// A tool call in a grouped cell that named no handle in it. The name is the
/// call's own, capped; its arguments are never kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnattributedCall {
    /// The cell's position in the wave's frozen cells.
    pub cell: u32,
    pub tool: String,
}


/// A cell as the driver's document froze it: the partition's identity, its
/// members and the node turn it belongs to, decided once when the wave was
/// planned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenCell {
    pub id: CellId,
    /// True for a `Cell::Group`, even one a refresh has left a single member.
    pub group: bool,
    pub members: Vec<SubjectId>,
    /// The node whose turn this cell is part of.
    pub node: NodeId,
    /// That node's hierarchy distance from the focus when it was planned.
    pub distance: u8,
}

impl FrozenCell {
    /// The command ids this cell submits under in wave `tick`: the group's one,
    /// or one per constituent of a singleton, as `run_cell` derives them.
    pub fn command_ids(&self, world: WorldId, tick: TickIndex) -> Vec<CommandId> {
        if self.group {
            vec![CommandId::for_cell(world, self.id, tick)]
        } else {
            self.members
                .iter()
                .map(|member| CommandId::for_cell_constituent(world, self.id, *member, tick))
                .collect()
        }
    }

    pub(crate) fn of(cell: &Cell, node: NodeId, distance: u8) -> Self {
        let (id, group) = match cell {
            Cell::Singleton { id, .. } => (*id, false),
            Cell::Group { id, .. } => (*id, true),
        };
        Self {
            id,
            group,
            members: cell.members().iter().map(|member| member.subject).collect(),
            node,
            distance,
        }
    }
}

impl Wave {
    /// The wave's cells in run order, nearest node first, each carrying its
    /// node: what a driver writes down before the first inference.
    pub fn frozen(&self) -> Vec<FrozenCell> {
        self.turns
            .iter()
            .flat_map(|turn| {
                turn.cells
                    .iter()
                    .map(move |cell| FrozenCell::of(cell, turn.node, turn.distance))
            })
            .collect()
    }
}

/// How an error ends a cell.
pub(crate) enum CellEnd {
    Budget,
    Fatal(&'static str),
    Refused(RefusalReason),
}

pub(crate) fn classify(error: &ControllerError) -> CellEnd {
    match error {
        ControllerError::Inference { source, .. }
            if source.class() == InferenceFaultClass::BudgetExhausted =>
        {
            CellEnd::Budget
        }
        _ if error.requires_quarantine() => CellEnd::Fatal("controller_quarantined"),
        ControllerError::World(KernelError::ScopeChanged { .. }) => {
            CellEnd::Refused(RefusalReason::ScopeMoved)
        }
        ControllerError::World(_) => CellEnd::Refused(RefusalReason::WorldRejected),
        ControllerError::NoOpportunity { .. }
        | ControllerError::AmbiguousOpportunity
        | ControllerError::OpportunityMismatch => CellEnd::Refused(RefusalReason::OpportunityGone),
        ControllerError::ScopeMoved => CellEnd::Refused(RefusalReason::ScopeMoved),
        _ => CellEnd::Fatal("controller_error"),
    }
}

pub(crate) fn pending_code(reason: ControllerPendingReason) -> &'static str {
    match reason {
        ControllerPendingReason::InferenceRetryable => "inference_retryable",
        ControllerPendingReason::InferenceRecoveryRequired => "inference_recovery_required",
        ControllerPendingReason::WorldUnavailable => "world_unavailable",
        ControllerPendingReason::WorldOutcomeUnknown => "world_outcome_unknown",
        ControllerPendingReason::StoreReopenRequired => "store_reopen_required",
    }
}

fn command_of(submission: &SubmissionDisposition) -> CommandId {
    match submission {
        SubmissionDisposition::NoProposal(receipt) | SubmissionDisposition::Completed(receipt) => {
            match receipt {
                SubmitReceipt::Applied(commit) | SubmitReceipt::AlreadyApplied(commit) => {
                    commit.command_id
                }
            }
        }
        SubmissionDisposition::PreviouslyConfirmed(commit) => commit.command_id,
    }
}

/// Folds one cell's outcome into its node. Returns what ends the wave, when the cell did not finish. A pending cell's unreached members are
/// not refusals: the tick stays open and they resume.
pub(crate) fn absorb(
    result: Result<CellRun, ControllerError>,
    cell: &Cell,
    position: u32,
    committed: &mut Vec<CommandId>,
    refusals: &mut Vec<Refusal>,
    unattributed: &mut Vec<UnattributedCall>,
) -> Option<WaveStop> {
    match result {
        Ok(run) => {
            absorb_run(run, cell, position, committed, refusals, unattributed).map(WaveStop::Fault)
        }
        Err(error) => match classify(&error) {
            CellEnd::Budget => Some(WaveStop::Budget),
            CellEnd::Fatal(code) => Some(WaveStop::Fault(code)),
            CellEnd::Refused(reason) => {
                refusals.extend(refuse_all(cell, position, reason));
                None
            }
        },
    }
}

/// A finished cell's commits and refusals; the code of the pending state when
/// it did not finish.
fn absorb_run(
    run: CellRun,
    cell: &Cell,
    position: u32,
    committed: &mut Vec<CommandId>,
    refusals: &mut Vec<Refusal>,
    unattributed: &mut Vec<UnattributedCall>,
) -> Option<&'static str> {
    match run {
        CellRun::Narrative(NarrativeRun::Completed(decision)) => {
            committed.push(command_of(decision.submission()));
            None
        }
        CellRun::Narrative(NarrativeRun::Pending(pending)) => Some(pending_code(pending.reason())),
        CellRun::Narrative(NarrativeRun::Interrupted(_)) => {
            refusals.extend(refuse_all(cell, position, RefusalReason::Interrupted));
            None
        }
        CellRun::Operational(OperationalRun::Completed(decision)) => {
            committed.push(command_of(decision.submission()));
            None
        }
        CellRun::Operational(OperationalRun::Pending(pending)) => {
            Some(pending_code(pending.reason()))
        }
        CellRun::Grouped(run) => {
            // The controller owns who is in the cell and says, for each
            // member, committed or refused. The driver copies. A finished
            // cell whose lists miss a member, or name one it lacks, is a
            // broken invariant and ends the run, not a relabel.
            unattributed.extend(run.unattributed.iter().map(|tool| UnattributedCall {
                cell: position,
                tool: tool.clone(),
            }));
            for entry in &run.submissions {
                committed.push(command_of(&entry.submission));
            }
            for refused in &run.refused {
                refusals.push(Refusal {
                    cell: position,
                    subject: refused.subject,
                    reason: match refused.reason {
                        ConstituentRefusalReason::LeftBeforeSelection => {
                            RefusalReason::OpportunityGone
                        }
                        ConstituentRefusalReason::ScopeChanged => RefusalReason::ScopeMoved,
                        ConstituentRefusalReason::WorldRefused => RefusalReason::WorldRejected,
                        ConstituentRefusalReason::ProposalUndecodable => {
                            RefusalReason::ProposalUndecodable
                        }
                        ConstituentRefusalReason::RowDisagreesWithCell => {
                            RefusalReason::RowDisagreesWithCell
                        }
                        ConstituentRefusalReason::CallUnattributed => {
                            RefusalReason::CallUnattributed
                        }
                    },
                });
            }
            if run.pending.is_none() {
                let listed: Vec<SubjectId> = run
                    .submissions
                    .iter()
                    .map(|entry| entry.subject)
                    .chain(run.refused.iter().map(|refused| refused.subject))
                    .collect();
                let members = cell.members();
                let exact = listed.len() == members.len()
                    && members.iter().all(|member| listed.contains(&member.subject));
                if !exact {
                    return Some("cell_membership");
                }
            }
            run.pending.map(pending_code)
        }
    }
}

/// One refusal per member of the cell.
fn refuse_all(cell: &Cell, position: u32, reason: RefusalReason) -> impl Iterator<Item = Refusal> {
    cell.members().iter().map(move |member| Refusal {
        cell: position,
        subject: member.subject,
        reason,
    })
}

/// The frozen cell with each member bound to the opportunity the world holds
/// for that subject now, and the frozen members that hold none. The partition
/// is fixed when the tick opens; an opportunity is the world's current binding
/// for a subject, and an earlier cell's act can move it (a word spoken in a
/// shared room changes what its listeners know). A subject that no longer holds
/// an opportunity leaves the cell, and an empty cell is gone.
pub(crate) fn refreshed(
    frozen: &FrozenCell,
    tick: TickIndex,
    fresh: &[DecisionOpportunity],
) -> (Option<Cell>, Vec<SubjectId>) {
    let mut gone = Vec::new();
    let mut members: Vec<Constituent> = Vec::new();
    for subject in &frozen.members {
        match fresh
            .iter()
            .find(|opportunity| opportunity.scope.subject_id == *subject)
        {
            Some(opportunity) => members.push(Constituent {
                subject: *subject,
                opportunity: opportunity.clone(),
            }),
            None => gone.push(*subject),
        }
    }
    let cell = if frozen.group {
        (!members.is_empty()).then(|| Cell::Group {
            id: frozen.id,
            tick,
            members,
        })
    } else {
        members.into_iter().next().map(|member| Cell::Singleton {
            id: frozen.id,
            tick,
            member,
        })
    };
    (cell, gone)
}


/// Why a wave ended before its last cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaveStop {
    /// A provider call could pass the allowance the port holds.
    Budget,
    /// A fixed code naming the kind of fault, never a value.
    Fault(&'static str),
}

/// What one node's cells did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeOutcome {
    pub node: NodeId,
    pub distance: u8,
    /// Every command the node's cells hold a receipt for, in cell order. A
    /// decline is a commit, so it is listed.
    pub committed: Vec<CommandId>,
    pub refusals: Vec<Refusal>,
    pub unattributed: Vec<UnattributedCall>,
}

/// A wave as it ran: per node, in the order the nodes first appear in the
/// frozen cells. `stop` says why it did not reach the end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaveOutcome {
    pub nodes: Vec<NodeOutcome>,
    pub stop: Option<WaveStop>,
}

/// Runs frozen cells in order, each bound to what the world holds for its
/// members now, through the controller organ. This owns order and the fold of
/// each cell's outcome into its node, and nothing else: the cells decide, the
/// kernel admits, and the driver owns time. A cell that did not finish ends
/// the wave with the stop that names why; its unreached members are not
/// refusals. What a node's calls cost is the ledger's to say, joined through
/// [`FrozenCell::command_ids`].
pub async fn run_frozen_cells(
    mailbox: &WorldMailbox,
    runner: &ControllerRunner,
    ordinal: TickIndex,
    frozen: &[FrozenCell],
) -> WaveOutcome {
    let mut nodes: Vec<NodeOutcome> = Vec::new();
    let mut stop = None;
    for (position, frozen) in frozen.iter().enumerate() {
        let position = position as u32;
        let slot = match nodes.iter().position(|node| node.node == frozen.node) {
            Some(slot) => slot,
            None => {
                nodes.push(NodeOutcome {
                    node: frozen.node,
                    distance: frozen.distance,
                    committed: Vec::new(),
                    refusals: Vec::new(),
                    unattributed: Vec::new(),
                });
                nodes.len() - 1
            }
        };
        let node = &mut nodes[slot];
        let fresh = match mailbox.opportunities().await {
            Ok(fresh) => fresh,
            Err(_) => {
                stop = Some(WaveStop::Fault("world_unavailable"));
                break;
            }
        };
        let (cell, gone) = refreshed(frozen, ordinal, &fresh);
        node.refusals.extend(gone.iter().map(|&subject| Refusal {
            cell: position,
            subject,
            reason: RefusalReason::OpportunityGone,
        }));
        let Some(cell) = cell else {
            continue;
        };
        let result = runner.run_cell(&cell).await;
        let ended = absorb(
            result,
            &cell,
            position,
            &mut node.committed,
            &mut node.refusals,
            &mut node.unattributed,
        );
        if ended.is_some() {
            stop = ended;
            break;
        }
    }
    WaveOutcome { nodes, stop }
}

// What a wave did, as a reader sees it.

/// What one node's turn did in a wave, as the operator or the table reads it.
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

/// The tick's nodes in the order its frozen cells first name them, each with
/// the acts its members committed and the refusals its cells ended in. A node
/// the run never reached and that committed nothing is not listed. An act no
/// frozen cell claims is kept under a node labelled `-`, never dropped.
pub fn node_reports(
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

/// The nodes of a wave that took no turn, or not all of it: the plan's
/// deferrals, frozen with the wave, and, when the run stopped on its allowance,
/// the nodes it never reached and the one it stopped inside. A fault stop
/// defers nothing.
pub fn deferred_nodes(
    planned: &[(NodeId, Deferral)],
    frozen: &[FrozenCell],
    outcome: &WaveOutcome,
    snapshot: &WorldSnapshot,
    hierarchy: &Hierarchy,
) -> Vec<DeferredNode> {
    let mut deferred: Vec<(NodeId, Deferral)> = planned.to_vec();
    if outcome.stop == Some(WaveStop::Budget) {
        let entered: Vec<NodeId> = outcome.nodes.iter().map(|node| node.node).collect();
        let stopped_in = entered.last().copied();
        let mut seen: Vec<NodeId> = Vec::new();
        for cell in frozen {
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
pub fn node_label(node: NodeId, snapshot: &WorldSnapshot, hierarchy: &Hierarchy) -> String {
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
pub fn acts_since(
    log: Result<Vec<OperatorEvent>, MailboxError>,
    since: u64,
) -> Option<Vec<OperatorEvent>> {
    log.ok().map(|log| {
        log.into_iter()
            .filter(|event| event.revision > since)
            .collect()
    })
}

/// One committed act as a line of prose for a reader: who, which verb, how it
/// renders, what its roles are bound to, what was said or shown.
pub fn act_line(act: &OperatorEvent) -> String {
    let path = match act.render_path {
        Some(RenderPath::ShipAction) => "ship_action",
        Some(RenderPath::Conversation) => "conversation",
        None => "-",
    };
    let mut line = format!("{} {} [{path}]", act.speaker_label, act.verb);
    for role in &act.roles {
        line.push_str(&format!(" {}={}", role.role, role.target));
    }
    if let Some(speech) = &act.speech {
        line.push_str(&format!(" says {:?}", speech.as_str()));
    }
    if let Some(display) = &act.display {
        line.push_str(&format!(" shows {:?}", display.as_str()));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hierarchy::{derive_hierarchy, tests::Fixture};
    use crate::patch::AuthorityTarget;
    use crate::{ControllerMode, DecisionScope, ScopeDigest, SubjectKind, WorldState};
    use uuid::Uuid;

    fn opportunities(state: &WorldState) -> Vec<DecisionOpportunity> {
        state
            .controller_assignments
            .iter()
            .filter_map(|(scope, controller)| {
                let mode = controller.mode().filter(|mode| *mode != ControllerMode::Human)?;
                Some(DecisionOpportunity {
                    world_id: state.world_id,
                    revision: 1,
                    scope_digest: ScopeDigest::fixture(&format!("{:?}", scope.subject_id)),
                    scope: DecisionScope {
                        subject_id: scope.subject_id,
                    },
                    controller_id: serde_json::from_value(serde_json::json!(
                        Uuid::from_u128(1).to_string()
                    ))
                    .expect("a controller id parses from its canonical uuid"),
                    controller_mode: mode,
                    affordance_ids: Vec::new(),
                })
            })
            .collect()
    }

    fn minutes(values: &[u32]) -> Vec<TickMinutes> {
        values.iter().map(|v| TickMinutes::new(*v).unwrap()).collect()
    }

    fn knobs(bands: &[u32], depth: u8, max_node_turns: u16) -> GestaltKnobs {
        GestaltKnobs {
            bands: minutes(bands),
            depth,
            max_node_turns,
            cover: CoverBudget {
                cells: 8,
                constituent_cap: 8,
                urgency_slots: 2,
            },
        }
    }

    fn plan(
        f: &Fixture,
        hierarchy: &Hierarchy,
        focus: &Focus,
        knobs: &GestaltKnobs,
        now: u64,
    ) -> Wave {
        let world = f.state.world_id;
        plan_wave(
            WaveClock {
                world,
                ordinal: TickIndex(7),
                now: FictionalMinutes(now),
            },
            hierarchy,
            &opportunities(&f.state),
            &AgencyGraph::default(),
            focus,
            &[],
            knobs,
        )
        .unwrap()
    }

    fn voices_of(wave: &Wave, node: NodeId) -> BTreeSet<SubjectId> {
        wave.turns
            .iter()
            .filter(|turn| turn.node == node)
            .flat_map(|turn| turn.cells.iter())
            .flat_map(|cell| cell.members().iter().map(|member| member.subject))
            .collect()
    }

    fn node(f: &Fixture, anchor: NodeAnchor) -> NodeId {
        NodeId::of(f.state.world_id, &anchor)
    }

    struct Realm {
        f: Fixture,
        tap_room: EntityId,
        crown: SubjectId,
        empire: SubjectId,
        council: SubjectId,
        drinker: SubjectId,
        herald: SubjectId,
        courtier: SubjectId,
        wanderers: SubjectId,
    }

    /// tap-room under council under empire under crown under the root; a
    /// herald hangs from the empire, a courtier from the crown, a population
    /// from the root.
    fn realm() -> Realm {
        let mut f = Fixture::new();
        let town = f.place("Town", None);
        let tap_room = f.place("Tap-room", Some(town));
        let crown = f.subject("Crown", SubjectKind::Institution, None);
        let empire = f.subject("Empire", SubjectKind::Institution, None);
        let council = f.subject("Council", SubjectKind::Institution, None);
        let drinker = f.subject("Drinker", SubjectKind::Person, Some(tap_room));
        let herald = f.subject("Herald", SubjectKind::Person, None);
        let courtier = f.subject("Courtier", SubjectKind::Person, None);
        let wanderers = f.subject("Wanderers", SubjectKind::Population, None);
        f.grant(council, AuthorityTarget::PlaceSubtree(town));
        f.grant(empire, AuthorityTarget::Subject(council));
        f.grant(crown, AuthorityTarget::Subject(empire));
        f.grant(empire, AuthorityTarget::Subject(herald));
        f.grant(crown, AuthorityTarget::Subject(courtier));
        Realm {
            f,
            tap_room,
            crown,
            empire,
            council,
            drinker,
            herald,
            courtier,
            wanderers,
        }
    }

    fn at_tap_room(realm: &Realm) -> Focus {
        Focus {
            places: vec![realm.tap_room],
            nodes: Vec::new(),
        }
    }

    /// A forced node is open at the head of the wave and due whatever its
    /// band, ahead of a node that is due by itself and inside the node-turn
    /// bound; planned without it, nothing about it runs.
    #[test]
    fn a_forced_node_runs_first_though_its_band_has_not_passed() {
        let r = realm();
        let knobs = knobs(&[10, 360, 5000], 1, 1);
        let empire_node = node(&r.f, NodeAnchor::Institution(r.empire));
        let mut hierarchy = derive_hierarchy(&r.f.state);
        let root = hierarchy.root();
        for voice in [r.empire, r.herald, r.council, r.drinker, r.wanderers] {
            hierarchy.last_attended.insert(voice, FictionalMinutes(999));
        }
        let world = r.f.state.world_id;
        let opportunities = opportunities(&r.f.state);
        let run = |forced: &[NodeId]| {
            plan_wave(
                WaveClock { world, ordinal: TickIndex(7), now: FictionalMinutes(1000) },
                &hierarchy,
                &opportunities,
                &AgencyGraph::default(),
                &Focus::default(),
                forced,
                &knobs,
            )
            .unwrap()
        };
        let plain = run(&[]);
        assert!(plain.turns.iter().all(|turn| turn.node != empire_node), "the empire attended a minute ago is not due");
        let forced = run(&[empire_node]);
        assert_eq!(forced.turns.len(), 1, "the node-turn bound still holds");
        assert_eq!(forced.turns[0].node, empire_node);
        assert!(forced.turns[0].open && forced.turns[0].distance == 0);
        assert!(
            forced.deferred.contains(&(root, Deferral::OverBound)),
            "the never-attended world waits behind the forced node: {:?}",
            forced.deferred
        );
    }

    #[test]
    fn a_node_is_due_by_its_band_and_not_a_minute_sooner() {
        let r = realm();
        let focus = at_tap_room(&r);
        let knobs = knobs(&[10, 360, 5000], 3, 16);
        let empire_node = node(&r.f, NodeAnchor::Institution(r.empire));
        for (gap, due) in [(360u64, true), (359, false)] {
            let mut hierarchy = derive_hierarchy(&r.f.state);
            for voice in [r.empire, r.herald] {
                hierarchy.last_attended.insert(voice, FictionalMinutes(1000 - gap));
            }
            let wave = plan(&r.f, &hierarchy, &focus, &knobs, 1000);
            let ran = wave.turns.iter().any(|turn| turn.node == empire_node);
            assert_eq!(ran, due, "gap {gap}");
            assert_eq!(
                wave.deferred.contains(&(empire_node, Deferral::NotDue)),
                !due
            );
        }
    }

    #[test]
    fn the_most_neglected_voice_sets_due_and_a_never_attended_voice_is_due() {
        let r = realm();
        let focus = at_tap_room(&r);
        let knobs = knobs(&[10, 360, 5000], 3, 16);
        let empire_node = node(&r.f, NodeAnchor::Institution(r.empire));
        let mut hierarchy = derive_hierarchy(&r.f.state);
        // The empire was attended a minute ago; the herald never was.
        hierarchy.last_attended.insert(r.empire, FictionalMinutes(999));
        let wave = plan(&r.f, &hierarchy, &focus, &knobs, 1000);
        assert!(wave.turns.iter().any(|turn| turn.node == empire_node));
    }

    #[test]
    fn the_focus_opens_to_depth_and_a_closed_institution_speaks_only_through_its_anchor() {
        let r = realm();
        let hierarchy = derive_hierarchy(&r.f.state);
        let wave = plan(&r.f, &hierarchy, &at_tap_room(&r), &knobs(&[1, 1, 1, 1], 2, 16), 10);
        let council = node(&r.f, NodeAnchor::Institution(r.council));
        let empire = node(&r.f, NodeAnchor::Institution(r.empire));
        let crown = node(&r.f, NodeAnchor::Institution(r.crown));
        let open = |id| wave.turns.iter().find(|turn| turn.node == id).map(|turn| turn.open);
        assert_eq!(open(council), Some(true));
        assert_eq!(open(empire), Some(true));
        assert_eq!(open(crown), None, "the crown is folded under the closed root");
        // The empire speaks for itself and its herald; the council for itself
        // and the drinker; the closed crown through the root, courtier silent.
        assert_eq!(
            voices_of(&wave, empire),
            BTreeSet::from([r.empire, r.herald])
        );
        assert_eq!(voices_of(&wave, council), BTreeSet::from([r.council, r.drinker]));
        assert_eq!(
            voices_of(&wave, hierarchy.root()),
            BTreeSet::from([r.crown, r.wanderers])
        );
        assert!(wave.silent.contains(&(crown, vec![r.courtier])));
    }

    #[test]
    fn no_voice_takes_two_cells_in_one_wave() {
        let r = realm();
        let hierarchy = derive_hierarchy(&r.f.state);
        let mut small = knobs(&[1, 1, 1, 1], 4, 16);
        small.cover = CoverBudget {
            cells: 1,
            constituent_cap: 8,
            urgency_slots: 0,
        };
        for depth in 0..5 {
            small.depth = depth;
            let wave = plan(&r.f, &hierarchy, &at_tap_room(&r), &small, 10);
            let mut seen = BTreeSet::new();
            for turn in &wave.turns {
                for cell in &turn.cells {
                    for member in cell.members() {
                        assert!(seen.insert(member.subject), "twice at depth {depth}");
                    }
                }
            }
            let cells: Vec<_> = wave.turns.iter().flat_map(|turn| turn.cells.iter()).collect();
            let ids: BTreeSet<_> = cells
                .iter()
                .map(|cell| match cell {
                    Cell::Singleton { id, .. } | Cell::Group { id, .. } => *id,
                })
                .collect();
            assert_eq!(ids.len(), cells.len(), "a cell id repeated");
        }
    }

    #[test]
    fn the_bound_defers_the_farthest_due_nodes_and_drops_none() {
        let r = realm();
        let hierarchy = derive_hierarchy(&r.f.state);
        let wave = plan(&r.f, &hierarchy, &at_tap_room(&r), &knobs(&[1, 1, 1, 1], 3, 2), 10);
        let council = node(&r.f, NodeAnchor::Institution(r.council));
        let empire = node(&r.f, NodeAnchor::Institution(r.empire));
        let crown = node(&r.f, NodeAnchor::Institution(r.crown));
        assert_eq!(
            wave.turns.iter().map(|turn| turn.node).collect::<Vec<_>>(),
            vec![council, empire]
        );
        assert_eq!(
            wave.deferred,
            vec![
                (crown, Deferral::OverBound),
                (hierarchy.root(), Deferral::OverBound)
            ]
        );
    }

    #[test]
    fn the_same_inputs_give_the_same_wave() {
        let r = realm();
        let hierarchy = derive_hierarchy(&r.f.state);
        let knobs = knobs(&[1, 1, 1, 1], 3, 16);
        let one = plan(&r.f, &hierarchy, &at_tap_room(&r), &knobs, 10);
        let two = plan(&r.f, &hierarchy, &at_tap_room(&r), &knobs, 10);
        assert_eq!(one, two);
        assert_eq!(format!("{one:?}"), format!("{two:?}"));
        let later = plan_wave(
            WaveClock {
                world: r.f.state.world_id,
                ordinal: TickIndex(8),
                now: FictionalMinutes(10),
            },
            &hierarchy,
            &opportunities(&r.f.state),
            &AgencyGraph::default(),
            &at_tap_room(&r),
            &[],
            &knobs,
        )
        .unwrap();
        assert_eq!(one.turns.len(), later.turns.len());
    }

    #[test]
    fn no_focus_plans_from_the_root_at_the_rest_rate() {
        let r = realm();
        let mut hierarchy = derive_hierarchy(&r.f.state);
        let knobs = knobs(&[10, 500], 2, 16);
        let root = hierarchy.root();
        let crown = node(&r.f, NodeAnchor::Institution(r.crown));
        // The root and the crown, its one child, are open.
        for voice in [r.wanderers, r.crown] {
            hierarchy.last_attended.insert(voice, FictionalMinutes(1000 - 499));
        }
        let wave = plan(&r.f, &hierarchy, &Focus::default(), &knobs, 1000);
        assert!(!wave.turns.iter().any(|turn| turn.node == root));
        assert!(wave.deferred.contains(&(root, Deferral::NotDue)));
        assert!(wave.turns.iter().all(|turn| turn.distance == 1));
        for voice in [r.wanderers, r.crown] {
            hierarchy.last_attended.insert(voice, FictionalMinutes(1000 - 500));
        }
        let wave = plan(&r.f, &hierarchy, &Focus::default(), &knobs, 1000);
        let root_turn = wave.turns.iter().find(|turn| turn.node == root).unwrap();
        assert!(root_turn.open);
        assert!(wave.turns.iter().any(|turn| turn.node == crown && turn.open));
    }

    #[test]
    fn persons_under_a_closed_place_take_no_turn_and_the_wave_names_their_node() {
        let mut r = realm();
        let field = r.f.place("Field", None);
        let farmer = r.f.subject("Farmer", SubjectKind::Person, Some(field));
        let herd = r.f.subject("Herd", SubjectKind::Population, Some(field));
        let hierarchy = derive_hierarchy(&r.f.state);
        let wave = plan(&r.f, &hierarchy, &at_tap_room(&r), &knobs(&[1, 1, 1, 1, 1], 1, 16), 10);
        let field_node = node(&r.f, NodeAnchor::Place(field));
        assert_eq!(voices_of(&wave, field_node), BTreeSet::from([herd]));
        assert!(wave.silent.contains(&(field_node, vec![farmer])));
        let all: BTreeSet<_> = wave
            .turns
            .iter()
            .flat_map(|turn| turn.cells.iter())
            .flat_map(|cell| cell.members().iter().map(|m| m.subject))
            .collect();
        assert!(!all.contains(&farmer));
    }

    #[test]
    fn a_node_leaves_the_due_list_once_its_voices_are_attended() {
        // A decline stamps last_opportunity_at, so the hierarchy reads the
        // voice as attended and the node is not due again before its period.
        let mut r = realm();
        let focus = at_tap_room(&r);
        let knobs = knobs(&[100, 100, 100, 100], 4, 16);
        let council = node(&r.f, NodeAnchor::Institution(r.council));
        r.f.state.now = FictionalMinutes(500);
        for voice in [r.council, r.drinker] {
            r.f.state.last_opportunity_at.insert(voice, r.f.state.now);
        }
        let hierarchy = derive_hierarchy(&r.f.state);
        let wave = plan(&r.f, &hierarchy, &focus, &knobs, 500);
        assert!(wave.deferred.contains(&(council, Deferral::NotDue)));
        let wave = plan(&r.f, &hierarchy, &focus, &knobs, 600);
        assert!(wave.turns.iter().any(|turn| turn.node == council));
    }

    #[test]
    fn the_last_band_is_the_rest_for_every_farther_distance() {
        let r = realm();
        let focus = at_tap_room(&r);
        let knobs = knobs(&[1, 5000], 1, 16);
        let mut hierarchy = derive_hierarchy(&r.f.state);
        let root = hierarchy.root();
        // The root is three nodes from the council: past the last band.
        for (gap, due) in [(5000u64, true), (4999, false)] {
            hierarchy.last_attended.insert(r.wanderers, FictionalMinutes(10_000 - gap));
            hierarchy.last_attended.insert(r.crown, FictionalMinutes(10_000 - gap));
            let wave = plan(&r.f, &hierarchy, &focus, &knobs, 10_000);
            let turn = wave.turns.iter().find(|turn| turn.node == root);
            assert_eq!(turn.is_some(), due, "gap {gap}");
            assert!(turn.is_none_or(|turn| turn.distance == 3));
        }
    }

    #[test]
    fn no_focus_opens_only_as_deep_as_the_depth() {
        let r = realm();
        let hierarchy = derive_hierarchy(&r.f.state);
        let crown = node(&r.f, NodeAnchor::Institution(r.crown));
        let wave = plan(&r.f, &hierarchy, &Focus::default(), &knobs(&[1], 1, 16), 10);
        let open: Vec<_> = wave.turns.iter().filter(|turn| turn.open).map(|t| t.node).collect();
        assert_eq!(open, vec![hierarchy.root()]);
        // The crown is closed under the open root, so the root speaks for it.
        assert!(!wave.turns.iter().any(|turn| turn.node == crown));
        assert!(voices_of(&wave, hierarchy.root()).contains(&r.crown));
    }

    #[test]
    fn knobs_without_bands_or_turns_are_refused() {
        let mut bad = knobs(&[1], 1, 1);
        bad.bands.clear();
        assert_eq!(bad.validate(), Err(GestaltKnobsError::NoBands));
        let mut bad = knobs(&[1], 1, 1);
        bad.max_node_turns = 0;
        assert_eq!(bad.validate(), Err(GestaltKnobsError::NoNodeTurns));
        let mut bad = knobs(&[1], 1, 1);
        bad.cover.constituent_cap = 1;
        assert!(matches!(bad.validate(), Err(GestaltKnobsError::Cover(_))));
    }
}
