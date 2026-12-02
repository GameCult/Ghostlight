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
