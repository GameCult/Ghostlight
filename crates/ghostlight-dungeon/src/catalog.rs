//! The catalog: which worlds exist, which timelines belong to them, and where
//! each player is standing.
//!
//! The kernel owns world state and `PlayTable` owns turns; this store owns only
//! the rows that say which store belongs to whom. One row holds all three
//! tables, written by compare-and-swap, so a world record and its root
//! timeline can never be seen apart.

use anyhow::{Context, bail, ensure};
use chrono::{DateTime, Utc};
use cultcache_rs::{CacheBackingStore, CultCacheEnvelope, OwnedRedbMessagePackBackingStore};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};
use uuid::Uuid;

pub(crate) const STORE_TYPE: &str = "ghostlight.dungeon_catalog.v1";
const STORE_KEY: &str = "primary";

/// A world and who may play it. `snapshot_id` is the vault snapshot the world
/// was seeded from, `None` for a world that began unseeded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorldRecord {
    pub(crate) world_id: String,
    pub(crate) title: String,
    pub(crate) owner: String,
    pub(crate) snapshot_id: Option<String>,
    pub(crate) created_at: DateTime<Utc>,
}

/// One playable line of a world. A fork records `(parent timeline, commit)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Timeline {
    pub(crate) id: String,
    pub(crate) world_id: String,
    pub(crate) parent: Option<(String, String)>,
}

/// Where a timeline's seed stands. A timeline with no entry is Ready: it
/// began unseeded, or its seed finished. The entry is persisted with the
/// timeline so a restart cannot turn a Draft into a playable world.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SeedStatus {
    Seeding,
    Failed(String),
}

/// A player's one pointer: which timeline they are in, and where they mean to
/// go next. Keyed by principal, so every device of one player reads the same.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlayerSession {
    pub(crate) principal: String,
    pub(crate) timeline: Option<String>,
    pub(crate) destination: Option<String>,
}


/// A Dungeon account: minted here, linked to the external identities Heimdall
/// authenticates. Heimdall holds no accounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Account {
    pub(crate) account_id: String,
    pub(crate) identities: Vec<String>,
    pub(crate) created_at: DateTime<Utc>,
}

/// Why a sign-in got no account.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SignInRefusal {
    #[error("this sign-in has no account and no live invite")]
    NoInvite,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogState {
    worlds: BTreeMap<String, WorldRecord>,
    timelines: BTreeMap<String, Timeline>,
    players: BTreeMap<String, PlayerSession>,
    accounts: BTreeMap<String, Account>,
    /// External identity (a Heimdall account id) to Dungeon account id.
    identities: BTreeMap<String, String>,
    /// Unconsumed invites: sha256 of the token to its expiry. Only the hash is kept.
    invites: BTreeMap<String, DateTime<Utc>>,
    /// Seeds that are not Ready, by timeline. Absent in a catalog that has
    /// never held one, so older catalogs keep their canonical encoding.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    seeds: BTreeMap<String, SeedStatus>,
}

pub(crate) struct Catalog {
    store: OwnedRedbMessagePackBackingStore,
    row: CultCacheEnvelope,
    state: CatalogState,
}

/// `timeline:<uuid>`: the only shape that names a timeline, so the id can be a
/// directory name without ever carrying a path.
pub(crate) fn timeline_id(uuid: Uuid) -> String {
    format!("timeline:{}", uuid.hyphenated())
}

/// The directory name a timeline id maps to, or `None` for anything that is
/// not exactly `timeline:<canonical uuid>`.
pub(crate) fn timeline_directory_name(id: &str) -> Option<String> {
    let uuid = Uuid::parse_str(id.strip_prefix("timeline:")?).ok()?;
    (timeline_id(uuid) == id).then(|| uuid.hyphenated().to_string())
}

