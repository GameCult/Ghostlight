//! Begin: the one step that makes a world and its root timeline.
//!
//! The player gives a title, a name, an optional brief and an optional vault
//! profile. Begin creates the world through the kernel, records the world and
//! its root timeline in the catalog, then approves and activates. With no
//! profile the world activates unseeded and empty. With one it states a scale
//! intent (one `start` jurisdiction and per-kind targets) so the kernel derives
//! a deficit, and the seed lane answers a first piece of it in the background
//! before the world activates: Begin returns the timeline at once and the
//! timeline's status reads Seeding, Ready or Failed. Every kernel command is a
//! separate command with a derived id, so replaying the same key resumes where
//! the last attempt stopped and never repeats what the kernel already
//! committed.

use crate::{
    catalog::{Catalog, SeedStatus, Timeline, WorldRecord, timeline_id},
    run_ahead::run_ahead,
    timelines::{TimelineHost, Timelines},
};
use chrono::Utc;
use ghostlight::{
    CommandBody, CommandId, ControllerError, CreateJurisdictionIntent, CreateWorldIntent,
    EvidenceSource, LaneTokens, Lens, LensWeights, MailboxError, PrincipalCommandIntent, SeedPort, SubjectKind,
    VerifiedPrincipalEvidence, WorldEra, WorldPhase, WorldSnapshot,
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::Mutex;
use uuid::Uuid;

/// The handle of the one jurisdiction root a vault-seeded world declares. Every
/// derived boundary the world later grows sits under it.
const START_HANDLE: &str = "start";

/// What a vault-seeded Begin asks of the world, and how much it spends before
/// returning. Two seed sessions author the first place cluster and its first
/// people so Begin is back in about a minute; the rest of the deficit, and
/// every boundary derived from it, is answered by Active elaboration after
/// play starts. An unseeded Begin states no targets at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Scale {
    /// World-wide target of goal-bearing subjects per kind.
    pub(crate) targets: BTreeMap<SubjectKind, u32>,
    /// Seed sessions Begin may spend before approving: the credit bound of a
    /// Begin, one model round trip each.
    pub(crate) seed_sessions: usize,
    /// Elaboration sessions one run-ahead trigger may start.
    pub(crate) sweep_sessions: usize,
    /// Permits one run-ahead sweep may hold at once.
    pub(crate) sweep_permits: usize,
    /// What each background lane may spend in one post-turn window, in tokens.
    /// Unset is unbounded: the ruled credit burn spends without a cap, and the
    /// ledger reports.
    pub(crate) window: LaneTokens,
}

const DEFAULT_PERSON_TARGET: u32 = 8;
const DEFAULT_INSTITUTION_TARGET: u32 = 2;
const DEFAULT_POPULATION_TARGET: u32 = 1;
const DEFAULT_SEED_SESSIONS: usize = 2;
const DEFAULT_SWEEP_SESSIONS: usize = 4;
const DEFAULT_SWEEP_PERMITS: usize = 2;

impl Scale {
    pub(crate) fn from_env() -> Self {
        Self::from_reader(|name| std::env::var(name).ok())
    }

    pub(crate) fn from_reader(read: impl Fn(&str) -> Option<String>) -> Self {
        fn number<T: std::str::FromStr>(read: &impl Fn(&str) -> Option<String>, name: &str, default: T) -> T {
            read(name).and_then(|value| value.trim().parse().ok()).unwrap_or(default)
        }
        Self {
            targets: BTreeMap::from([
                (SubjectKind::Person, number(&read, "GHOSTLIGHT_BEGIN_PERSON_TARGET", DEFAULT_PERSON_TARGET)),
                (
                    SubjectKind::Institution,
                    number(&read, "GHOSTLIGHT_BEGIN_INSTITUTION_TARGET", DEFAULT_INSTITUTION_TARGET),
                ),
                (
                    SubjectKind::Population,
                    number(&read, "GHOSTLIGHT_BEGIN_POPULATION_TARGET", DEFAULT_POPULATION_TARGET),
                ),
            ]),
            seed_sessions: number(&read, "GHOSTLIGHT_BEGIN_SEED_SESSIONS", DEFAULT_SEED_SESSIONS),
            sweep_sessions: number(&read, "GHOSTLIGHT_SWEEP_SESSIONS", DEFAULT_SWEEP_SESSIONS),
            sweep_permits: number(&read, "GHOSTLIGHT_SWEEP_PERMITS", DEFAULT_SWEEP_PERMITS).max(1),
            window: LaneTokens {
                wave: number(&read, "GHOSTLIGHT_WINDOW_WAVE_TOKENS", u64::MAX),
                elaboration: number(&read, "GHOSTLIGHT_WINDOW_ELABORATION_TOKENS", u64::MAX),
            },
        }
    }
}

/// A vault snapshot ready to seed from: its content id, the evidence source
/// that reads only that snapshot, and the deterministic premise a seed falls
/// back on when the player gave no brief.
pub(crate) struct VaultSeed {
    pub(crate) snapshot_id: String,
    pub(crate) evidence: Arc<dyn EvidenceSource>,
    pub(crate) premise: Option<String>,
    /// The era the evidence was read for, and the world will be pinned to.
    pub(crate) era: WorldEra,
}

/// A vault profile a player may choose at Begin, with the eras it offers.
pub(crate) struct VaultOffer {
    pub(crate) name: String,
    pub(crate) default_era: String,
    pub(crate) eras: Vec<WorldEra>,
}

/// The vault profiles a player may choose at Begin. Opening one for an era
/// (the profile's default when none is named) yields the snapshot to seed
/// from; `evidence` reopens a snapshot a world was already bound to, for the
/// era the world was pinned to (a world with none withholds nothing).
pub(crate) trait Vaults: Send + Sync {
    fn offers(&self) -> Vec<VaultOffer>;
    fn open(&self, profile: &str, era: Option<&str>) -> anyhow::Result<VaultSeed>;
    fn evidence(&self, snapshot_id: &str, era: Option<&str>) -> anyhow::Result<Arc<dyn EvidenceSource>>;
}

pub(crate) struct BeginRequest {
    /// The client's idempotency key, a uuid.
    pub(crate) key: String,
    pub(crate) title: String,
    /// What the player is called in the world.
    pub(crate) name: String,
    pub(crate) brief: Option<String>,
    pub(crate) vault: Option<String>,
    /// The era id the world is set in; the profile's default when absent.
    pub(crate) era: Option<String>,
    /// What the player weighs the world's lenses at; uniform when absent.
    pub(crate) lenses: Option<BTreeMap<Lens, u32>>,
}

pub(crate) struct Begun {
    pub(crate) timeline: String,
    pub(crate) reached: &'static str,
}

