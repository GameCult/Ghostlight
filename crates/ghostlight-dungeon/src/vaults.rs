//! The production vault catalog: the profiles production serves, over the
//! snapshots an operator import left in the store.
//!
//! The daemon never reads a vault directory. `VaultSnapshot::build` is the
//! only reader of one, and it runs in the `import-vault` command; what lives
//! here is a read of the store the import wrote: which snapshot a profile last
//! produced, and that snapshot's evidence.

use crate::begin::{VaultOffer, VaultSeed, Vaults};
use anyhow::{Context, bail};
use ghostlight::{
    EvidenceSource, SnapshotId, VaultEra, VaultEvidenceSource, VaultError, VaultSnapshot, WorldEra,
    production_eras, production_profile, production_vault_names,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// The snapshot store, under the state root.
pub(crate) const SNAPSHOT_DIRECTORY: &str = "snapshots";

/// The directory the host keeps its vault copies in; the importer roots every
/// production profile under it.
pub(crate) const VAULT_BASE_ENVIRONMENT: &str = "GHOSTLIGHT_VAULT_BASE";

pub(crate) struct SnapshotVaults {
    store: PathBuf,
    /// A snapshot's evidence for one era, loaded once: every turn's run-ahead
    /// sweep asks for it again. Cache only; the era is the world's.
    evidence: Mutex<HashMap<(String, String), Arc<dyn EvidenceSource>>>,
}

impl SnapshotVaults {
    pub(crate) fn new(state_root: &Path) -> Self {
        Self {
            store: state_root.join(SNAPSHOT_DIRECTORY),
            evidence: Mutex::new(HashMap::new()),
        }
    }

    fn imported(&self, profile: &str) -> Result<SnapshotId, VaultError> {
        VaultSnapshot::current_id(&self.store, profile)
    }
}

/// The evidence of `snapshot` for `era`, which withholds the era's paths; a
/// world with no era withholds nothing.
fn evidence_for(snapshot: &VaultSnapshot, era: Option<&VaultEra>) -> anyhow::Result<Arc<dyn EvidenceSource>> {
    let evidence = VaultEvidenceSource::from_snapshot(snapshot, "", era.map_or(&[], |era| era.withhold))
        .context("the snapshot holds no evidence")?;
    Ok(Arc::new(evidence))
}

impl Vaults for SnapshotVaults {
    fn offers(&self) -> Vec<VaultOffer> {
        production_vault_names()
            .filter(|name| self.imported(name).is_ok())
            .filter_map(|name| {
                let (eras, default) = production_eras(name)?;
                Some(VaultOffer {
                    name: name.to_owned(),
                    default_era: default.to_owned(),
                    eras: eras.iter().map(world_era).collect(),
                })
            })
            .collect()
    }

    fn open(&self, profile: &str, era: Option<&str>) -> anyhow::Result<VaultSeed> {
        let Some((eras, default)) = production_eras(profile) else {
            bail!("vault profile `{profile}` is not one this server serves");
        };
        let wanted = era.unwrap_or(default);
        let chosen = eras
            .iter()
            .find(|candidate| candidate.id == wanted)
            .with_context(|| format!("vault profile `{profile}` has no era `{wanted}`"))?;
        let id = self
            .imported(profile)
            .map_err(|_| anyhow::anyhow!("vault profile `{profile}` has not been imported"))?;
        let snapshot = VaultSnapshot::load(&self.store, &id)
            .map_err(|error| anyhow::anyhow!("vault profile `{profile}`: {error}"))?;
        let evidence = evidence_for(&snapshot, Some(chosen))?;
        self.evidence
            .lock()
            .unwrap()
            .insert((id.to_string(), chosen.id.to_owned()), evidence.clone());
        Ok(VaultSeed {
            snapshot_id: id.to_string(),
            evidence,
            premise: snapshot.premise(),
            era: world_era(chosen),
        })
    }

    fn evidence(&self, snapshot_id: &str, era: Option<&str>) -> anyhow::Result<Arc<dyn EvidenceSource>> {
        let key = (snapshot_id.to_owned(), era.unwrap_or_default().to_owned());
        if let Some(held) = self.evidence.lock().unwrap().get(&key) {
            return Ok(held.clone());
        }
        let id = SnapshotId::parse(snapshot_id).context("the snapshot id is not an id")?;
        let snapshot = VaultSnapshot::load(&self.store, &id)
            .map_err(|error| anyhow::anyhow!("snapshot {snapshot_id}: {error}"))?;
        let name = &snapshot.profile().name;
        let chosen = match era {
            None => None,
            Some(era) => Some(
                production_eras(name)
                    .and_then(|(eras, _)| eras.iter().find(|candidate| candidate.id == era))
                    .with_context(|| format!("vault profile `{name}` has no era `{era}`"))?,
            ),
        };
        let evidence = evidence_for(&snapshot, chosen)?;
        self.evidence.lock().unwrap().insert(key, evidence.clone());
        Ok(evidence)
    }
}

fn world_era(era: &VaultEra) -> WorldEra {
    WorldEra {
        id: era.id.to_owned(),
        label: era.label.to_owned(),
        description: era.description.to_owned(),
    }
}

/// `ghostlight-dungeon import-vault --state-root PATH PROFILE`: the one reader
/// of a vault directory. Builds the production profile of `profile` rooted
/// under `$GHOSTLIGHT_VAULT_BASE`, stores the snapshot and records it as the
/// profile's current import. Prints the snapshot id.
pub(crate) fn import(state_root: &Path, profile: &str) -> anyhow::Result<String> {
    let base = std::env::var_os(VAULT_BASE_ENVIRONMENT)
        .map(PathBuf::from)
        .with_context(|| format!("{VAULT_BASE_ENVIRONMENT} is required"))?;
    let Some(profile) = production_profile(profile, &base) else {
        bail!("vault profile `{profile}` is not one this server serves");
    };
    let store = state_root.join(SNAPSHOT_DIRECTORY);
    let snapshot = VaultSnapshot::build(&profile).map_err(|error| anyhow::anyhow!("{error}"))?;
    snapshot
        .import_into(&store)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    snapshot
        .record_current(&store)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(format!("{} notes={} id={}", profile.name, snapshot.note_count(), snapshot.id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// An imported snapshot of a tiny Avatar vault under a state root.
    fn imported_avatar() -> (tempfile::TempDir, SnapshotVaults, String) {
        let state = tempfile::tempdir().unwrap();
        let vault = tempfile::tempdir().unwrap();
        write(vault.path(), "Avatar/index.md", "A river city under a spirit sky.\n");
        write(vault.path(), "Avatar/Places/Harbor.md", "The harbor of the river city.\n");
        let profile = production_profile("avatar", vault.path()).unwrap();
        let snapshot = VaultSnapshot::build(&profile).unwrap();
        let store = state.path().join(SNAPSHOT_DIRECTORY);
        snapshot.import_into(&store).unwrap();
        snapshot.record_current(&store).unwrap();
        let id = snapshot.id().to_string();
        let vaults = SnapshotVaults::new(state.path());
        (state, vaults, id)
    }

    /// The id gate keeps a stored id from naming another path: a short hex
    /// string and a long non-hex one are both refused before any path is built.
    #[test]
    fn a_stored_snapshot_id_that_is_not_an_id_is_refused_before_a_path_is_built() {
        let (_state, vaults, id) = imported_avatar();
        for bad in ["abc".to_owned(), format!("../{}", &id[3..]), id.to_uppercase()] {
            let error = vaults.evidence(&bad, Some("rda-return")).err().expect("refused").to_string();
            assert!(error.contains("not an id"), "{bad}: {error}");
        }
        assert!(vaults.evidence(&id, Some("rda-return")).is_ok());
    }

    #[test]
    fn it_lists_the_imported_profiles_and_opens_the_recorded_snapshot() {
        let (_state, vaults, id) = imported_avatar();
        assert_eq!(vaults.offers().iter().map(|offer| offer.name.as_str()).collect::<Vec<_>>(), ["avatar"]);
        let seed = vaults.open("avatar", None).unwrap();
        assert_eq!(seed.snapshot_id, id);
        assert_eq!(seed.premise.as_deref(), Some("A river city under a spirit sky."));
        assert_eq!(seed.era.id, "rda-return", "an omitted era is the profile's default");
        assert!(vaults.evidence(&id, Some("rda-return")).is_ok());
        assert!(vaults.evidence(&id, Some("no-such-era")).is_err());
    }

    #[test]
    fn a_profile_never_imported_is_refused_by_name_and_so_is_a_stranger() {
        let (_state, vaults, _) = imported_avatar();
        let never = vaults.open("zyphos", None).err().unwrap().to_string();
        assert!(never.contains("`zyphos` has not been imported"), "{never}");
        let stranger = vaults.open("../avatar", None).err().unwrap().to_string();
        assert!(stranger.contains("is not one this server serves"), "{stranger}");
        assert!(vaults.evidence("not-an-id", Some("rda-return")).is_err());
    }

    /// The daemon side is a read of the store alone: with the vault directory
    /// gone the profile still opens.
    #[test]
    fn opening_a_profile_reads_the_store_and_never_the_vault() {
        let (_state, vaults, _) = imported_avatar();
        // `imported_avatar` dropped its vault directory already.
        assert!(vaults.open("avatar", None).is_ok());
    }

    /// A pre-Elysium Aetheria world never sees the Post-Elysium folder, in the
    /// seed's evidence or in the evidence reopened for run-ahead; a
    /// post-Elysium world does.
    #[tokio::test]
    async fn a_pre_elysium_world_never_sees_the_post_elysium_folder() {
        use ghostlight::EvidenceQuery;
        let state = tempfile::tempdir().unwrap();
        let vault = tempfile::tempdir().unwrap();
        write(vault.path(), "AetheriaLore/Aetheria/Worldbuilding/Post-Elysium/Aether.md", "The aether answers espers.\n");
        write(vault.path(), "AetheriaLore/Aetheria/Worldbuilding/Pre-Elysium/Collapse.md", "The grid fails.\n");
        let snapshot = VaultSnapshot::build(&production_profile("aetheria", vault.path()).unwrap()).unwrap();
        let store = state.path().join(SNAPSHOT_DIRECTORY);
        snapshot.import_into(&store).unwrap();
        snapshot.record_current(&store).unwrap();
        let id = snapshot.id().to_string();
        let vaults = SnapshotVaults::new(state.path());
        let aether = EvidenceQuery { referents: vec!["Aether".into()] };

        let seed = vaults.open("aetheria", None).unwrap();
        assert_eq!(seed.era.id, "pre-elysium", "late Sol is the default");
        assert!(seed.evidence.retrieve(&aether).await.unwrap().is_empty(), "the seed's evidence");
        let reopened = vaults.evidence(&id, Some("pre-elysium")).unwrap();
        assert!(reopened.retrieve(&aether).await.unwrap().is_empty(), "run-ahead's evidence");

        let after = vaults.open("aetheria", Some("post-elysium")).unwrap();
        assert!(!after.evidence.retrieve(&aether).await.unwrap().is_empty());
        assert!(vaults.open("aetheria", Some("nowhen")).is_err());
    }
}