impl Catalog {
    pub(crate) fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let store = OwnedRedbMessagePackBackingStore::new(path.as_ref())?;
        store
            .validate_path_identity()
            .context("catalog store path identity is invalid")?;
        let rows = store.pull_all()?;
        let (row, state) = match rows.as_slice() {
            [] => {
                let state = CatalogState::default();
                let row = envelope(&state)?;
                ensure!(
                    store.compare_and_swap_batch(&[], vec![row.clone()])?,
                    "catalog store changed during initialization"
                );
                (row, state)
            }
            [row]
                if row.r#type == STORE_TYPE
                    && row.key == STORE_KEY
                    && row.schema_id.as_deref() == Some(STORE_TYPE) =>
            {
                let state: CatalogState =
                    rmp_serde::from_slice(&row.payload).context("catalog state is corrupt")?;
                ensure!(
                    rmp_serde::to_vec_named(&state)? == row.payload,
                    "catalog state is not canonical"
                );
                (row.clone(), state)
            }
            _ => bail!("catalog store contains foreign records"),
        };
        Ok(Self { store, row, state })
    }

    pub(crate) fn validate_custody(&self) -> anyhow::Result<()> {
        self.store
            .validate_path_identity()
            .context("catalog store path identity changed")
    }

    fn commit(&mut self, next: CatalogState) -> anyhow::Result<()> {
        let next_row = envelope(&next)?;
        let swapped = self
            .store
            .compare_and_swap_batch(std::slice::from_ref(&self.row), vec![next_row.clone()]);
        ensure!(
            matches!(swapped, Ok(true)),
            "catalog commit outcome is uncertain; sole ownership was lost"
        );
        self.row = next_row;
        self.state = next;
        Ok(())
    }

    /// The one function that makes a timeline. Begin passes the new world's
    /// record beside its root timeline; a fork passes `None` and a parent. The
    /// player's pointer moves to the new timeline in the same write.
    pub(crate) fn mint_timeline(
        &mut self,
        new_world: Option<WorldRecord>,
        timeline: Timeline,
    ) -> anyhow::Result<()> {
        ensure!(
            timeline_directory_name(&timeline.id).is_some(),
            "timeline id is not canonical"
        );
        ensure!(
            !self.state.timelines.contains_key(&timeline.id),
            "timeline already exists"
        );
        let mut next = self.state.clone();
        let owner = match new_world {
            Some(record) => {
                ensure!(
                    record.world_id == timeline.world_id && timeline.parent.is_none(),
                    "a new world's first timeline is its root"
                );
                ensure!(
                    !next.worlds.contains_key(&record.world_id),
                    "world record already exists"
                );
                let owner = record.owner.clone();
                next.worlds.insert(record.world_id.clone(), record);
                owner
            }
            None => {
                let (parent, _) = timeline
                    .parent
                    .as_ref()
                    .context("a timeline in an existing world names its parent")?;
                let parent = next.timelines.get(parent).context("parent timeline is unknown")?;
                ensure!(parent.world_id == timeline.world_id, "fork crosses worlds");
                next.worlds
                    .get(&timeline.world_id)
                    .context("world record is unknown")?
                    .owner
                    .clone()
            }
        };
        let player = next
            .players
            .entry(owner.clone())
            .or_insert_with(|| PlayerSession {
                principal: owner,
                timeline: None,
                destination: None,
            });
        player.timeline = Some(timeline.id.clone());
        next.timelines.insert(timeline.id.clone(), timeline);
        self.commit(next)
    }

    /// Mints a single-use invite and returns its token, the only time it is
    /// visible. The catalog keeps its hash and expiry.
    pub(crate) fn mint_invite(&mut self, now: DateTime<Utc>, ttl: chrono::Duration) -> anyhow::Result<String> {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let mut next = self.state.clone();
        next.invites.retain(|_, expires| *expires > now);
        next.invites.insert(token_hash(&token), now + ttl);
        self.commit(next)?;
        Ok(token)
    }

    /// Whether `token` names an invite that is live at `now`. Read-only: it
    /// spends nothing, so a begin can ask it before Heimdall is.
    pub(crate) fn invite_is_live(&self, token: &str, now: DateTime<Utc>) -> bool {
        self.hash_is_live(&token_hash(token), now)
    }

    fn hash_is_live(&self, hash: &str, now: DateTime<Utc>) -> bool {
        self.state.invites.get(hash).is_some_and(|expires| *expires > now)
    }

    /// The account an authenticated external identity lands on. A known
    /// identity reaches its account, on any device. An unknown one needs a
    /// live invite, which is consumed in the same write that creates the
    /// account and binds the identity. No account and no live invite: refused,
    /// never enrolled. Returns the account's principal key, the identity the
    /// account was first created from.
    pub(crate) fn sign_in(
        &mut self,
        identity: &str,
        invite: Option<&str>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Result<String, SignInRefusal>> {
        if let Some(account) = self.state.identities.get(identity) {
            let account = &self.state.accounts[account];
            return Ok(Ok(account.identities[0].clone()));
        }
        let Some(hash) = invite.map(token_hash).filter(|hash| self.hash_is_live(hash, now)) else {
            return Ok(Err(SignInRefusal::NoInvite));
        };
        let mut next = self.state.clone();
        next.invites.remove(&hash);
        next.invites.retain(|_, expires| *expires > now);
        let account_id = format!("account:{}", Uuid::new_v4());
        next.identities.insert(identity.to_owned(), account_id.clone());
        next.accounts.insert(
            account_id.clone(),
            Account {
                account_id,
                identities: vec![identity.to_owned()],
                created_at: now,
            },
        );
        self.commit(next)?;
        Ok(Ok(identity.to_owned()))
    }

    /// Links a second external identity to the account `principal` names.
    /// Test-only until a second-identity link is a designed feature.
    #[cfg(test)]
    pub(crate) fn link_identity(&mut self, principal: &str, identity: &str) -> anyhow::Result<()> {
        let account_id = self.state.identities[principal].clone();
        let mut next = self.state.clone();
        next.identities.insert(identity.to_owned(), account_id.clone());
        next.accounts.get_mut(&account_id).unwrap().identities.push(identity.to_owned());
        self.commit(next)
    }

    pub(crate) fn timeline(&self, id: &str) -> Option<&Timeline> {
        self.state.timelines.get(id)
    }

    /// The seed status of a timeline, `None` when it is Ready.
    pub(crate) fn seed_status(&self, timeline: &str) -> Option<&SeedStatus> {
        self.state.seeds.get(timeline)
    }

    /// Claims the seed of `timeline`, durably; false when one is running.
    pub(crate) fn claim_seed(&mut self, timeline: &str) -> anyhow::Result<bool> {
        if self.state.seeds.get(timeline) == Some(&SeedStatus::Seeding) {
            return Ok(false);
        }
        self.settle_seed(timeline, Some(SeedStatus::Seeding))?;
        Ok(true)
    }

    /// Records where a seed stands; `None` is Ready.
    pub(crate) fn settle_seed(&mut self, timeline: &str, status: Option<SeedStatus>) -> anyhow::Result<()> {
        let mut next = self.state.clone();
        match status {
            Some(status) => next.seeds.insert(timeline.to_owned(), status),
            None => next.seeds.remove(timeline),
        };
        self.commit(next)
    }

    /// Marks every seed still Seeding as Failed. A seed runs only inside the
    /// process that claimed it, so one still Seeding at startup was cut off
    /// by a restart. Returns how many.
    pub(crate) fn fail_interrupted_seeds(&mut self) -> anyhow::Result<usize> {
        let mut next = self.state.clone();
        let mut count = 0;
        for status in next.seeds.values_mut().filter(|status| **status == SeedStatus::Seeding) {
            *status = SeedStatus::Failed("seeding was interrupted by a restart".into());
            count += 1;
        }
        if count > 0 {
            self.commit(next)?;
        }
        Ok(count)
    }

    pub(crate) fn world(&self, world_id: &str) -> Option<&WorldRecord> {
        self.state.worlds.get(world_id)
    }

    /// The timeline and its world, only if `principal` owns the world.
    pub(crate) fn owned_timeline(
        &self,
        principal: &str,
        id: &str,
    ) -> Option<(&Timeline, &WorldRecord)> {
        let timeline = self.state.timelines.get(id)?;
        let world = self.state.worlds.get(&timeline.world_id)?;
        (world.owner == principal).then_some((timeline, world))
    }

    pub(crate) fn timelines_of(&self, principal: &str) -> Vec<(&Timeline, &WorldRecord)> {
        self.state
            .timelines
            .values()
            .filter_map(|timeline| {
                let world = self.state.worlds.get(&timeline.world_id)?;
                (world.owner == principal).then_some((timeline, world))
            })
            .collect()
    }

    pub(crate) fn player(&self, principal: &str) -> Option<&PlayerSession> {
        self.state.players.get(principal)
    }

    /// Moves the player's pointer to a timeline they own.
    pub(crate) fn set_current(&mut self, principal: &str, timeline: &str) -> anyhow::Result<()> {
        ensure!(
            self.owned_timeline(principal, timeline).is_some(),
            "that timeline is not this player's"
        );
        let mut next = self.state.clone();
        next.players
            .entry(principal.to_owned())
            .or_insert_with(|| PlayerSession {
                principal: principal.to_owned(),
                timeline: None,
                destination: None,
            })
            .timeline = Some(timeline.to_owned());
        self.commit(next)
    }
}

