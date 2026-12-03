//! Run-ahead: the bounded Active elaboration sweep.
//!
//! A world's scale deficit is answered after play starts, not before: one sweep
//! once Begin activates a seeded world, and one after each closed turn. Each
//! sweep claims what attention holds first (`focus_of`: the player's place and
//! the DM's standing focus), holds at most `Scale::sweep_permits` permits, and
//! spends in its own post-turn window: the elaborator calls a provider only
//! through the window's recording port, which refuses a call that could pass the
//! timeline's elaboration allowance, so how much a sweep does is the DM's knob
//! and not a session count. The elaborator reads the evidence of the snapshot
//! its timeline is bound to, the same evidence the seed read; an unseeded world
//! reads none.

use crate::{
    begin::{Scale, Vaults},
    catalog::Catalog,
    knobs::{DmKnobs, Target},
    timelines::TimelineHost,
};
use ghostlight::{
    ControllerMode, EntityId, EvidenceSource, Focus, Hierarchy, NullEvidenceSource, WorldSnapshot,
};
use std::sync::Arc;
use tokio::sync::{Mutex, Semaphore};

/// One bounded sweep of `host` over `evidence`. A sweep already running on this
/// timeline is the trigger's answer: the sweep that follows picks up what this
/// one would have.
pub(crate) async fn run_ahead(host: &TimelineHost, evidence: Arc<dyn EvidenceSource>, scale: &Scale) {
    let Ok(_running) = host.sweeping.try_lock() else {
        return;
    };
    let world = match host.world.snapshot().await {
        Ok(world) => world,
        Err(error) => {
            tracing::warn!(%error, "run-ahead could not read the world");
            return;
        }
    };
    let hierarchy = match host.world.hierarchy().await {
        Ok(hierarchy) => hierarchy,
        Err(error) => {
            tracing::warn!(%error, "run-ahead could not read the hierarchy");
            return;
        }
    };
    let knobs = host.knobs.lock().await.current();
    let window = match host.window(world.revision, &world, knobs.allowances) {
        Ok(window) => Arc::new(window),
        Err(error) => {
            tracing::warn!(%error, "run-ahead could not open its window");
            return;
        }
    };
    let runner = host.controllers.elaborator(window, evidence);
    let permits = Arc::new(Semaphore::new(scale.sweep_permits));
    if let Err(error) = runner.sweep(permits, usize::MAX, &focus_of(&world, &hierarchy, &knobs)).await {
        tracing::warn!(%error, "run-ahead elaboration stopped");
    }
}

/// The places the world's owner's own human subjects stand in: the room the
/// player is in, which the DM's `react` owns and a world wave never turns.
pub(crate) fn player_places(world: &WorldSnapshot) -> Vec<EntityId> {
    world
        .subjects
        .iter()
        .filter(|subject| {
            subject.controller_mode == Some(ControllerMode::Human)
                && subject.human_controller.as_ref() == Some(&world.owner)
        })
        .filter_map(|subject| world.place_of(subject.id))
        .collect()
}

/// Where attention is: the player's place, then the DM's focus entries whose
/// lease still holds. A world with no placed player and no entries has no
/// focus, and its sweep keeps the kernel's order.
pub(crate) fn focus_of(world: &WorldSnapshot, hierarchy: &Hierarchy, knobs: &DmKnobs) -> Focus {
    let mut focus = Focus { places: player_places(world), nodes: Vec::new() };
    for lease in knobs.standing(world.now.0) {
        match lease.target {
            Target::Place(place) if !focus.places.contains(&place) => focus.places.push(place),
            Target::Place(_) => {}
            Target::Institution(_) => focus.nodes.extend(lease.target.node(hierarchy)),
        }
    }
    focus
}

