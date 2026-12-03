# Multiresolution Gestalt: Target

Date: 2026-12-03. Campaign `ghostlight-verse` in the Weksa mind. Imagination pass
`gestalt-map`, session `weksa-self-20261202`. Base: Ghostlight `main` `93da896`;
the room cut builds on branch `ghostlight-verse/dungeon-npc-voice` at `d2c91ca`.

This page is the target shape and the authority map. Cut specs, questions,
research and ideas live in the mind; their ids are listed here so the page can
be read alone. Query them with
`huginn view <id>` or `huginn pass ghostlight-verse gestalt-map`.

## Why

Operator, 2026-12-03 (ruling `ghostlight-verse:ruling:multiresolution-gestalt`):

> Multiresolution Gestalt is core to the whole idea of Ghostlight, using a turn
> to simulate groups of people (and groups of groups, etc.) is how you can scale
> to massive worlds, as well as simulate massive worlds in parallel. For
> Ghostlight Dungeon, the DM should be dispatching Gestalt turns for the whole
> world, then the region, subregion, all the way down to the room the player is
> in (cut along the most semantically relevant lines, usually institutional
> rather than geographic) at varying rates, while also dispatching Elaborator
> agents to add depth to whatever the player happens to be looking at. Lots of
> knobs which it can use to fit the simulation's quality to the player's needs
> and budget.

Rulings this page stands on: `multiresolution-gestalt`, `dungeon-dm-owns-the-gears`,
`dungeon-models-dm-opus`, `dungeon-credit-burn`, `deru-play-profile`,
`aetheria-sim-first`, `two-ghostlight-consumers`, and the verse-sim rulings of
2026-10-10: `verse-sim-pipeline` (the verse runs multiresolution gestalts on a
schedule), `gestalt-machinery-port` (port the pre-rebuild machinery, do not
redesign it), `teardown-was-authority-sprawl` (port ideas onto the grammar
kernel, never ad hoc mutation rules), `gestalt-fission-auto` (splits are
admitted during runs), `grammar-scope-ruled`, `verse-cadence-ruled` (manual
under a hard token cap, then nightly under a monthly cap), `grouped-record-and-carry`,
`dungeon-vault-import-run-ahead` (elaborators run ahead of the player).

## What exists (Body at `93da896`)

- **The kernel is the only writer.** `WorldMailbox` admits a closed command
  set; a subject acts only through its own opportunity (`ExerciseDecision`,
  `DeclineDecision`, both of which stamp `last_opportunity_at`).
  Subjects are `Person`, `Institution`, `Population` (`lib.rs:385`). Institution
  structure is typed: offices with incumbents (`selection`, `lib.rs:921`),
  authority grants over a subject or a place subtree (`authority`, `lib.rs:915`,
  `patch.rs AuthorityTarget`). Places form a containment tree. There is no
  population membership.
- **The flat cover.** `cover.rs` partitions every active opportunity into
  Singleton and Group cells under `CoverBudget {cells, constituent_cap,
  urgency_slots}`, with a rotation window that guarantees every subject a
  singleton turn within `ceil(N/R)` ticks. It is pure, derived and dropped each
  tick; a Group cell is one inference over N labelled, never-unioned views,
  each constituent submitting its own command (`controllers.rs run_group`).
  The adjacency it reads is `agency_graph` (`lib.rs:3923`), exposed only on
  `WorldMailbox` (`mailbox.rs:488`), never on a controller port.
- **The verse runner** (`verse/run.rs`, binary `ghostlight-verse`) advances a
  world tick by tick under a token cap: open a tick document that freezes the
  cover (`open_or_find`, `run.rs:1143`), run each cell through
  `ControllerRunner::run_cell`, advance the clock once, checkpoint. Spend is
  reserved before each call and settled after by `RecordingInferencePort`
  (`verse/calls.rs:552`). It is the only world-scale scheduler today, and it is
  one level deep: every faction every tick, at one resolution.
- **The Dungeon DM** (`ghostlight-dungeon/src/play.rs`, Opus) reads
  `table_view`, `dispatch`es Personas, commits with authoring and actor tools,
  and owns time through `advance_time`. Branch `dungeon-npc-voice` adds
  `react`: one Persona-model call for the room's onlookers
  (`PersonaLane::gestalt`), whose sections come back as drafts the DM commits
  through each person's `__speak`. Nothing outside the DM's dispatches moves.