/// Why a Begin stopped. What the kernel committed before stays committed, and
/// the same key resumes it.
#[derive(Debug)]
pub(crate) struct BeginError {
    pub(crate) step: &'static str,
    pub(crate) cause: String,
    /// The outcome of a submitted command is unknown; the caller must not read
    /// it as a refusal.
    pub(crate) unknown: bool,
}

impl std::fmt::Display for BeginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the begin stopped at its {} step: {}", self.step, self.cause)
    }
}

fn stopped(step: &'static str, cause: impl std::fmt::Display) -> BeginError {
    BeginError {
        step,
        cause: cause.to_string(),
        unknown: false,
    }
}

fn from_mailbox(step: &'static str, error: MailboxError) -> BeginError {
    BeginError {
        step,
        unknown: matches!(error, MailboxError::OutcomeUnknown { .. }),
        cause: error.to_string(),
    }
}

/// The timeline a key mints, derived so a replayed Begin finds its own
/// timeline instead of making a second one.
fn derived_timeline(key: Uuid) -> String {
    let digest = Sha256::new()
        .chain_update(b"ghostlight.dungeon.begin.timeline.v1")
        .chain_update(key.as_bytes())
        .finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    timeline_id(Uuid::from_bytes(bytes))
}

fn derived_step_id(key: Uuid, step: &str) -> Result<CommandId, BeginError> {
    let digest = Sha256::new()
        .chain_update(b"ghostlight.world.begin.v1")
        .chain_update(key.as_bytes())
        .chain_update(step.as_bytes())
        .finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    CommandId::parse_uuid(&Uuid::from_bytes(bytes).to_string()).map_err(|error| stopped("id", error))
}

async fn current(host: &TimelineHost) -> Result<Option<WorldSnapshot>, MailboxError> {
    match host.world.snapshot().await {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(MailboxError::Kernel(ghostlight::KernelError::WorldNotCreated)) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) async fn begin(
    catalog: &Arc<Mutex<Catalog>>,
    timelines: &Timelines,
    vaults: &dyn Vaults,
    scale: &Arc<Scale>,
    principal: &VerifiedPrincipalEvidence,
    request: BeginRequest,
) -> Result<Begun, BeginError> {
    let owner = principal.account_subject_hash().to_owned();
    let key = Uuid::parse_str(&request.key).map_err(|_| stopped("key", "the begin key is not a uuid"))?;
    let command_id =
        CommandId::parse_uuid(&request.key).map_err(|_| stopped("key", "the begin key is not a uuid"))?;
    if request.title.trim().is_empty() || request.name.trim().is_empty() {
        return Err(stopped("request", "a world needs a title and a name"));
    }
    let timeline = derived_timeline(key);
    {
        let catalog = catalog.lock().await;
        if catalog.timeline(&timeline).is_some() && catalog.owned_timeline(&owner, &timeline).is_none() {
            return Err(stopped("key", "that begin key belongs to another player"));
        }
    }
    // The vault is resolved before anything is created: an unknown profile
    // refuses the Begin whole.
    let vault = match (request.vault.as_deref(), request.era.as_deref()) {
        (Some(profile), era) => Some(vaults.open(profile, era).map_err(|error| stopped("vault", error))?),
        (None, Some(_)) => return Err(stopped("request", "an era needs a vault")),
        (None, None) => None,
    };
    let host = timelines
        .host(&timeline)
        .await
        .map_err(|error| stopped("open", error))?;

    let brief = request.brief.unwrap_or_default();
    let (targets, jurisdictions) = match &vault {
        Some(_) => (
            scale.targets.clone(),
            vec![CreateJurisdictionIntent {
                handle: START_HANDLE.into(),
                label: request.title.clone(),
                permille: 1000,
            }],
        ),
        None => (BTreeMap::new(), Vec::new()),
    };
    let existing = current(&host).await.map_err(|error| from_mailbox("create", error))?;
    // A replayed Begin resumes the world it made: the evidence it seeds from
    // is the world's era, whatever era the replay named.
    let vault = match (vault, request.vault.as_deref(), existing.as_ref().and_then(|world| world.era.as_ref())) {
        (Some(seed), Some(profile), Some(era)) if era.id != seed.era.id => {
            Some(vaults.open(profile, Some(&era.id)).map_err(|error| stopped("vault", error))?)
        }
        (vault, _, _) => vault,
    };
    let world_id = match existing {
        Some(world) => world.world_id,
        None => {
            host.world
                .create(
                    CreateWorldIntent {
                        id: command_id,
                        title: request.title.clone(),
                        brief: brief.clone(),
                        human_subject_label: request.name,
                        narrative_persona_label: None,
                        operational_agent_label: None,
                        targets,
                        jurisdictions,
                        lens_weights: request.lenses.map_or_else(uniform_lens_weights, LensWeights::new),
                        era: vault.as_ref().map(|seed| seed.era.clone()),
                        detail_profile: None,
                    },
                    principal,
                )
                .await
                .map_err(|error| from_mailbox("create", error))?
                .world_id
        }
    };
    let world_key = serde_json::to_value(world_id)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| stopped("create", "the world id is not a string"))?;
    {
        let mut catalog = catalog.lock().await;
        if catalog.timeline(&timeline).is_none() {
            catalog
                .mint_timeline(
                    Some(WorldRecord {
                        world_id: world_key.clone(),
                        title: request.title,
                        owner,
                        snapshot_id: vault.as_ref().map(|seed| seed.snapshot_id.clone()),
                        created_at: Utc::now(),
                    }),
                    Timeline {
                        id: timeline.clone(),
                        world_id: world_key,
                        parent: None,
                    },
                )
                .map_err(|error| stopped("record", error))?;
        }
    }

    let draft = current(&host)
        .await
        .map_err(|error| from_mailbox("seed", error))?
        .is_some_and(|world| world.phase == WorldPhase::Draft);
    let reached = match (draft, vault) {
        (false, _) => "activated",
        (true, None) => {
            finish(&host, principal, key, world_id).await?;
            "activated"
        }
        (true, Some(vault)) => {
            let claimed = catalog
                .lock()
                .await
                .claim_seed(&timeline)
                .map_err(|error| stopped("record", error))?;
            if claimed {
                let story = (!brief.is_empty())
                    .then_some(brief)
                    .or_else(|| vault.premise.clone());
                let seed = Seed {
                    timeline: timeline.clone(),
                    host,
                    principal: principal.clone(),
                    key,
                    world_id,
                    evidence: vault.evidence,
                    brief: seed_brief(story),
                    catalog: catalog.clone(),
                    scale: scale.clone(),
                    permits: timelines.shared().permits.clone(),
                };
                supervise(seed);
            }
            "seeding"
        }
    };
    Ok(Begun { timeline, reached })
}

