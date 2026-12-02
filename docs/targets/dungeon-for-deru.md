# Target: Ghostlight Dungeon for Deru

Status: target shape, 2026-12-02, campaign `ghostlight-verse`. Nothing here is
built yet. Cut specs live in the mind (`ghostlight-verse:cut_spec:cut-dungeon-*.r1`;
open forks are questions `dungeon-retry-rewind`, `dungeon-model-per-role` and
`dungeon-sdk-sidecar-fate`); this page is the shape they cut toward.

## Ends

Deru plays long, talky campaigns with exploration and some combat, mostly on his
phone in long evenings, picking up the same session on his PC. A world is seeded
from a lore vault (Delvehold, Zyphos, Aetheria, his own Avatar vault). He picks
where to spawn and where to go, and elaborators add structure there before he
arrives. The world pushes back: people dislike him for reasons he cannot control,
witnesses talk, reputation spreads, law and factions press, and the wronged plan
revenge. Nothing but consequence stops him from drawing his sword.

For the two-day credit burn (`ruling:dungeon-credit-burn`), models are Claude
5.5 through Eureka's claude-connector on Yggdrasil, caller `ghostlight`. The
first cut that matters is the one where Deru plays; every later cut deepens it.

Rulings this shape answers to: `dungeon-credit-burn`,
`dungeon-play-surface-for-deru`, `dungeon-vault-import-run-ahead`,
`deru-play-profile`, `dungeon-eve-surface-quarantined` (the old surface stays
parked), `two-ghostlight-consumers`, `aetheria-sim-first` (overridden for the
burn), `create-flow-one-step`, `grammar-scope-ruled`, `verb-effects-ghostlight`,
`acceptance-retry-gate`, `replay-restored-snapshot`. `dungeon-daemon-stopped`
said the daemon returns when it has a UI; the Deru surface is that UI.
`bonsai-idle-unload-host` stays in force for after the burn and binds nothing
here.

## Invariants

- **I1. The kernel stays the only writer.** World state changes only through
  `WorldMailbox` commands via the sealed ports (`PlayPort`, `SeedPort`, the
  crate-private `ElaborationPort`, `ControllerPort`). The play surface, the
  vault importer, the run-ahead scheduler and the fork command write no world
  state. A fork is a kernel operation, not a file copy made by the host. The
  `compile_fail` seal tests are extended when the public surface grows.
- **I2. Narration describes only committed changes.** The player's narration is
  `PersonaLane::narrate` over the turn's committed command (the parked
  `close_turn` path), which refuses when the world moved since its snapshot. NPC
  attitude is committed state; the narrator renders it and has no channel to
  soften it. A prose re-roll redraws narration over the same commit and never
  touches the journal.
- **I3. The key never leaves its credential.** The connector key reaches the
  Dungeon only as the systemd credential
  `LoadCredential=connector-key:/etc/gamecult/claude-connector/connection-ghostlight.key`,
  read from `$CREDENTIALS_DIRECTORY/connector-key` by the one connector port at
  open. It is never copied to the state root, logged, put in an env var, sent to
  the browser, or held by the play surface.
- **I4. Vault import is deterministic and re-runnable.** Importing a vault is a
  pure function of its profile and its file bytes, with no model and no clock in
  the digest. The same bytes give the same snapshot id; re-running reports
  `AlreadyImported`. Seeding reads only a snapshot, never the live directory, so
  a vault edited mid-campaign cannot change what an existing world's evidence
  refs point at.
- **I5. Elaborators run ahead within budget and never write outside their
  jurisdiction.** Run-ahead only reorders and meters the existing
  `ElaborationRunner` sweep. Every session still commits through
  `ElaborationPort`, which already confines it to its jurisdiction and to a
  derived boundary or deficit. A per-timeline token ledger, fed by the
  connector's reported usage, stops new sessions when the window's budget is
  spent; it never cancels a session mid-commit.