- **Run-ahead** (`run_ahead.rs`) starts a bounded elaboration sweep after each
  closed turn (`api.rs:443`), sized by `Scale` session and permit counts
  (`begin.rs:39`). Its claim order is jurisdiction order, then derivation order
  (`elaboration.rs:963`): it does not know where the player is or looks.
- **The pre-rebuild design** (`docs/articles/multiresolution-gestalts.md`, tag
  `parked/ghostlight-pre-rebuild`
  `docs/architecture/ghostlight-multiresolution-agency.md`) had the agency
  graph, a budgeted connected cover, cohesive versus arena cells, detail debt,
  approval-gated fission and population baselines with member deltas. The
  cover, arena cells and detail debt (as the rotation window) are ported.
  The hierarchy, rates, focus and membership are not.

## Prior art that shaped this

Research notes of pass `gestalt-map` (`ghostlight-verse:research:gestalt-map.*`):

- `brom-lod-membrane`. IVE (Šerý, Poch, Šafrata, Brom 2006; Brom, Šerý, Poch,
  IVA 2007): detail is an elastic membrane cut through a location tree; an
  important object presses it down; LOD influence between neighbours makes a
  crater, not a hole, around the player; locations expand eagerly and shrink
  lazily in a garbage-collection pass; a process above the membrane runs
  atomically and is partially evaluated when detail drops; one dedicated
  "genius" can drive several actors at once. This is the shape of focus,
  promotion, demotion and hysteresis below.
- `navarro-mesoscopic`. Navarro, Corruble, Flacher, Zucker (AAMAS 2013):
  aggregate the minds, keep the bodies; partial disaggregation of only the
  members something interacts with. Full macro aggregation lost emergent
  micro phenomena and consistency fell. A Ghostlight Group cell is already
  mesoscopic: one decision call, every member's state stays its own.
- `mrm-aggregation-failures`. The multiresolution-modelling literature's known
  failures at level boundaries: chain disaggregation, transition latency,
  thrashing, and mapping inconsistency between representations; MRE keeps
  every representation with mapping functions (Reynolds, Natrajan, Srinivasan
  1997). Ghostlight avoids the class by keeping one representation.
- `holonic-mas`. Holons (Gerber, Siekmann, Vierke 1999; Fischer, Schillo,
  Siekmann 2003; Gaud et al. 2008): a group appears outward as one agent whose
  head speaks for members that gave up part of their autonomy; recursive;
  reorganised at run time. Ghostlight's head is an institution subject with
  its own controller, and that is why the cut goes along institutions first.
- `dwarf-fortress-world-vs-site`. Dwarf Fortress runs world history coarsely
  and keeps it running during play; off-site events reach the active site only
  through in-world channels (a liaison, invaders who physically travel). The
  Dungeon's equivalent: off-screen waves write kernel acts, and the player
  learns of them only through knowledge and travel.
- `paradox-pops`. Victoria 3 aggregates people into pops keyed by profession,
  culture, religion, workplace and state, and cost scales with the number of
  pops, not of people; interest groups are fractions of pops. Aggregation keys
  are typed attributes, not a model's judgement.
- `sunshine-hill-alibi`. Alibi generation (Sunshine-Hill and Badler, AIIDE
  2010; dissertation 2011): fill in an agent's goals and history only when
  inspected, consistent with what was already observed. That is what an
  elaborator does when the player opens a node nobody authored.
- `ghostlight-pre-rebuild-gestalt` and `ghostlight-flat-cover-today`: the repo
  facts above.

## Vocabulary

- **Node.** A vertex of the gestalt hierarchy: `World` (root), an
  `Institution` node anchored at an institution subject, a `Place` node
  anchored at a place entity, or a `Subject` leaf.
- **Voice.** A subject that acts in a node's turn. An open node's voices are
  its children's anchors and its loose subjects; a closed institution node's
  only voice is the institution itself.
- **Gestalt turn (node turn).** One wave's work for one node: its voices,
  partitioned into cells by `derive_cover` when they exceed the constituent
  cap, each cell one inference through the existing lanes.
- **Wave.** The set of node turns one planning pass chose, frozen with
  deterministic ids before any inference.
