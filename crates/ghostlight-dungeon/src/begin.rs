//! Begin: the one step that makes a world and its root timeline.
//!
//! The player gives a title, a name, an optional brief and an optional vault
//! profile. Begin creates the world through the kernel, records the world and
//! its root timeline in the catalog, seeds from the vault snapshot when a
//! profile was chosen, then approves and activates. With no profile the world
//! activates unseeded. Every kernel command is a separate command with a
//! derived id, so replaying the same key resumes where the last attempt
//! stopped and never repeats what the kernel already committed.

use crate::{
    catalog::{Catalog, Timeline, WorldRecord, timeline_id},
    timelines::{TimelineHost, Timelines},
};
use chrono::Utc;
use ghostlight::{
    CommandBody, CommandId, ControllerError, CreateWorldIntent, EvidenceSource, Lens, LensWeights,
    MailboxError, PrincipalCommandIntent, SeedPort, VerifiedPrincipalEvidence, WorldPhase,
    WorldSnapshot,
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::Mutex;
use uuid::Uuid;

/// Seeding sessions Begin may spend before approving. Each session is one
/// model round trip, so this is the credit bound of a Begin.
const BEGIN_SEED_SESSIONS: usize = 8;

/// A vault snapshot ready to seed from: its content id and the evidence
/// source that reads only that snapshot.
pub(crate) struct VaultSeed {
    pub(crate) snapshot_id: String,
    pub(crate) evidence: Arc<dyn EvidenceSource>,
}

/// The vault profiles a player may choose at Begin. Opening one yields the
/// snapshot to seed from.
pub(crate) trait Vaults: Send + Sync {
    fn names(&self) -> Vec<String>;
    fn open(&self, profile: &str) -> anyhow::Result<VaultSeed>;
}

/// No profile is configured: every Begin activates unseeded. Cut 1c replaces
/// this with the snapshot-backed profile catalog once vault import lands.
pub(crate) struct NoVaults;

impl Vaults for NoVaults {
    fn names(&self) -> Vec<String> {
        Vec::new()
    }

    fn open(&self, profile: &str) -> anyhow::Result<VaultSeed> {
        anyhow::bail!("vault profile `{profile}` is not configured")
    }
}

pub(crate) struct BeginRequest {
    /// The client's idempotency key, a uuid.
    pub(crate) key: String,
    pub(crate) title: String,
    /// What the player is called in the world.
    pub(crate) name: String,
    pub(crate) brief: Option<String>,
    pub(crate) vault: Option<String>,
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
    catalog: &Mutex<Catalog>,
    timelines: &Timelines,
    vaults: &dyn Vaults,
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
    let vault = match request.vault.as_deref() {
        Some(profile) => Some(vaults.open(profile).map_err(|error| stopped("vault", error))?),
        None => None,
    };
    let host = timelines
        .host(&timeline)
        .await
        .map_err(|error| stopped("open", error))?;

    let brief = request.brief.unwrap_or_default();
    let world_id = match current(&host).await.map_err(|error| from_mailbox("create", error))? {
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
                        targets: BTreeMap::new(),
                        jurisdictions: Vec::new(),
                        lens_weights: uniform_lens_weights(),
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

    let mut reached = "created";
    if let Some(world) = current(&host).await.map_err(|error| from_mailbox("seed", error))?
        && world.phase == WorldPhase::Draft
    {
        if let Some(vault) = vault {
            let runner = host.controllers.seeder(
                SeedPort::new(host.world.clone(), principal.clone()),
                vault.evidence,
                (!brief.is_empty()).then_some(brief),
            );
            runner.sweep(BEGIN_SEED_SESSIONS).await.map_err(|error| {
                tracing::warn!(%error, "seeding a world could not complete");
                stopped("seed", describe_seed_failure(&error))
            })?;
            reached = "seeded";
        }
        for (name, body, done) in [
            ("approve", CommandBody::ApproveDraft, "approved"),
            ("activate", CommandBody::ActivateWorld, "activated"),
        ] {
            let world = current(&host)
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
            reached = done;
        }
    } else {
        reached = "activated";
    }
    Ok(Begun { timeline, reached })
}

/// A seed failure reaches the player as a category, never as the error's own
/// text, which can name this process's endpoints.
fn describe_seed_failure(error: &ControllerError) -> &'static str {
    match error {
        ControllerError::Inference { .. } | ControllerError::ProviderContract { .. } => {
            "seeding could not reach the model"
        }
        _ => "seeding could not complete",
    }
}

/// Dungeon policy for a world created before Session Zero's sliders exist.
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
        _fatal: mpsc::UnboundedReceiver<String>,
    }

    /// One catalog and one timeline registry over a scripted inference port.
    pub(crate) fn rig(script: Vec<ghostlight::InferenceOutput>) -> Rig {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        crate::state_layout::prepare_admitted_state_layout(&root).unwrap();
        let port = ScriptedPort::new(script);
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
        }
    }

    struct OneVault;

    struct EmptyEvidence;

    #[async_trait::async_trait]
    impl EvidenceSource for EmptyEvidence {
        async fn retrieve(
            &self,
            _query: &ghostlight::EvidenceQuery,
        ) -> Result<Vec<ghostlight::EvidenceReceipt>, ghostlight::EvidenceError> {
            Ok(Vec::new())
        }
    }

    impl Vaults for OneVault {
        fn names(&self) -> Vec<String> {
            vec!["delvehold".into()]
        }

        fn open(&self, profile: &str) -> anyhow::Result<VaultSeed> {
            anyhow::ensure!(profile == "delvehold", "unknown profile");
            Ok(VaultSeed {
                snapshot_id: "vault-snapshot:feedface".into(),
                evidence: Arc::new(EmptyEvidence),
            })
        }
    }

    pub(crate) fn one_vault() -> Arc<dyn Vaults> {
        Arc::new(OneVault)
    }

    #[tokio::test]
    async fn begin_with_a_profile_binds_the_snapshot_seeds_and_activates() {
        let rig = rig(vec![output("seed-1", vec![])]);
        let alice = principal("alice");
        let begun = begin(&rig.catalog, &rig.timelines, &OneVault, &alice, request(Uuid::new_v4(), Some("delvehold")))
            .await
            .unwrap();
        assert_eq!(begun.reached, "activated");
        let catalog = rig.catalog.lock().await;
        let (timeline, world) = catalog.owned_timeline("alice", &begun.timeline).unwrap();
        assert_eq!(world.snapshot_id.as_deref(), Some("vault-snapshot:feedface"));
        assert!(timeline.parent.is_none());
        assert_eq!(catalog.player("alice").unwrap().timeline.as_deref(), Some(begun.timeline.as_str()));
        drop(catalog);
        // The seed went through the seed lane: the scripted model was asked,
        // on the elaborator's model, before the world activated.
        let seen = rig.port.seen_requests();
        assert!(!seen.is_empty(), "seeding must have called the model");
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        assert_eq!(host.world.snapshot().await.unwrap().phase, WorldPhase::Active);
    }

    #[tokio::test]
    async fn begin_without_a_profile_activates_unseeded_and_asks_no_model() {
        let rig = rig(vec![]);
        let begun = begin(&rig.catalog, &rig.timelines, &NoVaults, &principal("alice"), request(Uuid::new_v4(), None))
            .await
            .unwrap();
        assert_eq!(begun.reached, "activated");
        assert!(rig.port.seen_requests().is_empty());
        let catalog = rig.catalog.lock().await;
        assert_eq!(catalog.owned_timeline("alice", &begun.timeline).unwrap().1.snapshot_id, None);
    }

    #[tokio::test]
    async fn an_unknown_profile_refuses_the_begin_before_anything_is_made() {
        let rig = rig(vec![]);
        let error = begin(&rig.catalog, &rig.timelines, &OneVault, &principal("alice"), request(Uuid::new_v4(), Some("nowhere")))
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
        let first = begin(&rig.catalog, &rig.timelines, &NoVaults, &alice, request(key, None)).await.unwrap();
        let again = begin(&rig.catalog, &rig.timelines, &NoVaults, &alice, request(key, None)).await.unwrap();
        assert_eq!(first.timeline, again.timeline);
        assert_eq!(rig.catalog.lock().await.timelines_of("alice").len(), 1);
    }

    #[tokio::test]
    async fn another_players_replay_of_a_begin_key_is_refused() {
        let rig = rig(vec![]);
        let key = Uuid::new_v4();
        begin(&rig.catalog, &rig.timelines, &NoVaults, &principal("alice"), request(key, None)).await.unwrap();
        let error = begin(&rig.catalog, &rig.timelines, &NoVaults, &principal("mallory"), request(key, None))
            .await
            .err()
            .unwrap();
        assert_eq!(error.step, "key");
        assert!(rig.catalog.lock().await.timelines_of("mallory").is_empty());
    }

    #[tokio::test]
    async fn a_seed_failure_stops_the_begin_without_leaking_the_error_text() {
        // An exhausted scripted port faults with its own detail.
        let rig = rig(vec![]);
        let error = begin(&rig.catalog, &rig.timelines, &OneVault, &principal("alice"), request(Uuid::new_v4(), Some("delvehold")))
            .await
            .err()
            .unwrap();
        assert_eq!(error.step, "seed");
        assert!(!error.cause.contains("scripted port exhausted"), "{}", error.cause);
        // The world exists and is still a Draft; the same key resumes it.
        let catalog = rig.catalog.lock().await;
        let timeline = catalog.timelines_of("alice")[0].0.id.clone();
        drop(catalog);
        let host = rig.timelines.host(&timeline).await.unwrap();
        assert_eq!(host.world.snapshot().await.unwrap().phase, WorldPhase::Draft);
    }
}