- **I6. A refusal is shown, never swallowed.** A typed connector refusal or
  failure reaches the player's card as what it is ("the storyteller declined
  this", "the model is unavailable, retrying") with a way to steer. No silent
  retry loop, no fallback prose.
- **I7. One player, one pointer.** A player's current timeline and open turn
  live server-side, keyed by principal, so the phone and the PC show the same
  turn. A device holds no game state, only its sign-in cookie.

## Persistent kinds: identity, lifecycle, authority

| Kind | Identity | Lifecycle | Sole writer | Readers | Store |
|---|---|---|---|---|---|
| **Vault profile** | `vault-profile:<name>`, operator-chosen label | Authored by the operator (CLI), edited freely; an edit changes the profile digest, so the next import yields a new snapshot | `ghostlight-dungeon vault profile` CLI | importer | `catalog.cc` |
| **Vault snapshot** | `vault-snapshot:<sha256>` over the profile's canonical form and the sorted list of (NFC vault-relative path, sha256 of bytes) of every admitted note | Created by import; immutable; `AlreadyImported` on an equal digest; deletable only when no world record binds it | the importer (`VaultSnapshot::build`, kernel `vault.rs`) | `VaultEvidenceSource::from_snapshot` for seed and elaboration | `snapshots/<hex>.cc` |
| **World** | kernel `WorldId`, minted at create | Draft, seed, approve, activate (one-step Begin), Active; never deleted during the burn | the kernel only (I1) | play table, surface (snapshots only) | `timelines/<timeline>/world.cc` |
| **World record** | the world's `WorldId` | Written once at Begin: title, owner principal, bound snapshot id, created_at | the Begin command handler | surface, seed, catalog listing | `catalog.cc` |
| **Timeline (save or fork)** | `timeline:<uuid v4>` minted by the fork command | Root timeline made at Begin; a fork records (parent timeline, kernel commit id) and gets its own store produced by the kernel's fork; never edited, never merged | the fork command, which calls the kernel fork | surface, play table, run-ahead | `catalog.cc` row plus its own `timelines/<id>/` |
| **Player session** | principal id (Heimdall subject) | Created at first sign-in; holds current timeline and chosen destination; survives devices and restarts | the surface's session commands | play table (which timeline), run-ahead (focus) | `catalog.cc` |
| **Sign-in session** | app session id (parked `app_session.rs`) | Heimdall begin, complete, refresh, logout | `AppSessionOwner` | surface middleware | `service/app-sessions-v2.cc` |
| **Play turn** | turn id minted by `PlayTurnStore` (parked `play.rs`), idempotency key from the client | Open, AwaitingPlayer, Running, Closed with narration or fault | `PlayTable` | surface | `timelines/<id>/play-turn-v1.cc` |
| **Run-ahead job** | the elaboration command id the kernel already derives from the boundary digest | The existing controller-work elaboration checkpoint row: in flight, ready to submit, committed or no patch | `ElaborationRunner` (unchanged owner) | scheduler, surface status | `timelines/<id>/controller-work.cc` |
| **Run-ahead ledger** | (timeline, budget window start) | Tokens spent per window from connector `Usage`; rolls over by window | the run-ahead scheduler | scheduler, surface meter | `timelines/<id>/run-ahead.cc` |

Demotions, said plainly:

- A run-ahead job is not a new owner. It is the elaboration checkpoint row the
  kernel already keys by boundary digest; the scheduler owns only order and the
  budget ledger.
- "Save" is not a kind. Every timeline is durable after every commit; a save is
  a fork point. Prose re-rolls create nothing persistent beyond the turn's
  replaced narration.
- The vault's live directory is no longer an evidence source. It is input to the
  importer only; `VaultEvidenceSource::open(root)` becomes build snapshot, then
  read from snapshot.
