//! Run-ahead: the bounded Active elaboration sweep.
//!
//! A world's scale deficit is answered after play starts, not before: one sweep
//! once Begin activates a seeded world, and one after each closed turn. Each
//! sweep starts at most `Scale::sweep_sessions` elaboration sessions and holds
//! at most `Scale::sweep_permits` permits, so a trigger cannot spend without
//! bound. The elaborator reads the evidence of the snapshot its timeline is
//! bound to, the same evidence the seed read; an unseeded world reads none.

use crate::{
    begin::{Scale, Vaults},
    catalog::Catalog,
    timelines::TimelineHost,
};
use ghostlight::{EvidenceSource, NullEvidenceSource};
use std::sync::Arc;
use tokio::sync::{Mutex, Semaphore};

/// One bounded sweep of `host` over `evidence`. A sweep already running on this
/// timeline is the trigger's answer: the sweep that follows picks up what this
/// one would have.
pub(crate) async fn run_ahead(host: &TimelineHost, evidence: Arc<dyn EvidenceSource>, scale: &Scale) {
    let Ok(_running) = host.sweeping.try_lock() else {
        return;
    };
    let runner = host.controllers.elaborator(evidence);
    let permits = Arc::new(Semaphore::new(scale.sweep_permits));
    if let Err(error) = runner.sweep(permits, scale.sweep_sessions).await {
        tracing::warn!(%error, "run-ahead elaboration stopped");
    }
}

/// The evidence a timeline's elaborator reads: its bound snapshot's, or none
/// for a world that began unseeded. A bound snapshot that cannot be reopened
/// yields no evidence at all and no sweep, never a blind one.
pub(crate) async fn evidence_of(
    catalog: &Mutex<Catalog>,
    vaults: &dyn Vaults,
    timeline: &str,
) -> Option<Arc<dyn EvidenceSource>> {
    let snapshot_id = {
        let catalog = catalog.lock().await;
        let world = catalog.world(&catalog.timeline(timeline)?.world_id)?;
        world.snapshot_id.clone()
    };
    match snapshot_id {
        None => Some(Arc::new(NullEvidenceSource)),
        Some(id) => match vaults.evidence(&id) {
            Ok(evidence) => Some(evidence),
            Err(error) => {
                tracing::warn!(%error, timeline, "a seeded timeline's snapshot could not be reopened");
                None
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        begin::tests::{NoVaults, one_vault},
        catalog::{Timeline, WorldRecord, timeline_id},
    };
    use chrono::Utc;
    use uuid::Uuid;

    async fn catalog_with(snapshot_id: Option<&str>) -> (tempfile::TempDir, Mutex<Catalog>, String) {
        let directory = tempfile::tempdir().unwrap();
        let mut catalog = Catalog::open(directory.path().join("catalog.cc")).unwrap();
        let timeline = timeline_id(Uuid::new_v4());
        catalog
            .mint_timeline(
                Some(WorldRecord {
                    world_id: "w1".into(),
                    title: "Ashfall".into(),
                    owner: "alice".into(),
                    snapshot_id: snapshot_id.map(str::to_owned),
                    created_at: Utc::now(),
                }),
                Timeline { id: timeline.clone(), world_id: "w1".into(), parent: None },
            )
            .unwrap();
        (directory, Mutex::new(catalog), timeline)
    }

    /// A timeline's elaborator reads what its world was bound to: nothing
    /// for an unseeded world, the snapshot for a seeded one, and no evidence
    /// (so no sweep) for a snapshot that cannot be reopened or a timeline the
    /// catalog does not know.
    #[tokio::test]
    async fn the_evidence_of_a_timeline_is_its_bound_snapshots() {
        let vaults = one_vault();
        let (_a, unseeded, timeline) = catalog_with(None).await;
        assert!(evidence_of(&unseeded, &NoVaults, &timeline).await.is_some(), "an unseeded world reads none, and still sweeps");
        let (_b, seeded, timeline) = catalog_with(Some("feedface")).await;
        assert!(evidence_of(&seeded, vaults.as_ref(), &timeline).await.is_some());
        assert!(evidence_of(&seeded, &NoVaults, &timeline).await.is_none(), "an unreadable snapshot is never swept blind");
        assert!(evidence_of(&seeded, vaults.as_ref(), "timeline:00000000-0000-4000-8000-000000000000").await.is_none());
    }
}