- **Focus.** The places and nodes detail is pressed down around: the player's
  place always, plus what the DM names. Distance is counted in hierarchy steps
  from the focus.
- **Rate.** A period in fictional minutes per distance band. A node is due
  when its most neglected voice was last attended at least one period ago.
- **Room.** The player's place and the subjects positioned in it. The one
  level that is always geographic, because presence is physical.

## Invariants

- **G1 `kernel-only-writer`.** Every effect of a turn at any level reaches the
  world as an ordinary submission by an exact subject (`ExerciseDecision`,
  `DeclineDecision`) or a confined patch through the mailbox (elaborator, play
  table). The hierarchy, waves, knobs, focus and ledgers never enter
  `WorldState`, a `CommandEnvelope` or a scope digest.
- **G2 `one-representation`** (a group turn is legible at the finer level).
  Ghostlight aggregates attention, never state. A coarse turn acts only through
  subjects that exist, so the finer level reads exactly what it wrote. Opening
  a node writes nothing and needs no disaggregation; closing one writes
  nothing and discards nothing. A group turn's uncommitted prose is not canon,
  as a Persona's draft is not.
- **G3 `bounded-and-reported`.** Every model call of every level reserves its
  bound in a ledger before it is made and is settled and reported after, by
  lane (room, wave, elaboration), node and distance. A call that could pass its
  allowance is not made; the node is reported deferred, never dropped silently.
- **G4 `institutions-first`.** The hierarchy is derived from world state, and
  a subject's home is decided by institutional ties before places: office
  incumbency, then authority over the subject, then authority over a place
  subtree containing it, then place containment, then the root.
- **G5 `one-planner`.** The Dungeon and the verse plan waves with one pure
  function over (hierarchy, opportunities, knobs, focus, wave ordinal). The
  drivers differ only in who sets the knobs, when a wave runs, and who owns
  time.
- **G6 `no-starvation`.** Every voice of every due node is attended within its
  rate period times the rotation bound of `derive_cover`; deferral is visible
  in the wave report.