- The player's position is world state (a kernel `Relocate`). The chosen
  destination is not; it is session state that steers run-ahead focus and is
  never shown to the kernel as fact.

## Authority map

**Owner of world truth:** the kernel (`crates/ghostlight`), unchanged. It reads
commands; it emits snapshots, receipts and derived boundaries.

**Owner of the play loop:** `PlayTable` (returns from the tag's `play.rs`). It
reads the player's text and the world snapshot; it emits kernel commands through
`PlayPort` and a turn record with narration or fault. It owns no world state.

**Owner of presentation:** the Deru surface (new). It reads the turn record,
snapshots, the catalog, and the run-ahead meter. It emits player commands
(begin, play, answer, choose spawn, choose destination, fork, re-roll prose). It
never calls a model and never writes a store except `catalog.cc` session rows
through its command handlers.

**Owner of model access:** one `InferencePort` built by `open_inference` with a
connector lane on `model-connector@edf2f8e`. All lanes (play, projector,
persona, interpreter, operational, elaborator, seed) route through it.

**Comes back from `parked/ghostlight-eve-surface`:**

- `play.rs` whole: `PlayTable`, `PlayTurnStore`, `KeyLedger`, the fault line
  (cut-play-faults) and continue semantics (cut-play-surface).
- `heimdall.rs` and `app_session.rs`: sign-in for phone and PC.
- `idunn_health.rs`: runtime presence and the write lease Idunn admission needs.
- From `runtime.rs`, rehomed into small modules and stripped of every Eve type:
  `begin_world` and `begin_plan`, `seed_once`, `open_controller`, `open_play`,
  readiness, the refresh loop, `/health`. `main.rs` and `build.rs`.
- From `deployment/idunn/recipe.toml`: the target shape, minus `web/` steps,
  the Eve provider, the mesh slot, the Odin dependency and the CodexConnector
  dependency; plus `LoadCredential` and the connector address.

**Stays parked:** `eve.rs`, `mesh.rs`, `web/`, `vendor/eve`, every
`/api/eve/*` route, the `gamecult.eve.surface-provider` publication,
`mesh-v2.cc`, the Eve bridge fixture, the `/cultnet/world-patch` host route (no
consumer needs it for Deru) and the Odin rendezvous dependency.

**New:**

- Kernel: connector lane on model-connector v4 (cut 0); `VaultSnapshot` and
  `from_snapshot` (cut 1a); `WorldMailbox::fork` by journal-prefix replay
  (rewind cut, after the question); attitude state (attitude cut).
- Dungeon: the multi-timeline catalog and store layout (one daemon, many
  timelines, replacing the tag's single `world.cc`); the Deru HTTP API with a
  turn stream; the mobile-first page; the run-ahead scheduler; a Dungeon
  affordance catalog with effects.

**Forbidden writers:** the surface writing a world or turn store; any code
reading `connection-ghostlight.key` except the connector port; the importer
calling a model; the run-ahead scheduler submitting a patch (it only calls
`ElaborationRunner`); a fork implemented as `cp world.cc`; a narrator prompt
rule standing in for attitude state; the SDK sidecar's `claude` prefix claiming
a connector model.

**Shared paths:** Begin, seed and fork all create timelines through one catalog
function. Player turn, answer and continue all enter `PlayTable::run`. Every
model call, foreground and run-ahead, goes through the one routed port and
reports usage into the same ledger type.

**Deletion line:** `codex-connector` leaves the workspace in cut 0 with
`CodexConnectorInferencePort`; the direct-disk retrieval in `vault.rs` goes in
cut 1a; nothing from `eve.rs`, `mesh.rs` or `web/` is restored.

## Cut sequence

Playable first. Cuts 0, 1a and 1b touch disjoint files (connector lane;
`vault.rs`; the new dungeon crate) and can run in parallel; 1c joins them.

| Cut | What lands | Depends on |
|---|---|---|
| `dungeon-connector-v4` (0) | Kernel connector lane on model-connector@edf2f8e, typed refusals and failures, usage reported, schema-limit check, live v4 call | none |
| `dungeon-vault-snapshot` (1a) | Deterministic vault profiles and snapshots; evidence from snapshots only | none |
| `dungeon-host-return` (1b) | Dungeon crate back without Eve: play table, Heimdall, catalog, timelines, Deru API | none |
| `dungeon-seeded-begin` (1b2) | Snapshots behind `Vaults`; vault Begin declares one root jurisdiction `start` and targets Person 8, Institution 2, Population 1 (the kernel splits targets only across declared roots, so none means no deficit and an empty world); 2 seed sessions, then Active elaboration with snapshot evidence fills the rest; rebased on the v4 lane | 0, 1a, 1b |
| `dungeon-deru-page` (1c, r2) | Mobile-first page, Idunn recipe with LoadCredential, recomputed state contract and drift test, loopback invites, deploy, Deru plays one session on one vault | 1b2 |
| `dungeon-spawn-destination` (2) | Spawn chooser at Begin, destination chooser in play | 1c |
| `dungeon-run-ahead` (3) | Focus-ordered, budgeted elaboration sweep ahead of the player | 2 |
| `dungeon-attitude-state` (4) | Typed opinion modifiers, prejudice keyed on believed traits, seeded at elaboration | 0 |
| `dungeon-consequences` (5) | Verb effects and consequence propagation: witnesses, reputation, law and faction pressure, revenge | 4, 1c |
| `dungeon-rewind-fork` (6) | Prose re-roll and fork at a turn | 1c, question `dungeon-retry-rewind` |

Cut 4 is kernel-only and can run beside 2 and 3. After Deru's first evening,
re-rank 2, 3 and 5 by what he hit first; the ruling makes pushback (4, 5) the
priority after first play.

## The September defects

PA.f212 (model fault not on the card) and PA.f214 (empty Play box) were fixed in
cuts play-faults and play-surface, whose code is in the tag's `play.rs` and Eve
card. `play.rs` returns with its half; the Deru page must re-earn the card half,
so both are acceptance checks in cut 1c, not a separate cut. PA.f213 (seed
offered without a vault) is structurally gone: Begin always names a snapshot.
PA.f216 (create flow reads backwards) was an Eve layout defect; cut 1c's create
flow is checked against it. PA.f211 and PA.f215 were Bonsai-on-Raven defects and
do not apply on the connector; `acceptance-retry-gate` still governs the live
acceptance test, re-measured against Claude in cut 0.

## Content limits, stated honestly

Narration runs on Claude through the connector, so Anthropic's usage policy
applies. Seduction is relationship state and consequence; its narration fades
to black rather than going explicit. Violence is mostly fine; extreme gore can
draw a refusal. A refusal is a typed connector outcome; the card shows it and
lets the player steer (I6). The surface does not promise what the model will
not do.

## Open dependencies

- Wire compatibility is settled (probe `connector-probe.*`, commit 30751c3): the
  v2 lane is incompatible, model-connector v4 works for plain, tool and schema
  requests on haiku. Sonnet and opus refuse a required tool choice; Ghostlight
  uses Auto only, and cut 0 pins that.
- Strict output schemas are capped (at most 24 optional parameters, and a
  grammar-size cap). A 400 InvalidRequest on a schema means look there first.
- Vaults are not on Yggdrasil. AetheriaLore, Zyphos and Delvehold are git
  repos; cut 1c clones them read-only under the state root. Deru's Avatar vault
  location is unknown; any folder of Markdown notes works through a profile.
- Idunn target `ghostlight` is braked and stopped; releasing its brakes is an
  operator act in cut 1c.
- Deru's exact UX beyond phone-first is parametric: text size, turn layout and
  whether the destination chooser is a list or a map are page decisions inside
  cut 1c and cut 2, not kernel shape.