/// Approves and activates a Draft world, each a separate derived command.
async fn finish(
    host: &TimelineHost,
    principal: &VerifiedPrincipalEvidence,
    key: Uuid,
    world_id: ghostlight::WorldId,
) -> Result<(), BeginError> {
    // The deeds a table is made of are declared before the world opens, and
    // granted to every person the draft holds, the player included. A resumed
    // Begin finds them declared and goes on.
    let draft = current(host)
        .await
        .map_err(|error| from_mailbox("verbs", error))?
        .ok_or_else(|| stopped("verbs", "the world could not be read"))?;
    if !draft.affordances.iter().any(|entry| entry.entry.kind.0 == "attack") {
        let batch = crate::verbs::install(&draft).map_err(|error| stopped("verbs", error))?;
        host.world
            .submit_principal(
                PrincipalCommandIntent {
                    id: derived_step_id(key, "verbs")?,
                    world_id,
                    expected_revision: draft.revision,
                    body: CommandBody::AdmitPatch { answers: None, patch: batch.patch },
                },
                principal,
            )
            .await
            .map_err(|error| from_mailbox("verbs", error))?;
    }
    for (name, body) in [
        ("approve", CommandBody::ApproveDraft),
        ("activate", CommandBody::ActivateWorld),
    ] {
        let world = current(host)
            .await
            .map_err(|error| from_mailbox(name, error))?
            .ok_or_else(|| stopped(name, "the world could not be read"))?;
        host.world
            .submit_principal(
                PrincipalCommandIntent {
                    id: derived_step_id(key, name)?,
                    world_id,
                    expected_revision: world.revision,
                    body,
                },
                principal,
            )
            .await
            .map_err(|error| from_mailbox(name, error))?;
    }
    Ok(())
}

/// What a seed asks beyond people: the places they stand in. The kernel has no
/// place-scale target, so the ask rides in the seed's brief; a place is a
/// `declare_place` inside the `start` root, and the seed prompt already tells
/// the model where its people must stand.
const SEED_PLACES: &str = "Give the world somewhere to be, not only someone to meet: with declare_place, declare three to five places inside the start place (set each place's container to it): a market, a hall, a gate, a shrine, whatever this world's lore names. Stand each person at one of those places, spread across them, and let the people at a place be the ones who belong there. Do not put every person at the start place itself. Then join the places: with declare_route, declare a public route each way between every pair of places a person could walk between, from the market to the hall, from the hall to the gate, and so on, a few minutes each, so nobody is stranded and every place leads somewhere.";

/// The brief the seed sessions read: the player's story, or the vault's
/// premise, and always the ask for places.
fn seed_brief(story: Option<String>) -> Option<String> {
    Some(match story {
        Some(story) => format!("{story}\n\n{SEED_PLACES}"),
        None => SEED_PLACES.to_owned(),
    })
}

/// A vault Begin's background half: the seed sessions, then approval and
/// activation, then the first run-ahead sweep. Its outcome is the timeline's
/// persisted status.
struct Seed {
    timeline: String,
    host: Arc<TimelineHost>,
    principal: VerifiedPrincipalEvidence,
    key: Uuid,
    world_id: ghostlight::WorldId,
    evidence: Arc<dyn EvidenceSource>,
    brief: Option<String>,
    catalog: Arc<Mutex<Catalog>>,
    scale: Arc<Scale>,
    /// The pool every lane infers under, sized to the connector's per-caller
    /// quota. A seed that did not hold one of its permits would put its
    /// requests beside the pool's, and the surplus would be refused as over
    /// capacity.
    permits: Arc<tokio::sync::Semaphore>,
}

/// Retryable seed faults, such as a connector at capacity, are waited out this
/// many times, a growing pause apart, before the seed reports itself failed.
const SEED_RETRIES: u32 = 5;
const SEED_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 5 } else { 3_000 });

/// Runs a seed on its own task and watches it: a seed that panics ends
/// Failed, never Seeding forever.
fn supervise(seed: Seed) {
    let catalog = seed.catalog.clone();
    let timeline = seed.timeline.clone();
    tokio::spawn(async move {
        if let Err(error) = tokio::spawn(seed.run()).await {
            tracing::error!(%error, %timeline, "a seeded begin's task ended abnormally");
            let mut catalog = catalog.lock().await;
            if catalog.seed_status(&timeline) == Some(&SeedStatus::Seeding)
                && let Err(error) =
                    catalog.settle_seed(&timeline, Some(SeedStatus::Failed("seeding stopped unexpectedly".into())))
            {
                tracing::error!(%error, %timeline, "the failed seed could not be recorded");
            }
        }
    });
}

impl Seed {
    async fn run(self) {
        let outcome = self.seed_and_activate().await;
        let status = outcome.as_ref().err().map(|error| SeedStatus::Failed(error.to_string()));
        if let Err(error) = self.catalog.lock().await.settle_seed(&self.timeline, status) {
            tracing::error!(%error, timeline = %self.timeline, "a seed's outcome could not be recorded");
        }
        if let Err(error) = &outcome {
            tracing::warn!(%error, timeline = %self.timeline, "a seeded begin stopped");
            return;
        }
        run_ahead(&self.host, self.evidence.clone(), &self.scale).await;
    }

    async fn seed_and_activate(&self) -> Result<(), BeginError> {
        let runner = self.host.controllers.seeder(
            SeedPort::new(self.host.world.clone(), self.principal.clone()),
            self.evidence.clone(),
            self.brief.clone(),
        );
        // A retried sweep resumes the stored session: the connector replays a
        // completed request by its id, so asking again cannot spend twice.
        let mut retries = 0;
        loop {
            match runner.sweep(self.permits.clone(), self.scale.seed_sessions).await {
                Ok(_) => break,
                Err(error) if retries < SEED_RETRIES && is_retryable(&error) => {
                    retries += 1;
                    tracing::info!(%error, retries, timeline = %self.timeline, "a seed fault is retried");
                    tokio::time::sleep(SEED_RETRY_PAUSE * retries).await;
                }
                Err(error) => {
                    let reason = describe_seed_failure(&error);
                    tracing::warn!(%error, class = ?fault_class(&error), reason, timeline = %self.timeline, "seeding a world could not complete");
                    return Err(stopped("seed", reason));
                }
            }
        }
        // A seed that answered nothing leaves the Draft as it was: the world
        // is not activated empty, and the same key seeds it again.
        let world = current(&self.host)
            .await
            .map_err(|error| from_mailbox("seed", error))?
            .ok_or_else(|| stopped("seed", "the world could not be read"))?;
        if !world.scale_deficit.is_empty() && world.scale_deficit.iter().all(|row| row.qualified == 0) {
            return Err(stopped("seed", "seeding authored no one"));
        }
        // Genesis stands the player at the commons, which no seed populates.
        // Until Begin chooses a spawn, the player stands among the most
        // people the seed placed.
        SeedPort::new(self.host.world.clone(), self.principal.clone())
            .stand_first_person_among_people(derived_step_id(self.key, "spawn")?, self.world_id)
            .await
            .map_err(|error| from_mailbox("spawn", error))?;
        finish(&self.host, &self.principal, self.key, self.world_id).await
    }
}