- **G7 `cohesion-needs-authority`.** Only an institution subject speaks for
  others, through its own affordances. Every other grouping is an arena in
  which each act names its exact subject (the grouped lane's per-handle rule).
- **G8 `replayable-waves`.** Hierarchy, wave and command ids are pure over
  world state, knobs and the wave ordinal, so a resumed wave re-submits the
  same ids and the kernel answers with the original receipts.

## Identity, lifecycle and authority

| Thing | Named by | Life over time | Who decides |
|---|---|---|---|
| Node (resolution level / group node) | `NodeId`: sha256 over a fixed namespace, the world id and the anchor (`World`, `Institution(SubjectId)`, `Place(EntityId)`, `Subject(SubjectId)`) | Derived on every read from the current world state; exists while its anchor exists and has at least one live descendant voice; never stored. A world change moves a subject to another parent on the next read, with no migration step | `derive_hierarchy` (kernel-private, beside `agency_graph`), exposed only on `WorldMailbox::hierarchy` |
| Node state open/closed | (node, wave) | Decided per wave by the planner from focus and depth; held only in the frozen wave | The planner, from the driver's knobs |
| Gestalt turn (node turn) | `(world, node, wave ordinal)`; its cells' ids from `cover.rs` with the wave ordinal in place of the tick | Frozen in the wave document before the first inference; each cell runs through `ControllerRunner::run_cell`, resumes from its controller-work row, ends committed, declined, refused or deferred | Cells decide what voices do; the kernel admits; the wave runner owns order and checkpoints and nothing else |
| Wave | Verse: the tick ordinal (clock advances). Dungeon: `(timeline, closed turn sequence)` | Opened (frozen) once, run, closed once; an open wave is finished as frozen by the next run | The driver opens and closes it; the planner chooses its content |
| Room turn | The DM's `react` call slot in the play turn, as `dispatch` today | Inside one play turn, recorded and resumed by the play turn store | The DM's judgement (`dungeon-dm-owns-the-gears`) |
| Level rate | Distance band (0 = the focus's own node, 1, 2, ..., and `rest`) mapped to a period in fictional minutes | Standing value in the knobs; changed by the DM tool or the verse run config; takes effect at the next wave | Dungeon: the DM. Verse: the operator's run config |
| DM knobs (rates, depth, budget, focus) | One `GestaltKnobs` document per Dungeon timeline; the verse's `VerseRunConfig` | Persisted per timeline, survives reload; default at Begin; each wave records the knob values it was planned under | The DM through one `tune` tool; the player only by asking the DM; never the kernel |
| Focus entry | Place or node id, with a lease in fictional minutes | Added by the DM or implied by the player's place; the player's place never expires; others expire at lease end (lazy shrink) | The DM; expiry by the planner reading `now` |
| Promotion (opening a node) | The node in a wave that plans it open | Happens when the focus comes within `depth` of it, or the DM forces it, or its detail debt makes it due; writes nothing | The planner |
| Demotion (closing a node) | The node in a wave that plans it closed | Only after the lease of the focus that opened it ends and the next wave plans it closed (shrink lazily); writes nothing | The planner |
| Spend ledger window | Verse: the run. Dungeon: the post-turn window | Reserve before each call, settle after, report by lane, node and distance | The recording port (`RecordingInferencePort` core) |

## Authority map

### Who owns the hierarchy

- **Owner.** `derive_hierarchy(&WorldState) -> Hierarchy`, a pure kernel-private
  function beside `agency_graph`, reached only through `WorldMailbox::hierarchy`.
- **Inputs.** `selection` (offices, incumbents), `authority` grants over
  subjects and place subtrees, `positions`, place containment,
  `controller_assignments` (only subjects with a non-Human controller are
  voices; the player is placed but never a voice).
- **Outputs.** A tree: `World` root; institution nodes; place nodes only where
  some live subject has no institutional home; subject leaves. Each node lists
  its children, its anchor voice (if any) and its loose subjects. Also the
  focus path of any place: the chain of nodes that govern it.
- **Home-parent rule.** A subject's parent is the first that exists of: the
  institution in which it holds an office (several: the one with the fewest
  live members, then the lowest id); the institution holding an authority grant
  over it; the innermost institution holding a grant over a place subtree that
  contains its position; the innermost place node containing its position; the
  root. An institution's own parent follows the same rule. A cycle is broken
  at its lowest id, which then hangs from the root. Other ties stay visible as
  context, not as second parents (question `gestalt-multi-affiliation`).
- **Derived state.** The whole hierarchy, node ids, focus paths. Nothing is
  stored. An elaborator, the DM or a Persona changes the hierarchy only by
  changing the world through ordinary commands (granting an office, a grant,
  a move).
- **Forbidden writers.** No hierarchy document, no declared tree, no cache that
  outlives one read, no model output.
- **Shared paths.** The Dungeon wave, the verse tick, the DM's view of what is
  due and the elaborator's focus all read the same `hierarchy()`.

### Who schedules

- **Owner.** One pure planner, `plan_wave(world, ordinal, &Hierarchy,
  &[DecisionOpportunity], &GestaltKnobs, &Focus, now) -> Wave`. It opens nodes
  along each focus path up to `depth`, closes everything else, takes the due
  nodes by rate, orders them nearest-focus first then most overdue, partitions
  each node's voices into cells with `derive_cover` (the agency graph
  restricted to those voices) and cuts the list at the knobs' turn bound.
- **Two drivers, one planner.**
  - *Dungeon.* The DM owns the gears inside a turn: the room is its `react`
    call. Above the room, the DM sets standing knobs and focus with `tune`;
    after each closed play turn the Dungeon plans one wave and runs it, while
    the player reads the narration; the DM may force a node now with
    `run_world`. Time stays the DM's (`advance_time`); a wave never advances
    the clock. (Question `gestalt-dungeon-trigger` asks whether the DM
    should instead call every wave itself.)
  - *Verse.* A tick plans a wave with no focus (or the operator's), runs it,
    and advances the clock by the frozen span. The tick document freezes the
    wave instead of the flat cover.
- **Derived state.** `derive_cover` is no longer the scheduler; it is the
  within-node cell partition. `Resolution::{Detail, Coarse}` stays a derived
  label. Due-ness is derived from kernel `last_opportunity_at`; no second
  schedule store exists.
- **Forbidden writers.** No background timer, no wall clock, no code path that
  runs a world wave the knobs did not plan. Run-ahead stops choosing its own
  claim order (below).

### How Gestalt and Elaborator turns share the budget

- **Owner.** One ledger per window: the reserve-before-call, settle-after core
  of `RecordingInferencePort`, with every call record tagged by lane
  (`room`, `wave`, `elaboration`), node and distance.
- **Allowances.** The knobs split a window's token budget between the `wave`
  and `elaboration` lanes. The room lane is the DM's play turn, bounded by its
  round budget and the per-call output cap, and is reported but never starved
  by background lanes: background lanes run after the turn closes.
- **Elaboration focus.** The elaborator's sweep takes the focus as its first
  claim key: boundaries and deficits at focus places first, then the
  current order. A place is at focus when it is a focus place, inside one, or
  one open route from one (read either way); a boundary's place is its
  destination's, or the position of the subject it names; a deficit's is its
  jurisdiction root; the uncovered residual is nowhere. The partition is stable,
  so an empty focus is today's order. Focus is also the outer key of fair
  claims: in-focus demand before the rest, and inside each band an untried
  entry before a tried one. It answers "what is the player looking at" with
  structure, where waves answer it with action.
- **Demotions.** `Scale::sweep_sessions` and `sweep_permits` stop deciding
  how much elaboration happens; the elaboration allowance does, and permits
  stay a concurrency bound. The verse's `COVER` constant becomes a knob value.
  The verse's run token cap is the wave lane's allowance.

Landed (cut `gestalt-ledger`, on Ghostlight `main` `1419b3b`): call records are
`ghostlight.verse_provider_call.v2` (lane and request id) and a run's ledger
`ghostlight.verse_run_ledger.v2` (allowances and spend by lane). A call that
could pass its lane's allowance is refused `budget_exhausted` in `reserve`,
beside the run cap, before the provider is called; the play agent has no lane
and is refused at the port. `WaveSpend::of` joins records to a frozen wave by
the command id a request id begins with, so node spend is a join and
`NodeOutcome.spent` is gone. The verse tick is `ghostlight.verse_tick.v3` and
records what the plan deferred; the tick report lists deferred nodes with why
(not due, over the node-turn bound, past the allowance). The Dungeon's run-ahead
spends in `window-<world revision>` of the timeline's `calls.cc`, under the
allowances of the timeline's knobs (below).

### Deletion line

Before the hierarchy lands nothing is deleted. In order: `react`'s mandatory
subject list becomes an override (room derived); the verse's one-line
`derive_cover` call over all opportunities is replaced by `plan_wave`; the
Dungeon's unfocused post-turn sweep is replaced by the focused, allowance-bounded
one; `Scale`'s sweep counts are deleted when the allowance lands.

## The shape in one walk

Deru stands in the Ironmarket tap-room. He insults the guild factor.

1. Room. The DM `dispatch`es the factor and `react`s the room: one call, every
   onlooker in the tap-room from their own slice. The DM commits what is said.
2. The turn closes. The Dungeon plans a wave with focus = the tap-room.
   The focus path is tap-room → Ironmarket Guild (it holds the market district's
   grant) → City Council → Crown → World. With depth 2, the Guild and the
   Council are open: the guild's officers and the watch captain act in their
   own cells; the Crown is closed and acts as one voice at its slower rate
   when due; the rest of the world turns as closed institution voices only when
   their band's period has passed.
3. Every act goes through the kernel. The factor's grudge is a commitment and a
   pressure; the guild's order to its enforcers is the guild's act, heard by its
   audience.
4. The elaborator spends its allowance on boundaries under the tap-room and its
   exits first.
5. Next turn, the DM's view shows what moved off-screen and what is due. When
   Deru walks into the guild hall, its officers already have their own state:
   nothing to disaggregate.

## How the verse runner fits

The verse runner is the unattended driver of the same planner. It keeps its
tick document, its token cap, its resume rules and its clock advance; only
the content it freezes changes, from one flat cover to one planned wave. With no
focus and a depth knob, a verse tick turns the world's institutions as closed
voices at their band rates, and `derive_cover` still bounds each node's cells.
Ruling `verse-cadence-ruled` (manual under a hard cap, then nightly) is its
trigger; the Dungeon's closed turn is the other.

Landed (cut `gestalt-wave-driver`): the tick document is
`ghostlight.verse_tick.v2`, each frozen cell carries its node and distance, and
the tick records the knobs. The operator sets them with
`ghostlight-verse run --depth N --band DIST=MINUTES` (repeatable); the default
is depth 1 and one band at the tick span, which plans the flat cover's shape.
`run_frozen_cells` in `wave.rs` runs the frozen cells for any driver; the clock
advance stays in the verse driver.

Landed (cut `dungeon-world-waves`, branch `ghostlight-verse/dungeon-world-waves`
from Ghostlight `main` `ab290dc`): after each closed play turn the Dungeon runs
`run_waves` (`waves.rs`) under the sweep lock, before run-ahead. It finishes any
wave left open, then plans one wave with `plan_wave` over the derived hierarchy
with the player's place as focus and constant knobs (bands 60, 360, 1440 and
10080 minutes, depth 2, four node turns, cover 4/6/1). The wave is frozen under
the closed turn's log `seq` in the timeline's `waves.cc`
(`ghostlight.dungeon_wave.v1`) before its first call, runs through
`run_frozen_cells` on a runner over the window port, and closes once with a
report. It spends in `window-<revision it opened at>`, so a resumed wave
reopens its own ledger and re-submits its own command ids. A voice the world
has never given an opportunity counts as attended at the clock's origin, so
nothing is due until a band's period has passed and a wave never turns a world
whose clock has not moved. The clock stays the DM's. The DM's next opening view
carries the closed waves it has not seen: acts by node, then nodes due but not
run. A wave that stops with a cell unfinished stays open and is finished at the
timeline's next closed turn. (That is the wave as `dungeon-world-waves`
landed it; the knobs, the document version and the room rule changed with
`dm-gestalt-knobs`, below.)