fn envelope(state: &CatalogState) -> anyhow::Result<CultCacheEnvelope> {
    Ok(CultCacheEnvelope {
        key: STORE_KEY.into(),
        r#type: STORE_TYPE.into(),
        payload: rmp_serde::to_vec_named(state)?,
        stored_at: Utc::now().to_rfc3339(),
        schema_id: Some(STORE_TYPE.into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(world: &str, owner: &str) -> WorldRecord {
        WorldRecord {
            world_id: world.into(),
            title: "t".into(),
            owner: owner.into(),
            snapshot_id: Some("vault-snapshot:abc".into()),
            created_at: Utc::now(),
        }
    }

    fn root(world: &str) -> Timeline {
        Timeline {
            id: timeline_id(Uuid::new_v4()),
            world_id: world.into(),
            parent: None,
        }
    }

    #[test]
    fn a_timeline_id_is_a_directory_name_or_nothing() {
        let good = timeline_id(Uuid::new_v4());
        assert!(timeline_directory_name(&good).is_some());
        for bad in [
            "timeline:../../etc",
            "timeline:",
            "../timeline:00000000-0000-4000-8000-000000000000",
            "timeline:00000000-0000-4000-8000-000000000000/..",
            "timeline:00000000000040008000000000000000",
            "timeline:00000000-0000-4000-8000-00000000000A",
        ] {
            assert!(timeline_directory_name(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_restart_reads_back_what_begin_wrote() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.cc");
        let line = root("w1");
        {
            let mut catalog = Catalog::open(&path).unwrap();
            catalog.mint_timeline(Some(record("w1", "alice")), line.clone()).unwrap();
        }
        let catalog = Catalog::open(&path).unwrap();
        assert_eq!(catalog.timeline(&line.id), Some(&line));
        assert_eq!(catalog.world("w1").unwrap().snapshot_id.as_deref(), Some("vault-snapshot:abc"));
        assert_eq!(catalog.player("alice").unwrap().timeline.as_deref(), Some(line.id.as_str()));
    }

    #[test]
    fn only_the_owner_reaches_a_timeline() {
        let directory = tempfile::tempdir().unwrap();
        let mut catalog = Catalog::open(directory.path().join("catalog.cc")).unwrap();
        let line = root("w1");
        catalog.mint_timeline(Some(record("w1", "alice")), line.clone()).unwrap();
        assert!(catalog.owned_timeline("alice", &line.id).is_some());
        assert!(catalog.owned_timeline("mallory", &line.id).is_none());
        assert!(catalog.timelines_of("mallory").is_empty());
        assert!(catalog.set_current("mallory", &line.id).is_err());
    }


    /// A seed's status is part of the catalog row: it survives a reopen, and a
    /// seed still Seeding when the process starts again reads Failed, never
    /// Ready.
    #[test]
    fn a_seed_status_persists_and_a_restart_fails_a_running_seed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.cc");
        {
            let mut catalog = Catalog::open(&path).unwrap();
            assert!(catalog.claim_seed("timeline:a").unwrap());
            assert!(!catalog.claim_seed("timeline:a").unwrap(), "one seed at a time");
            catalog.settle_seed("timeline:b", Some(SeedStatus::Failed("no model".into()))).unwrap();
        }
        let mut catalog = Catalog::open(&path).unwrap();
        assert_eq!(catalog.seed_status("timeline:a"), Some(&SeedStatus::Seeding));
        assert_eq!(catalog.fail_interrupted_seeds().unwrap(), 1);
        assert!(matches!(catalog.seed_status("timeline:a"), Some(SeedStatus::Failed(reason)) if reason.contains("restart")));
        assert_eq!(catalog.seed_status("timeline:b"), Some(&SeedStatus::Failed("no model".into())));
        assert_eq!(catalog.fail_interrupted_seeds().unwrap(), 0);
        assert!(catalog.claim_seed("timeline:a").unwrap(), "a failed seed may be claimed again");
        catalog.settle_seed("timeline:a", None).unwrap();
        catalog.settle_seed("timeline:b", None).unwrap();
        drop(catalog);
        assert_eq!(Catalog::open(&path).unwrap().seed_status("timeline:a"), None);
    }
    #[test]
    fn a_fork_is_minted_by_the_same_function_and_must_name_a_real_parent() {
        let directory = tempfile::tempdir().unwrap();
        let mut catalog = Catalog::open(directory.path().join("catalog.cc")).unwrap();
        let first = root("w1");
        catalog.mint_timeline(Some(record("w1", "alice")), first.clone()).unwrap();
        let fork = Timeline {
            id: timeline_id(Uuid::new_v4()),
            world_id: "w1".into(),
            parent: Some((first.id.clone(), "commit-1".into())),
        };
        catalog.mint_timeline(None, fork.clone()).unwrap();
        assert_eq!(catalog.player("alice").unwrap().timeline.as_deref(), Some(fork.id.as_str()));
        let orphan = Timeline {
            id: timeline_id(Uuid::new_v4()),
            world_id: "w1".into(),
            parent: Some(("timeline:00000000-0000-4000-8000-000000000000".into(), "c".into())),
        };
        assert!(catalog.mint_timeline(None, orphan).is_err());
        assert!(catalog.mint_timeline(None, root("w1")).is_err());
    }
}

fn token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

#[cfg(test)]
mod sign_in_tests {
    use super::*;
    use chrono::Duration;

    fn catalog() -> (tempfile::TempDir, Catalog) {
        let directory = tempfile::tempdir().unwrap();
        let catalog = Catalog::open(directory.path().join("catalog.cc")).unwrap();
        (directory, catalog)
    }

    #[test]
    fn an_invite_is_single_use() {
        let (_d, mut catalog) = catalog();
        let now = Utc::now();
        let token = catalog.mint_invite(now, Duration::hours(1)).unwrap();
        assert!(catalog.sign_in("google:deru", Some(&token), now).unwrap().is_ok());
        // The same invite for a second, different identity is spent.
        assert_eq!(
            catalog.sign_in("google:other", Some(&token), now).unwrap(),
            Err(SignInRefusal::NoInvite)
        );
    }

    #[test]
    fn an_expired_invite_is_refused() {
        let (_d, mut catalog) = catalog();
        let now = Utc::now();
        let token = catalog.mint_invite(now, Duration::hours(1)).unwrap();
        let later = now + Duration::hours(2);
        assert_eq!(
            catalog.sign_in("google:deru", Some(&token), later).unwrap(),
            Err(SignInRefusal::NoInvite)
        );
        assert!(catalog.state.accounts.is_empty());
    }

    #[test]
    fn no_account_and_no_invite_is_refused_and_enrols_nobody() {
        let (_d, mut catalog) = catalog();
        let now = Utc::now();
        assert_eq!(catalog.sign_in("google:deru", None, now).unwrap(), Err(SignInRefusal::NoInvite));
        assert_eq!(
            catalog.sign_in("google:deru", Some("not-a-token"), now).unwrap(),
            Err(SignInRefusal::NoInvite)
        );
        assert!(catalog.state.accounts.is_empty());
    }

    #[test]
    fn the_same_identity_on_a_second_device_lands_on_the_same_account_without_an_invite() {
        let (directory, mut catalog) = catalog();
        let now = Utc::now();
        let token = catalog.mint_invite(now, Duration::hours(1)).unwrap();
        let first = catalog.sign_in("google:deru", Some(&token), now).unwrap().unwrap();
        let second = catalog.sign_in("google:deru", None, now).unwrap().unwrap();
        assert_eq!(first, second);
        assert_eq!(catalog.state.accounts.len(), 1);
        // And it survives a restart.
        drop(catalog);
        let mut reopened = Catalog::open(directory.path().join("catalog.cc")).unwrap();
        assert_eq!(reopened.sign_in("google:deru", None, now).unwrap().unwrap(), first);
    }

    #[test]
    fn only_the_minted_token_redeems_its_invite_and_the_catalog_keeps_its_hash_alone() {
        let (_d, mut catalog) = catalog();
        let now = Utc::now();
        let token = catalog.mint_invite(now, Duration::hours(1)).unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(token, catalog.mint_invite(now, Duration::hours(1)).unwrap());
        for wrong in ["", "x", &token[1..], &format!("{token}0"), &token.to_uppercase()] {
            assert_eq!(
                catalog.sign_in("google:deru", Some(wrong), now).unwrap(),
                Err(SignInRefusal::NoInvite),
                "{wrong:?} must not redeem a live invite"
            );
        }
        assert!(catalog.state.invites.contains_key(&token_hash(&token)));
        assert!(!catalog.state.invites.contains_key(&token), "the raw token is never stored");
        assert!(catalog.sign_in("google:deru", Some(&token), now).unwrap().is_ok());
    }

    #[test]
    fn the_token_hash_is_sha256_hex() {
        assert_eq!(
            token_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(token_hash("abc"), token_hash("abd"));
    }

    #[test]
    fn an_invite_dies_at_its_expiry_instant_and_spent_or_dead_invites_are_pruned() {
        let (_d, mut catalog) = catalog();
        let now = Utc::now();
        let short = catalog.mint_invite(now, Duration::hours(1)).unwrap();
        let long = catalog.mint_invite(now, Duration::hours(3)).unwrap();
        let at_expiry = now + Duration::hours(1);
        assert_eq!(
            catalog.sign_in("a", Some(&short), at_expiry).unwrap(),
            Err(SignInRefusal::NoInvite),
            "an invite is not live at the instant it expires"
        );
        assert!(
            catalog.sign_in("a", Some(&short), at_expiry - Duration::seconds(1)).unwrap().is_ok(),
            "and is live a second before"
        );
        assert_eq!(catalog.state.invites.len(), 1, "the spent invite is gone");
        // Redeeming the long invite after the short one died prunes nothing live.
        assert!(catalog.sign_in("b", Some(&long), at_expiry).unwrap().is_ok());
        assert!(catalog.state.invites.is_empty());
        // A mint prunes dead invites.
        let stale = catalog.mint_invite(now, Duration::hours(1)).unwrap();
        let later = now + Duration::hours(2);
        let fresh = catalog.mint_invite(later, Duration::hours(1)).unwrap();
        assert_eq!(catalog.state.invites.len(), 1);
        assert!(!catalog.state.invites.contains_key(&token_hash(&stale)));
        assert!(catalog.state.invites.contains_key(&token_hash(&fresh)));
        assert_eq!(catalog.state.invites[&token_hash(&fresh)], later + Duration::hours(1));
    }

    #[test]
    fn a_new_account_is_bound_to_its_identity_and_returns_it_as_the_principal() {
        let (_d, mut catalog) = catalog();
        let now = Utc::now();
        let token = catalog.mint_invite(now, Duration::hours(1)).unwrap();
        let principal = catalog.sign_in("google:deru", Some(&token), now).unwrap().unwrap();
        assert_eq!(principal, "google:deru");
        let account_id = &catalog.state.identities["google:deru"];
        let account = &catalog.state.accounts[account_id];
        assert_eq!(&account.account_id, account_id);
        assert_eq!(account.identities, vec!["google:deru".to_owned()]);
        assert_eq!(account.created_at, now);
        assert!(account_id.starts_with("account:"));
    }

    #[test]
    fn mint_and_redemption_drop_invites_dead_at_that_very_instant() {
        let (_d, mut catalog) = catalog();
        let now = Utc::now();
        let dying = catalog.mint_invite(now, Duration::hours(1)).unwrap();
        let at = now + Duration::hours(1);
        let minted = catalog.mint_invite(at, Duration::hours(1)).unwrap();
        assert!(!catalog.state.invites.contains_key(&token_hash(&dying)), "mint prunes at the instant");
        let dying = catalog.mint_invite(at, Duration::hours(1) - Duration::seconds(1)).unwrap();
        let later = at + Duration::hours(1) - Duration::seconds(1);
        assert!(catalog.sign_in("a", Some(&minted), later).unwrap().is_ok());
        assert!(
            !catalog.state.invites.contains_key(&token_hash(&dying)),
            "redemption prunes an invite that expires at that instant"
        );
    }

    #[test]
    fn a_store_holding_a_row_of_the_wrong_type_key_or_schema_is_refused() {
        for (row_type, key, schema) in [
            ("ghostlight.other.v1", STORE_KEY, STORE_TYPE),
            (STORE_TYPE, "secondary", STORE_TYPE),
            (STORE_TYPE, STORE_KEY, "ghostlight.other.v1"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("catalog.cc");
            let store = OwnedRedbMessagePackBackingStore::new(&path).unwrap();
            let mut row = envelope(&CatalogState::default()).unwrap();
            row.r#type = row_type.into();
            row.key = key.into();
            row.schema_id = Some(schema.into());
            assert!(store.compare_and_swap_batch(&[], vec![row]).unwrap());
            drop(store);
            assert!(Catalog::open(&path).is_err(), "{row_type} {key} {schema}");
        }
    }

    #[test]
    fn custody_fails_once_the_store_path_is_replaced() {
        let (directory, catalog) = catalog();
        catalog.validate_custody().unwrap();
        let path = directory.path().join("catalog.cc");
        std::fs::rename(&path, directory.path().join("displaced.cc")).unwrap();
        std::fs::File::create(&path).unwrap();
        assert!(catalog.validate_custody().is_err());
    }
}