/// The evidence a timeline's elaborator reads: its bound snapshot's, for the
/// era its world was pinned to, or none for a world that began unseeded. A
/// bound snapshot that cannot be reopened, or a world that cannot be read,
/// yields no evidence at all and no sweep, never a blind or era-blind one.
pub(crate) async fn evidence_of(
    catalog: &Mutex<Catalog>,
    vaults: &dyn Vaults,
    host: &TimelineHost,
    timeline: &str,
) -> Option<Arc<dyn EvidenceSource>> {
    let snapshot_id = {
        let catalog = catalog.lock().await;
        let world = catalog.world(&catalog.timeline(timeline)?.world_id)?;
        world.snapshot_id.clone()
    };
    let Some(id) = snapshot_id else {
        return Some(Arc::new(NullEvidenceSource));
    };
    let era = host.world.snapshot().await.ok()?.era;
    match vaults.evidence(&id, era.as_ref().map(|era| era.id.as_str())) {
        Ok(evidence) => Some(evidence),
        Err(error) => {
            tracing::warn!(%error, timeline, "a seeded timeline's snapshot could not be reopened");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        begin::{
            BeginRequest, begin,
            tests::{NoVaults, deferred_rig, one_vault, principal, request},
        },
    };
    use uuid::Uuid;

    /// The sweep looks where the player stands: the place of the owner's own
    /// human subject, and nowhere for a world whose owner controls no subject.
    #[tokio::test]
    async fn the_focus_of_a_world_is_its_owners_human_subjects_place() {
        let rig = deferred_rig();
        let begun = begin(&rig.catalog, &rig.timelines, &NoVaults, &rig.scale, &principal("alice"), request(Uuid::new_v4(), None))
            .await
            .unwrap();
        let host = rig.timelines.host(&begun.timeline).await.unwrap();
        let world = host.world.snapshot().await.unwrap();
        let player = world
            .subjects
            .iter()
            .find(|subject| subject.human_controller.as_ref() == Some(&world.owner))
            .expect("the owner's player");
        let stands = world.place_of(player.id).expect("the player stands somewhere");
        let hierarchy = host.world.hierarchy().await.unwrap();
        let none = DmKnobs::default();
        assert_eq!(focus_of(&world, &hierarchy, &none).places, vec![stands]);

        let mut stranger = world.clone();
        stranger.owner = ghostlight::PrincipalId::new("someone else");
        assert!(focus_of(&stranger, &hierarchy, &none).places.is_empty(), "another principal's subject is not the owner's player");
        let mut automaton = world;
        for subject in &mut automaton.subjects {
            subject.controller_mode = Some(ControllerMode::NarrativePersona);
        }
        assert!(focus_of(&automaton, &hierarchy, &none).places.is_empty(), "a persona is not looking");
    }

    /// A timeline's elaborator reads what its world was bound to: nothing
    /// for an unseeded world, the snapshot for a seeded one, and no evidence
    /// (so no sweep) for a snapshot that cannot be reopened or a timeline the
    /// catalog does not know.
    #[tokio::test]
    async fn the_evidence_of_a_timeline_is_its_bound_snapshots() {
        let vaults = one_vault();
        let rig = deferred_rig();
        let alice = principal("alice");
        let unseeded = begin(&rig.catalog, &rig.timelines, &NoVaults, &rig.scale, &alice, request(Uuid::new_v4(), None))
            .await
            .unwrap();
        let host = rig.timelines.host(&unseeded.timeline).await.unwrap();
        assert!(
            evidence_of(&rig.catalog, &NoVaults, &host, &unseeded.timeline).await.is_some(),
            "an unseeded world reads none, and still sweeps"
        );
        let seeded = begin(
            &rig.catalog,
            &rig.timelines,
            vaults.as_ref(),
            &rig.scale,
            &alice,
            BeginRequest { era: Some("b".into()), ..request(Uuid::new_v4(), Some("delvehold")) },
        )
        .await
        .unwrap();
        let host = rig.timelines.host(&seeded.timeline).await.unwrap();
        assert!(evidence_of(&rig.catalog, vaults.as_ref(), &host, &seeded.timeline).await.is_some());
        assert!(
            evidence_of(&rig.catalog, &NoVaults, &host, &seeded.timeline).await.is_none(),
            "an unreadable snapshot is never swept blind"
        );
        let stranger = "timeline:00000000-0000-4000-8000-000000000000";
        assert!(evidence_of(&rig.catalog, vaults.as_ref(), &host, stranger).await.is_none());
    }
}