Landed (cut `dm-gestalt-knobs`, branch `ghostlight-verse/dm-gestalt-knobs` from
Ghostlight `main` `d3b0e20`): the knobs are one document per timeline,
`ghostlight.dungeon_gestalt_knobs.v1` in `gestalt-knobs.cc` (`knobs.rs`),
written with a Begin's defaults when a timeline opens without one: bands 60,
360, 1440 and 10080 minutes, depth 2, four node turns, cover 4/6/1, and a wave
and an elaboration allowance of 200000 tokens a window (sized to the retired
four-session sweep; no cost is measured yet). `default_knobs`,
`Scale::sweep_sessions`, `Scale::window` and their environment variables are
deleted; `Scale::sweep_permits` stays as the concurrency bound. The wave, the
run-ahead sweep and the opening view read the document, and each wave
(`ghostlight.dungeon_wave.v2`) records the knobs, allowances, DM focus and
forced nodes it planned under; the window it runs in follows the knobs as they
stand.

The DM turns them with two tools. `tune` sets bands (1 to 8 periods of 1 to
525600 minutes), depth (1 to 8), `max_node_turns` (1 to 32), the two lane
allowances (0 to 5000000 tokens), and adds or removes focus entries, each a
place or an institution by the id `table_view` prints, with a lease in
fictional minutes. A value outside its bound refuses the whole call, quoting
the value. A lease is an end minute: past it the entry is not focus, and the
next `tune` drops it. The player's own place is derived, never stored.
`run_world` names places or institutions; the next post-turn wave opens them
like focus nodes, treats them as due whatever their band and runs them ahead of
every other node, within the wave allowance (a node past it is reported
waiting); that wave takes the request whether or not it ran. The opening view
prints the knobs, the focus path by label, the DM's leases and queued nodes,
and the average tokens a node turn has cost in each band from the closed waves.
The knobs are the authority over a window's limits: a window already open at
the current revision follows a tuned allowance (`open_following`), keeps its
spend, and a lane held above a lowered allowance is exhausted, not an error.
A `run_world` target with no one to take a turn is frozen into its wave and the
next view says "nothing stirred" at it.