fn seed_fault(error: &ControllerError) -> Option<&ghostlight::InferenceFault> {
    match error {
        ControllerError::Inference { source, .. } => Some(source),
        _ => None,
    }
}

fn fault_class(error: &ControllerError) -> Option<ghostlight::InferenceFaultClass> {
    seed_fault(error).map(ghostlight::InferenceFault::class)
}

fn is_retryable(error: &ControllerError) -> bool {
    seed_fault(error).is_some_and(|fault| fault.disposition() == ghostlight::InferenceFaultDisposition::Retryable)
}

/// A seed failure reaches the player as the model fault's own fixed words (a
/// bound, a refused model, a connector at capacity), never as the error's own
/// text, which can name this process's endpoints. A fault the port could not
/// type still says only that the model was not reached.
fn describe_seed_failure(error: &ControllerError) -> String {
    match error {
        ControllerError::Inference { source, .. } => format!("seeding stopped: {}", source.detail()),
        ControllerError::ProviderContract { .. } => "seeding could not reach the model".to_owned(),
        _ => "seeding could not complete".to_owned(),
    }
}

/// The weights of a request that states none: every lens at one.
fn uniform_lens_weights() -> LensWeights {
    LensWeights::new(Lens::ALL.into_iter().map(|lens| (lens, 1)).collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        play::tests::{ScriptedPort, output},
        timelines::Shared,
    };
    use ghostlight::ControllerModels;
    use tokio::sync::{Semaphore, mpsc};

    pub(crate) struct Rig {
        pub(crate) directory: tempfile::TempDir,
        pub(crate) catalog: Arc<Mutex<Catalog>>,
        pub(crate) timelines: Arc<Timelines>,
        pub(crate) port: Arc<ScriptedPort>,
        pub(crate) scale: Arc<Scale>,
        _fatal: mpsc::UnboundedReceiver<String>,
    }

    impl Rig {
        /// The timeline's persisted seed status, `None` when Ready.
        pub(crate) async fn status(&self, timeline: &str) -> Option<SeedStatus> {
            self.catalog.lock().await.seed_status(timeline).cloned()
        }
    }

    /// One catalog and one timeline registry over a scripted inference port.
    pub(crate) fn rig(script: Vec<ghostlight::InferenceOutput>) -> Rig {
        rig_over(ScriptedPort::new(script))
    }

    /// The same over a port that waits for the test to answer.
    pub(crate) fn deferred_rig() -> Rig {
        rig_over(ScriptedPort::deferred())
    }

    fn rig_over(port: Arc<ScriptedPort>) -> Rig {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        crate::state_layout::prepare_admitted_state_layout(&root).unwrap();
        let (fatal, receiver) = mpsc::unbounded_channel();
        let timelines = Timelines::new(
            root.clone(),
            Shared {
                inference: port.clone(),
                models: ControllerModels {
                    projector: "claude-sonnet-5-5".into(),
                    persona: "claude-sonnet-5-5".into(),
                    interpreter: "claude-haiku-5-5".into(),
                    operational_agent: "claude-haiku-5-5".into(),
                    elaborator: "claude-sonnet-5-5".into(),
                },
                play_model: "claude-sonnet-5-5".into(),
                permits: Arc::new(Semaphore::new(2)),
            },
            fatal,
        );
        Rig {
            catalog: Arc::new(Mutex::new(Catalog::open(root.join("catalog.cc")).unwrap())),
            timelines: Arc::new(timelines),
            port,
            scale: Arc::new(Scale::from_reader(|_| None)),
            directory,
            _fatal: receiver,
        }
    }

    pub(crate) fn principal(account: &str) -> VerifiedPrincipalEvidence {
        VerifiedPrincipalEvidence::new(account, Utc::now() + chrono::Duration::hours(4))
    }

    pub(crate) fn request(key: Uuid, vault: Option<&str>) -> BeginRequest {
        BeginRequest {
            key: key.to_string(),
            title: "Ashfall".into(),
            name: "Deru".into(),
            brief: Some("A cold harbor town.".into()),
            vault: vault.map(str::to_owned),
            era: None,
            lenses: None,
        }
    }

    /// A vault of one note, imported the way production imports one, so the
    /// seed and the elaborator read real snapshot receipts.
    pub(crate) struct OneVault {
        evidence: Arc<dyn EvidenceSource>,
        _vault: tempfile::TempDir,
    }

    pub(crate) const NOTE: &str = "The breakwater of Ashfall is haunted by gulls that remember every wreck.";

    impl OneVault {
        pub(crate) fn new() -> Self {
            let vault = tempfile::tempdir().unwrap();
            std::fs::write(vault.path().join("Ashfall.md"), format!("{NOTE}\n")).unwrap();
            let snapshot = ghostlight::VaultSnapshot::build(&ghostlight::VaultProfile {
                name: "delvehold".into(),
                root: vault.path().to_path_buf(),
                ..ghostlight::VaultProfile::default()
            })
            .unwrap();
            let evidence = ghostlight::VaultEvidenceSource::from_snapshot(&snapshot, "", &[]).unwrap();
            Self {
                evidence: Arc::new(evidence),
                _vault: vault,
            }
        }
    }

    /// The two eras the scripted vault offers; `a` is its default.
    pub(crate) fn scripted_eras() -> Vec<WorldEra> {
        [
            ("a", "The Thaw", "Ice still holds the harbor mouth shut."),
            ("b", "The Drowning", "The sea has taken the lower town."),
        ]
        .map(|(id, label, description)| WorldEra {
            id: id.into(),
            label: label.into(),
            description: description.into(),
        })
        .into()
    }

    impl Vaults for OneVault {
        fn offers(&self) -> Vec<VaultOffer> {
            vec![VaultOffer { name: "delvehold".into(), default_era: "a".into(), eras: scripted_eras() }]
        }

        fn open(&self, profile: &str, era: Option<&str>) -> anyhow::Result<VaultSeed> {
            anyhow::ensure!(profile == "delvehold", "unknown profile");
            let era = era.unwrap_or("a");
            let era = scripted_eras()
                .into_iter()
                .find(|candidate| candidate.id == era)
                .ok_or_else(|| anyhow::anyhow!("no such era"))?;
            Ok(VaultSeed {
                snapshot_id: "feedface".into(),
                evidence: self.evidence.clone(),
                premise: Some("A cold harbor, from the vault.".into()),
                era,
            })
        }

        fn evidence(&self, snapshot_id: &str, _: Option<&str>) -> anyhow::Result<Arc<dyn EvidenceSource>> {
            anyhow::ensure!(snapshot_id == "feedface", "unknown snapshot");
            Ok(self.evidence.clone())
        }
    }

    /// An empty catalog: every Begin in a test that wants no vault.
    pub(crate) struct NoVaults;

    impl Vaults for NoVaults {
        fn offers(&self) -> Vec<VaultOffer> {
            Vec::new()
        }

        fn open(&self, profile: &str, _: Option<&str>) -> anyhow::Result<VaultSeed> {
            anyhow::bail!("vault profile `{profile}` is not configured")
        }

        fn evidence(&self, _: &str, _: Option<&str>) -> anyhow::Result<Arc<dyn EvidenceSource>> {
            anyhow::bail!("no snapshots")
        }
    }

    pub(crate) fn one_vault() -> Arc<dyn Vaults> {
        Arc::new(OneVault::new())
    }

    /// Calls the seed session answers with: a patch declaring `handles` as
    /// people under the `start` root, each with a controller, the Speak entry,
    /// a position and a goal.
    pub(crate) fn author(receipt: &str, world: &WorldSnapshot, handles: &[&str]) -> ghostlight::InferenceOutput {
        let root = world.places.iter().find(|place| place.label == "Ashfall").unwrap().id;
        let speak = world.affordances.iter().find(|entry| entry.entry.kind.0 == "speak").unwrap().id;
        let (root, speak) = (serde_json::to_value(root).unwrap(), serde_json::to_value(speak).unwrap());
        let mut calls = Vec::new();
        for handle in handles {
            calls.push((
                "declare_subject",
                serde_json::json!({
                    "handle": handle,
                    "label": format!("Gull-keeper {handle}"),
                    "kind": "person",
                    "controller": {"type": "narrative_persona"},
                    "affordances": [{"ref": "existing", "value": speak}],
                    "position": {"ref": "existing", "value": root},
                }),
            ));
            calls.push((
                "create_commitment",
                serde_json::json!({
                    "subject": {"ref": "draft", "value": handle},
                    "counterparty": null,
                    "kind": "goal",
                    "due": 600,
                    "period": null,
                    "checks": [],
                    "statement": "Keep the harbor lamps lit through the winter.",
                }),
            ));
        }
        calls.push(("submit", serde_json::json!({})));
        output(
            receipt,
            calls
                .into_iter()
                .enumerate()
                .map(|(index, (name, arguments))| ghostlight::InferenceEvent::ToolCall {
                    call_id: format!("call-{index}"),
                    name: name.to_owned(),
                    arguments: arguments.to_string(),
                })
                .collect(),
        )
    }

    /// One seed session that declares a `Hall` inside the root and stands
    /// `handles` there.
    fn author_in_hall(receipt: &str, world: &WorldSnapshot, handles: &[&str]) -> ghostlight::InferenceOutput {
        let root = world.places.iter().find(|place| place.label == "Ashfall").unwrap().id;
        let speak = world.affordances.iter().find(|entry| entry.entry.kind.0 == "speak").unwrap().id;
        let (root, speak) = (serde_json::to_value(root).unwrap(), serde_json::to_value(speak).unwrap());
        let mut calls = vec![(
            "declare_place",
            serde_json::json!({"handle": "hall", "label": "Hall", "container": {"ref": "existing", "value": root}}),
        )];
        for handle in handles {
            calls.push((
                "declare_subject",
                serde_json::json!({
                    "handle": handle,
                    "label": format!("Gull-keeper {handle}"),
                    "kind": "person",
                    "controller": {"type": "narrative_persona"},
                    "affordances": [{"ref": "existing", "value": speak}],
                    "position": {"ref": "draft", "value": "hall"},
                }),
            ));
            calls.push((
                "create_commitment",
                serde_json::json!({
                    "subject": {"ref": "draft", "value": handle},
                    "counterparty": null,
                    "kind": "goal",
                    "due": 600,
                    "period": null,
                    "checks": [],
                    "statement": "Keep the harbor lamps lit through the winter.",
                }),
            ));
        }
        calls.push(("submit", serde_json::json!({})));
        output(
            receipt,
            calls
                .into_iter()
                .enumerate()
                .map(|(index, (name, arguments))| ghostlight::InferenceEvent::ToolCall {
                    call_id: format!("call-{index}"),
                    name: name.to_owned(),
                    arguments: arguments.to_string(),
                })
                .collect(),
        )
    }

    /// Everything the model was shown in one request, as the request's own
    /// serialization: purpose, instructions and input.
    fn prompt_text(request: &ghostlight::InferenceRequest) -> String {
        serde_json::to_string(request).unwrap()
    }

    pub(crate) async fn eventually<T>(mut probe: impl AsyncFnMut() -> Option<T>) -> T {
        for _ in 0..400 {
            if let Some(found) = probe().await {
                return found;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("the awaited state never came");
    }

    async fn begin_vault(rig: &Rig, key: Uuid) -> Begun {
        let request = BeginRequest { brief: None, ..request(key, Some("delvehold")) };
        begin(&rig.catalog, &rig.timelines, &OneVault::new(), &rig.scale, &principal("alice"), request)
            .await
            .unwrap()
    }

    /// Spec test: with the defaults a vault Begin has a deficit before it
    /// seeds, a Person row under `start` of target 8, and returns before the
    /// seed has asked the model anything.
    #[tokio::test]
    async fn a_vault_begin_returns_at_once_with_a_deficit_to_seed() {
        let rig = deferred_rig();
        let begun = begin_vault(&rig, Uuid::new_v4()).await;
        assert_eq!(begun.reached, "seeding");
        assert_eq!(rig.status(&begun.timeline).await, Some(SeedStatus::Seeding));
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        let world = host.world.snapshot().await.unwrap();
        assert_eq!(world.phase, WorldPhase::Draft);
        let person = world
            .scale_deficit
            .iter()
            .find(|row| row.kind == SubjectKind::Person)
            .expect("a Person row exists only under a declared jurisdiction");
        assert_eq!((person.target, person.deficit), (8, 8));
        assert!(world.scale_deficit.iter().any(|row| row.kind == SubjectKind::Institution && row.target == 2));
        assert!(world.scale_deficit.iter().any(|row| row.kind == SubjectKind::Population && row.target == 1));
        assert!(world.places.iter().any(|place| place.label == "Ashfall"), "the root is the title");
        assert_eq!(
            rig.catalog.lock().await.owned_timeline("alice", &begun.timeline).unwrap().1.snapshot_id.as_deref(),
            Some("feedface")
        );
    }

    /// Spec test: seeding calls the model with the vault's evidence behind it,
    /// commits qualifying people, activates, and the status reads Ready; the
    /// remaining deficit is then answered in Active under the run-ahead bound,
    /// the elaborator reading the same snapshot.
    #[tokio::test]
    async fn a_seeded_begin_commits_people_activates_and_runs_ahead_on_the_snapshot() {
        let rig = deferred_rig();
        let begun = begin_vault(&rig, Uuid::new_v4()).await;
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        let draft = host.world.snapshot().await.unwrap();
        rig.port.push(Ok(author("seed-1", &draft, &["a", "b"])));
        rig.port.push(Ok(author("seed-2", &draft, &["c", "d"])));

        let world = eventually(async || {
            let world = host.world.snapshot().await.unwrap();
            (world.phase == WorldPhase::Active && rig.status(&begun.timeline).await.is_none()).then_some(world)
        })
        .await;
        let person = world.scale_deficit.iter().find(|row| row.kind == SubjectKind::Person).unwrap();
        assert_eq!((person.target, person.qualified, person.deficit), (8, 4, 4));
        let seed = rig.port.seen_requests();
        assert!(
            seed.iter().take(2).all(|request| prompt_text(request).contains("Elaboration")),
            "two seed sessions asked the model"
        );
        assert!(
            prompt_text(&seed[0]).contains("A cold harbor, from the vault.") && prompt_text(&seed[0]).contains("declare_place"),
            "the vault's premise stood in for the missing brief"
        );

        // Run-ahead: the Active world's elaborator sits on the nonzero `start`
        // row, and what it is shown is the snapshot's own receipt.
        eventually(async || {
            rig.port
                .seen_requests()
                .into_iter()
                .skip(2)
                .find(|request| prompt_text(request).contains(NOTE))
        })
        .await;
        // The sweep spent in its own post-turn window of the timeline's ledger,
        // in the elaboration lane alone: the request on the wire holds its bound.
        let window = ghostlight::RunId::new(&format!("window-{}", host.world.snapshot().await.unwrap().revision)).unwrap();
        let spent = host.background.lane_spent(&window).unwrap();
        assert!(spent.elaboration > 0, "the window reserved the elaborator's call");
        assert_eq!(spent.wave, 0);
    }

    /// A window whose elaboration allowance is nothing holds no elaborator call:
    /// the sweep is refused at the window's port, before a provider is called,
    /// and the lane's ledger stays empty.
    #[tokio::test]
    async fn an_exhausted_elaboration_allowance_refuses_the_sweep_before_the_provider() {
        let mut rig = deferred_rig();
        rig.scale = Arc::new(Scale { window: LaneTokens { wave: u64::MAX, elaboration: 0 }, ..(*rig.scale).clone() });
        let begun = begin_vault(&rig, Uuid::new_v4()).await;
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        let draft = host.world.snapshot().await.unwrap();
        rig.port.push(Ok(author("seed-1", &draft, &["a", "b"])));
        rig.port.push(Ok(author("seed-2", &draft, &["c", "d"])));
        eventually(async || {
            let world = host.world.snapshot().await.unwrap();
            (world.phase == WorldPhase::Active && rig.status(&begun.timeline).await.is_none()).then_some(())
        })
        .await;
        eventually(async || rig.port.seen_requests().into_iter().skip(2).find(|request| prompt_text(request).contains(NOTE))).await;
        let revision = host.world.snapshot().await.unwrap().revision;
        let window = ghostlight::RunId::new(&format!("window-{revision}")).unwrap();
        assert_eq!(host.background.lane_spent(&window).unwrap(), LaneTokens { wave: 0, elaboration: 0 });
    }

    /// Genesis stands the player at the commons, which no seed populates: a
    /// seeded Begin moves them to the most populated seeded place, with no way
    /// back to the empty commons left open.
    #[tokio::test]
    async fn a_seeded_begin_stands_the_player_among_the_people_the_seed_placed() {
        let rig = deferred_rig();
        let begun = begin_vault(&rig, Uuid::new_v4()).await;
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        let draft = host.world.snapshot().await.unwrap();
        rig.port.push(Ok(author_in_hall("seed-1", &draft, &["a", "b"])));
        rig.port.push(Ok(author("seed-2", &draft, &["c"])));

        let status = eventually(async || {
            let status = rig.status(&begun.timeline).await;
            (status != Some(SeedStatus::Seeding)).then_some(status)
        })
        .await;
        assert_eq!(status, None, "the seed settles Ready");
        let world = host.world.snapshot().await.unwrap();
        assert_eq!(world.phase, WorldPhase::Active);
        let player = world.subjects.iter().find(|subject| subject.label == "Deru").unwrap();
        assert_eq!(world.standing_place(player.id), Some("Hall"), "the player stands in the hall");
        let others = world.subjects.iter().filter(|s| s.id != player.id && world.standing_place(s.id) == Some("Hall")).count();
        assert_eq!(others, 2, "with the two people placed there");
    }

    /// Spec test: a seed fault reads Failed with the fault's own fixed words,
    /// so a bound refusal surfaces as itself and not as "could not reach the
    /// model"; the world stays a Draft and the same key seeds it again.
    #[tokio::test]
    async fn a_seed_fault_reads_failed_and_the_same_key_seeds_again() {
        let rig = deferred_rig();
        let key = Uuid::new_v4();
        let begun = begin_vault(&rig, key).await;
        rig.port.push(Err("the request exceeds the connector's payload bound"));
        let status = eventually(async || match rig.status(&begun.timeline).await {
            Some(SeedStatus::Failed(reason)) => Some(reason),
            _ => None,
        })
        .await;
        assert_eq!(status, "the begin stopped at its seed step: seeding stopped: the request exceeds the connector's payload bound");
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        assert_eq!(host.world.snapshot().await.unwrap().phase, WorldPhase::Draft);

        let again = begin_vault(&rig, key).await;
        assert_eq!((again.timeline.as_str(), again.reached), (begun.timeline.as_str(), "seeding"));
        assert_eq!(rig.status(&begun.timeline).await, Some(SeedStatus::Seeding));
    }

    /// A connector at capacity is the connector asking to be tried later: the
    /// seed waits and asks again, and the world seeds and activates.
    #[tokio::test]
    async fn a_seed_waits_out_a_connector_at_capacity() {
        let rig = deferred_rig();
        let begun = begin_vault(&rig, Uuid::new_v4()).await;
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        let draft = host.world.snapshot().await.unwrap();
        rig.port.push_answer(Err(ghostlight::InferenceFault::retryable("the connector refused the request: at capacity")));
        rig.port.push(Ok(author("seed-1", &draft, &["a", "b"])));
        rig.port.push(Ok(author("seed-2", &draft, &["c", "d"])));
        eventually(async || {
            let world = host.world.snapshot().await.unwrap();
            (world.phase == WorldPhase::Active && rig.status(&begun.timeline).await.is_none()).then_some(())
        })
        .await;
    }

    /// The seed asks for places as well as people, in the brief every seed
    /// session reads, whether the story is the player's or the vault's.
    #[test]
    fn the_seed_brief_always_asks_for_places() {
        for story in [Some("A cold harbor town.".to_owned()), None] {
            let brief = seed_brief(story.clone()).unwrap();
            assert!(brief.contains("declare_place") && brief.contains("three to five"), "{brief}");
            if let Some(story) = story {
                assert!(brief.starts_with(&story), "the story comes first");
            }
        }
    }

    /// A seed that commits no one leaves the world a Draft and reads Failed:
    /// the world is never activated empty.
    #[tokio::test]
    async fn a_seed_that_authored_no_one_fails_and_the_world_stays_a_draft() {
        let rig = deferred_rig();
        let begun = begin_vault(&rig, Uuid::new_v4()).await;
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        let draft = host.world.snapshot().await.unwrap();
        rig.port.push(Ok(author("seed-1", &draft, &[])));
        rig.port.push(Ok(author("seed-2", &draft, &[])));
        let reason = eventually(async || match rig.status(&begun.timeline).await {
            Some(SeedStatus::Failed(reason)) => Some(reason),
            _ => None,
        })
        .await;
        assert!(reason.contains("authored no one"), "{reason}");
        assert_eq!(host.world.snapshot().await.unwrap().phase, WorldPhase::Draft);
    }

    struct PanickingEvidence;

    #[async_trait::async_trait]
    impl EvidenceSource for PanickingEvidence {
        async fn retrieve(
            &self,
            _: &ghostlight::EvidenceQuery,
        ) -> Result<Vec<ghostlight::EvidenceReceipt>, ghostlight::EvidenceError> {
            panic!("the evidence source panicked");
        }
    }

    /// A seed task that panics ends Failed, never Seeding forever, and the
    /// same key may seed again.
    #[tokio::test]
    async fn a_seed_that_panics_reads_failed_not_seeding() {
        let rig = deferred_rig();
        let begun = begin_vault(&rig, Uuid::new_v4()).await;
        let (timeline, host) = (begun.timeline.clone(), rig.timelines.host(&begun.timeline).await.unwrap());
        // The begun seed is waiting on the model; end it, then run a seed
        // that panics under the same supervision.
        rig.port.push(Err("down"));
        eventually(async || matches!(rig.status(&timeline).await, Some(SeedStatus::Failed(_))).then_some(())).await;
        assert!(rig.catalog.lock().await.claim_seed(&timeline).unwrap());
        supervise(Seed {
            timeline: timeline.clone(),
            principal: principal("alice"),
            key: Uuid::new_v4(),
            world_id: host.world.snapshot().await.unwrap().world_id,
            evidence: Arc::new(PanickingEvidence),
            brief: None,
            catalog: rig.catalog.clone(),
            scale: rig.scale.clone(),
            permits: rig.timelines.shared().permits.clone(),
            host,
        });
        let reason = eventually(async || match rig.status(&timeline).await {
            Some(SeedStatus::Failed(reason)) => Some(reason),
            _ => None,
        })
        .await;
        assert!(reason.contains("unexpectedly"), "{reason}");
    }

    /// The owner's brief is the seed's brief; the vault's premise is only what
    /// stands in when there is none.
    #[tokio::test]
    async fn the_owners_brief_outranks_the_vaults_premise() {
        let rig = deferred_rig();
        let begun = begin(&rig.catalog, &rig.timelines, &OneVault::new(), &rig.scale, &principal("alice"), request(Uuid::new_v4(), Some("delvehold")))
            .await
            .unwrap();
        assert_eq!(begun.reached, "seeding");
        let seen = eventually(async || rig.port.seen_requests().into_iter().next()).await;
        let prompt = prompt_text(&seen);
        assert!(prompt.contains("A cold harbor town."), "the owner's brief");
        assert!(!prompt.contains("A cold harbor, from the vault."), "not the premise");
    }

    #[tokio::test]
    async fn begin_without_a_profile_activates_unseeded_and_asks_no_model() {
        let rig = rig(vec![]);
        let begun = begin(&rig.catalog, &rig.timelines, &NoVaults, &rig.scale, &principal("alice"), request(Uuid::new_v4(), None))
            .await
            .unwrap();
        assert_eq!(begun.reached, "activated");
        assert!(rig.port.seen_requests().is_empty());
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        let world = host.world.snapshot().await.unwrap();
        assert_eq!(world.phase, WorldPhase::Active);
        assert!(world.scale_deficit.is_empty(), "an unseeded Begin states no targets");
        assert!(world.affordances.iter().any(|entry| entry.entry.kind.0 == "attack"), "the verbs are declared at Begin");
        assert_eq!(rig.status(&begun.timeline).await, None);
        let catalog = rig.catalog.lock().await;
        assert_eq!(catalog.owned_timeline("alice", &begun.timeline).unwrap().1.snapshot_id, None);
    }

    #[tokio::test]
    async fn an_unknown_profile_refuses_the_begin_before_anything_is_made() {
        let rig = rig(vec![]);
        let error = begin(&rig.catalog, &rig.timelines, &OneVault::new(), &rig.scale, &principal("alice"), request(Uuid::new_v4(), Some("nowhere")))
            .await
            .err()
            .unwrap();
        assert_eq!(error.step, "vault");
        assert!(rig.catalog.lock().await.timelines_of("alice").is_empty());
        assert!(rig.timelines.opened().await.is_empty());
    }

    #[tokio::test]
    async fn replaying_a_begin_key_returns_the_same_timeline_and_makes_no_second_world() {
        let rig = rig(vec![]);
        let alice = principal("alice");
        let key = Uuid::new_v4();
        let first = begin(&rig.catalog, &rig.timelines, &NoVaults, &rig.scale, &alice, request(key, None)).await.unwrap();
        let again = begin(&rig.catalog, &rig.timelines, &NoVaults, &rig.scale, &alice, request(key, None)).await.unwrap();
        assert_eq!(first.timeline, again.timeline);
        assert_eq!(rig.catalog.lock().await.timelines_of("alice").len(), 1);
    }

    #[tokio::test]
    async fn another_players_replay_of_a_begin_key_is_refused() {
        let rig = rig(vec![]);
        let key = Uuid::new_v4();
        begin(&rig.catalog, &rig.timelines, &NoVaults, &rig.scale, &principal("alice"), request(key, None)).await.unwrap();
        let error = begin(&rig.catalog, &rig.timelines, &NoVaults, &rig.scale, &principal("mallory"), request(key, None))
            .await
            .err()
            .unwrap();
        assert_eq!(error.step, "key");
        assert!(rig.catalog.lock().await.timelines_of("mallory").is_empty());
    }

    /// The scale a Begin states and the bound a trigger spends under, with the
    /// env override that moves each.
    #[test]
    fn the_scale_defaults_and_overrides() {
        let scale = Scale::from_reader(|_| None);
        assert_eq!(scale.targets[&SubjectKind::Person], 8);
        assert_eq!(scale.targets[&SubjectKind::Institution], 2);
        assert_eq!(scale.targets[&SubjectKind::Population], 1);
        assert_eq!((scale.seed_sessions, scale.sweep_sessions, scale.sweep_permits), (2, 4, 2));
        let moved = Scale::from_reader(|name| {
            match name {
                "GHOSTLIGHT_BEGIN_PERSON_TARGET" => Some("12"),
                "GHOSTLIGHT_BEGIN_SEED_SESSIONS" => Some("3"),
                "GHOSTLIGHT_SWEEP_SESSIONS" => Some("junk"),
                "GHOSTLIGHT_SWEEP_PERMITS" => Some("0"),
                _ => None,
            }
            .map(str::to_owned)
        });
        assert_eq!(moved.targets[&SubjectKind::Person], 12);
        assert_eq!(moved.seed_sessions, 3);
        assert_eq!(moved.sweep_sessions, 4, "an unreadable override is the default");
        assert_eq!(moved.sweep_permits, 1, "a sweep always holds at least one permit");
    }

    async fn begin_with(rig: &Rig, request: BeginRequest) -> Result<Begun, BeginError> {
        begin(&rig.catalog, &rig.timelines, &OneVault::new(), &rig.scale, &principal("alice"), request).await
    }

    async fn world_of(rig: &Rig, timeline: &str) -> WorldSnapshot {
        rig.timelines.host(timeline).await.unwrap().world.snapshot().await.unwrap()
    }

    /// Spec test: Begin on era `b` pins it in the world, and both the seed
    /// request and a later Active elaboration request carry era b's label and
    /// description and never era a's.
    #[tokio::test]
    async fn a_begin_pins_its_era_and_every_elaboration_lane_reads_it() {
        let rig = deferred_rig();
        let begun = begin_with(&rig, BeginRequest { era: Some("b".into()), ..request(Uuid::new_v4(), Some("delvehold")) })
            .await
            .unwrap();
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        let draft = host.world.snapshot().await.unwrap();
        assert_eq!(draft.era.as_ref().map(|era| era.id.as_str()), Some("b"));
        rig.port.push(Ok(author("seed-1", &draft, &["a", "b"])));
        rig.port.push(Ok(author("seed-2", &draft, &["c", "d"])));
        eventually(async || {
            let world = host.world.snapshot().await.unwrap();
            (world.phase == WorldPhase::Active && rig.status(&begun.timeline).await.is_none()).then_some(())
        })
        .await;
        let active = eventually(async || {
            rig.port.seen_requests().into_iter().skip(2).find(|request| prompt_text(request).contains(NOTE))
        })
        .await;
        let seed = rig.port.seen_requests().into_iter().next().unwrap();
        for request in [seed, active] {
            let text = prompt_text(&request);
            assert!(text.contains("The Drowning") && text.contains("The sea has taken the lower town"), "{text}");
            assert!(!text.contains("Ice still holds"), "era a's description reached a lane pinned to b");
        }
        assert_eq!(world_of(&rig, &begun.timeline).await.era.unwrap().id, "b");
    }

    /// Spec test: no era is the profile's default, and replaying the key with
    /// another era resumes the same timeline with the era unchanged.
    #[tokio::test]
    async fn the_default_era_is_pinned_and_a_replay_cannot_change_it() {
        let rig = deferred_rig();
        let key = Uuid::new_v4();
        let first = begin_vault(&rig, key).await;
        assert_eq!(world_of(&rig, &first.timeline).await.era.unwrap().id, "a");
        let again = begin_with(&rig, BeginRequest { era: Some("b".into()), ..request(key, Some("delvehold")) })
            .await
            .unwrap();
        assert_eq!(again.timeline, first.timeline);
        assert_eq!(world_of(&rig, &again.timeline).await.era.unwrap().id, "a", "write-once");
    }

    /// Spec test: an era the vault does not list refuses the whole Begin, and
    /// so does an era with no vault.
    #[tokio::test]
    async fn an_unknown_era_refuses_whole() {
        let rig = deferred_rig();
        let unknown = begin_with(&rig, BeginRequest { era: Some("zz".into()), ..request(Uuid::new_v4(), Some("delvehold")) })
            .await
            .err()
            .unwrap();
        assert_eq!(unknown.step, "vault");
        let eraless = begin(
            &rig.catalog,
            &rig.timelines,
            &NoVaults,
            &rig.scale,
            &principal("alice"),
            BeginRequest { era: Some("a".into()), ..request(Uuid::new_v4(), None) },
        )
        .await
        .err()
        .unwrap();
        assert_eq!(eraless.step, "request");
        assert!(rig.catalog.lock().await.timelines_of("alice").is_empty(), "nothing was made");
        assert!(rig.port.seen_requests().is_empty(), "no model call");
    }

    /// Spec test: the lens weights a Begin states are the world's, omitted
    /// lenses are one each, and weights that never draw refuse and make no
    /// world.
    #[tokio::test]
    async fn the_lens_weights_a_begin_states_reach_the_world() {
        let rig = deferred_rig();
        let stated = BTreeMap::from([(Lens::Charter, 3), (Lens::Veil, 3), (Lens::Hearth, 3)]);
        let begun = begin_with(&rig, BeginRequest { lenses: Some(stated), ..request(Uuid::new_v4(), Some("delvehold")) })
            .await
            .unwrap();
        let weights = world_of(&rig, &begun.timeline).await.lens_weights;
        for lens in Lens::ALL {
            let expected = if matches!(lens, Lens::Charter | Lens::Veil | Lens::Hearth) { 3 } else { 0 };
            assert_eq!(weights.get(lens), expected, "{lens:?}");
        }
        let omitted = begin_vault(&rig, Uuid::new_v4()).await;
        let weights = world_of(&rig, &omitted.timeline).await.lens_weights;
        assert!(Lens::ALL.into_iter().all(|lens| weights.get(lens) == 1));

        let before = rig.catalog.lock().await.timelines_of("alice").len();
        let never = BTreeMap::from(Lens::ALL.map(|lens| (lens, 0)));
        let refused = begin_with(&rig, BeginRequest { lenses: Some(never), ..request(Uuid::new_v4(), Some("delvehold")) }).await;
        assert!(refused.is_err());
        assert_eq!(rig.catalog.lock().await.timelines_of("alice").len(), before, "no world was recorded");
    }
}
