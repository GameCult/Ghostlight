//! The production vault catalog: the profiles production serves, over the
//! snapshots an operator import left in the store.
//!
//! The daemon never reads a vault directory. `VaultSnapshot::build` is the
//! only reader of one, and it runs in the `import-vault` command; what lives
//! here is a read of the store the import wrote: which snapshot a profile last
//! produced, and that snapshot's evidence.

use crate::begin::{VaultSeed, Vaults};
use anyhow::{Context, bail};
use ghostlight::{
    EvidenceSource, SnapshotId, VaultEvidenceSource, VaultError, VaultSnapshot,
    production_profile, production_vault_names,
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
    /// A snapshot's evidence, loaded once: every turn's run-ahead sweep asks
    /// for it again.
    evidence: Mutex<HashMap<String, Arc<dyn EvidenceSource>>>,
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

impl Vaults for SnapshotVaults {
    fn names(&self) -> Vec<String> {
        production_vault_names()
            .filter(|name| self.imported(name).is_ok())
            .map(str::to_owned)
            .collect()
    }

    fn open(&self, profile: &str) -> anyhow::Result<VaultSeed> {
        if !production_vault_names().any(|name| name == profile) {
            bail!("vault profile `{profile}` is not one this server serves");
        }
        let id = self
            .imported(profile)
            .map_err(|_| anyhow::anyhow!("vault profile `{profile}` has not been imported"))?;
        let snapshot = VaultSnapshot::load(&self.store, &id)
            .map_err(|error| anyhow::anyhow!("vault profile `{profile}`: {error}"))?;
        let evidence: Arc<dyn EvidenceSource> =
            Arc::new(VaultEvidenceSource::from_snapshot(&snapshot, "").context("the snapshot holds no evidence")?);
        self.evidence
            .lock()
            .unwrap()
            .insert(id.to_string(), evidence.clone());
        Ok(VaultSeed {
            snapshot_id: id.to_string(),
            evidence,
            premise: snapshot.premise(),
        })
    }

    fn evidence(&self, snapshot_id: &str) -> anyhow::Result<Arc<dyn EvidenceSource>> {
        if let Some(held) = self.evidence.lock().unwrap().get(snapshot_id) {
            return Ok(held.clone());
        }
        let id = SnapshotId::parse(snapshot_id).context("the snapshot id is not an id")?;
        let snapshot = VaultSnapshot::load(&self.store, &id)
            .map_err(|error| anyhow::anyhow!("snapshot {snapshot_id}: {error}"))?;
        let evidence: Arc<dyn EvidenceSource> =
            Arc::new(VaultEvidenceSource::from_snapshot(&snapshot, "").context("the snapshot holds no evidence")?);
        self.evidence
            .lock()
            .unwrap()
            .insert(snapshot_id.to_owned(), evidence.clone());
        Ok(evidence)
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
            let error = vaults.evidence(&bad).err().expect("refused").to_string();
            assert!(error.contains("not an id"), "{bad}: {error}");
        }
        assert!(vaults.evidence(&id).is_ok());
    }

    #[test]
    fn it_lists_the_imported_profiles_and_opens_the_recorded_snapshot() {
        let (_state, vaults, id) = imported_avatar();
        assert_eq!(vaults.names(), ["avatar"]);
        let seed = vaults.open("avatar").unwrap();
        assert_eq!(seed.snapshot_id, id);
        assert_eq!(seed.premise.as_deref(), Some("A river city under a spirit sky."));
        assert!(vaults.evidence(&id).is_ok());
    }

    #[test]
    fn a_profile_never_imported_is_refused_by_name_and_so_is_a_stranger() {
        let (_state, vaults, _) = imported_avatar();
        let never = vaults.open("zyphos").err().unwrap().to_string();
        assert!(never.contains("`zyphos` has not been imported"), "{never}");
        let stranger = vaults.open("../avatar").err().unwrap().to_string();
        assert!(stranger.contains("is not one this server serves"), "{stranger}");
        assert!(vaults.evidence("not-an-id").is_err());
    }

    /// The daemon side is a read of the store alone: with the vault directory
    /// gone the profile still opens.
    #[test]
    fn opening_a_profile_reads_the_store_and_never_the_vault() {
        let (_state, vaults, _) = imported_avatar();
        // `imported_avatar` dropped its vault directory already.
        assert!(vaults.open("avatar").is_ok());
    }
}