A wave gives no turn to a subject standing in the player's place: the room is
the DM's `react`. The DM's focus on an institution opens its node for waves;
the elaborator's claim order reads only the places.

## Demand for depth: lens hunger (pass `depth-demand-map`)

Cut specs, questions, research and ideas are in the mind:
`huginn pass ghostlight-verse depth-demand-map`.

### Why

Operator, 2026-12-03: "Each elaborator needs a heuristic measure of how much its
goal is being met in the setting. If the nations aren't defined, that should
have the elaborator that cares about that bouncing in its seat."

The Zyphos atlas run (2026-12-03T0433Z, $17.85) committed 35 patches and grew
nothing: no place, subject, route or fact. The machine has two sources of
demand, and both are closure demands. `MissingStructure` asks that a promise be
enforceable; the scale deficit asks for a headcount. Once those hold, the
world is "done". Nothing owns *resolution*: no derived quantity says that a
realm with no polities, an institution with no offices, or a district with no
traditions is thin. The seed instructions paper over this by ordering every
subject to hold an obligation "because a goal ... derives no boundary for the
world's Active elaborator to answer" (`elaboration.rs:1821`): a compensator
that manufactures closure work so the elaborator has something to do.

### Shape

- **Demand node.** Every place with a declared scale, and every institution.
  A place declares a scale: `realm > region > district > site > room`; a
  child is strictly finer than its container (kernel check). An institution
  takes the scale of the innermost place it holds a grant over, else its
  seat's, else `site`.
- **Coverage.** For each lens, a pure kernel function counts typed structure in
  a node's scope (the place's direct occupants, contents and seated
  institutions; the institution, its homed members and the places it governs),
  and, for a lens with no typed signature (Numen), `lens_work`: the number of
  admitted patches that answered that lens at that node and wrote inside its
  scope. Structural counts, never meaning. Every fact standing counts:
  invented lore is typed state, and its standing (Claimed, Canonical, Ruled)
  stays visible so canon and interpretation can be told apart (operator ruling
  `depth-invented-lore-answer`).
- **Profile.** A target per (lens, scale), the world's detail profile
  (`DetailProfile`), held as world intent beside `scale_intent` and
  `lens_weights`. Genesis writes it: the kernel's default table unless Begin or
  the atlas passes another (`CreateWorld::detail_profile`); only an owner act
  changes it later (ruling `depth-profile-owner-answer`; that act is not yet
  a command).
  `room` wants almost nothing; `realm` wants polities, trade, rivalry.
- **Hunger.** `shortfall = target - covered`, derived in `snapshot` as
  `hunger` rows. A world whose lens weight is zero has no hunger for it.
- **Answer.** `PatchAnswer::Hunger { node, lens }`. The kernel admits it when
  the row is derived with a shortfall and the author's ground covers the
  node; the commit must strictly raise that lens's coverage at that node.
- **Claim score.** `shortfall / target x lens weight x focus falloff`, inside
  the elaboration allowance. Focus falloff is a step by hops from focus
  (containment both ways, open routes, hierarchy parent), cut at the DM's
  `elaboration_reach` knob. No focus (atlas, verse) means every node at
  falloff 1, coarse scales first: the world fills top-down.
- **Lens is derived.** A hunger session's lens is the row's lens. The random
  lens draw is deleted. `MissingStructure` is answered under Charter, a dead
  end under Patina.

The recursion: Charter hungers at an empty realm; its patch declares a nation
(an institution with a grant over a new region). The region and the nation are
new nodes with zero coverage, so Charter hungers for the nation's parliament,
Ember and Veil for intrigue in it, Patina for its pointless traditions.
Convergence: every node's targets are finite, every new place is strictly
finer, and `room` targets are near zero, so total demand is bounded by the
profile. Spend is bounded separately by the allowance and the reach knob.

### Status

Landed in the kernel (cut `lens-hunger-kernel`): place scales and the fineness
rule, the eight coverage measures (`coverage.rs`), `WorldSnapshot::hunger`,
`PatchAnswer::Hunger` with strict-progress admission, the genesis-written
profile, and the deletion of the two never-derived boundaries and the seed's
obligation sentence. Not yet landed: elaborator claims of hunger, claim score,
the lens draw's deletion, the owner act that replaces the profile.

### What it replaces

- Hunger replaces the scale deficit as the Active elaborator's claim source.
  The deficit stays only as the Draft seed's termination.
- `MissingStructure` and `UnelaboratedDestination` stay as closure repairs,
  claimed ahead of hunger at equal focus. The seed stops manufacturing them.
- `PolityInCausalRange` and `IndividuationRequired` (declared, never derived)
  are deleted.

### Invariants

- **D1 `demand-is-derived`.** Hunger rows are a pure function of world state
  (structure, `lens_work`, detail profile, lens weights). Focus, knobs and
  ledgers never enter it (G1).
- **D2 `structural-measures`.** A coverage count reads typed components only;
  no model or text predicate decides whether something counts.
- **D3 `strict-progress`.** A hunger commit raises its own (node, lens)
  coverage or is refused `AnswerNotSatisfied`.
- **D4 `finer-children`.** A place declared inside a scaled place has a
  strictly finer scale; `room` contains no scaled place.
- **D5 `bounded-demand`.** Sum of targets over a world is finite given the
  profile; a world whose nodes all meet their targets derives no hunger.
- **D6 `one-demand-owner`.** No prompt text asks for structure the kernel does
  not derive as demand.

### Authority map

- Owner: the kernel's `derive_hunger` (new `coverage.rs`), beside
  `derive_scale_deficit`.
- Inputs: places and scales, subjects, positions, `derive_hierarchy` homes,
  selection, authority, redress, commitments, pressures, knowledge, channels,
  holdings, dependencies, affordance grants, persona material, `lens_work`,
  detail profile, lens weights.
- Outputs: `WorldSnapshot::hunger`; admission's satisfaction check.
- Derived state: hunger rows (snapshot-only); claim scores (sweep-only);
  session lens (derived from the answer, persisted as today).
- Forbidden writers: prompt rules demanding structure (the seed's
  obligation sentence); the lens draw; any per-run demand cache; a model
  choosing what to deepen.
- Shared paths: Dungeon run-ahead, the atlas run and the verse all claim
  through `demand_entries` over the same snapshot rows.
- Deletion line: the seed compensator sentence, `lens::draw`, the two
  never-derived boundary variants, Active deficit claims.

## Cut sequence

Each cut is one `cut_spec` in the mind, `ghostlight-verse:cut_spec:cut-<cut>.r1`,
sized for one Sonnet Hands. Rejected alternatives are the ideas
`ghostlight-verse:idea:gestalt-map.*`, each with its Recorded resolution.

1. `gestalt-room`: `react` becomes the room-level Gestalt turn: the room
   derived from the player's place, sections keyed by handle, non-Persona
   subjects routed instead of failing the call. On `dungeon-npc-voice`.
2. `gestalt-hierarchy`: `derive_hierarchy` and `WorldMailbox::hierarchy`.
3. `gestalt-planner`: `plan_wave`, `GestaltKnobs`, `Focus`, due-ness. Depends on 2.
4. `gestalt-wave-driver`: the shared wave runner; verse ticks freeze planned
   waves. Depends on 3.
5. `gestalt-ledger`: lane, node and distance on call records; lane
   allowances; the Dungeon gets a ledger. Depends on 4.
6. `elaboration-focus`: the sweep's focus-first claim order; Dungeon
   run-ahead spends the elaboration allowance on the player's focus. Depends on 5.
7. `dungeon-world-waves`: a wave after each closed play turn; off-screen acts
   and due nodes in the DM's view. Depends on 1, 4, 5.
8. `dm-gestalt-knobs`: the DM's `tune` and `run_world` tools; knobs persisted
   per timeline; focus leases. Depends on 6, 7.
9. `closed-voice-digest`: a closed institution's view carries a capped digest
   of its folded members' salient state. Depends on 3.

## Questions

- `ghostlight-verse:question:gestalt-hierarchy-owner`: derived, declared or
  model-proposed hierarchy. Recommended: derived.
- `ghostlight-verse:question:gestalt-multi-affiliation`: one home parent or a
  voice in every institution. Recommended: one home parent.
- `ghostlight-verse:question:gestalt-dungeon-trigger`: the DM calls every wave,
  or sets knobs that a post-turn step runs. Recommended: standing knobs.
- `ghostlight-verse:question:gestalt-rate-clock`: rates in fictional minutes or
  in play turns. Recommended: fictional minutes.
- `ghostlight-verse:question:gestalt-population-membership`: port population
  baselines and member deltas now, or individuate through elaborators.
  Recommended: defer.

## Not in scope

- Population membership, baselines, member deltas and fission (the question
  above holds it; ruling `gestalt-fission-auto` governs fission when it comes).
- A model-chosen cut per wave (the old six-axis demand model).
- Eve or any play-surface change beyond the DM's own view.
- Cost tuning: allowances and rates are measured in the burn
  (`dungeon-credit-burn`), not designed here.
