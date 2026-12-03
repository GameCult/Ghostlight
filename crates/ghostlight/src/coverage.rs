//! Lens hunger: how thin the world is, per place and per institution, per lens.
//!
//! A demand node is a place with a declared scale, or an institution with a
//! controller. Each lens has a coverage there: a count over typed components in
//! the node's scope, never a reading of meaning. The world's detail profile
//! says how much of each lens a node of each scale wants, and a node that
//! covers less than that is hungry. Hunger is derived in `snapshot`, never
//! stored; the only stored input is `lens_work`, the work a lens with no typed
//! signature is measured by.
//!
//! This module reads state and writes nothing but `record_work`, which
//! `apply_effect`'s `PatchAdmitted` arm alone calls. Focus, knobs and ledgers
//! never enter it: demand is a function of the world.

use super::hierarchy::{self, NodeAnchor, NodeId};
use super::patch::{AuthorityTarget, CommitmentKind, PlaceScale, ResolvedPatch};
use super::{
    DecisionScope, EntityId, EntityKind, Lens, SubjectId, SubjectKind, Target, WorldState, covers,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Where a lens can be hungry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "node", content = "id", rename_all = "snake_case")]
pub enum DemandNode {
    /// A place with a declared scale.
    Place(EntityId),
    /// An institution with a controller.
    Institution(SubjectId),
}

/// One lens short of its target at one node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HungerRow {
    pub node: DemandNode,
    pub scale: PlaceScale,
    pub lens: Lens,
    pub target: u32,
    pub covered: u32,
}

/// What a lens with no typed signature has done at a node.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct LensWork {
    node: DemandNode,
    lens: Lens,
    count: u32,
}

/// What each scale wants of each lens: rows in `PlaceScale` order, columns in
/// `Lens::ALL` order (Patina, Charter, Ledger, Hearth, Tangle, Veil, Ember,
/// Numen). World intent, written at Begin beside the scale intent and the lens
/// weights, and replaced only by an owner act. Data: the numbers are the
/// world's wanted detail, not behaviour.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DetailProfile([[u32; 8]; 5]);

impl Default for DetailProfile {
    /// The kernel's defaults, which a world takes unless Begin states another.
    fn default() -> Self {
        Self([
            [1, 3, 2, 0, 2, 1, 1, 1], // realm
            [1, 2, 2, 1, 1, 1, 1, 1], // region
            [1, 1, 2, 1, 1, 1, 1, 0], // district
            [2, 1, 1, 2, 0, 1, 1, 1], // site
            [1, 0, 0, 1, 0, 0, 0, 0], // room
        ])
    }
}

impl DetailProfile {
    pub fn new(rows: [[u32; 8]; 5]) -> Self {
        Self(rows)
    }

    /// What a node of one scale wants of one lens.
    pub fn target(&self, scale: PlaceScale, lens: Lens) -> u32 {
        self.0[scale as usize][lens as usize]
    }

    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The lens whose coverage is its own admitted work, because no typed
/// component says whether the strange has been given a place.
fn measured_by_work(lens: Lens) -> bool {
    lens == Lens::Numen
}

/// The place an answer about this node stands at: the place itself, or the
/// institution's seat. An institution with no seat stands nowhere.
pub(super) fn node_place(state: &WorldState, node: DemandNode) -> Option<EntityId> {
    match node {
        DemandNode::Place(place) => Some(place),
        DemandNode::Institution(institution) => {
            state.positions.get(&institution).map(|position| position.place)
        }
    }
}

fn is_institution_with_controller(state: &WorldState, subject: SubjectId) -> bool {
    state
        .subjects
        .get(&subject)
        .is_some_and(|record| record.kind == SubjectKind::Institution)
        && state
            .controller_assignments
            .get(&DecisionScope {
                subject_id: subject,
            })
            .is_some_and(|assignment| assignment.mode().is_some())
}

/// How many places lie between this one and its outermost container.
fn depth(state: &WorldState, place: EntityId) -> usize {
    let mut current = state.entities.get(&place).and_then(|record| record.container);
    let mut depth = 0;
    while let Some(container) = current {
        depth += 1;
        if depth > state.entities.len() {
            break;
        }
        current = state
            .entities
            .get(&container)
            .and_then(|record| record.container);
    }
    depth
}

/// A node's scale, or `None` when it is no demand node. A place's is declared.
/// An institution's is derived: the innermost place it holds a subtree grant
/// over, else its seat, else `Site`; a place nobody scaled gives `Site`.
fn node_scale(state: &WorldState, node: DemandNode) -> Option<PlaceScale> {
    let scale_of = |place: EntityId| {
        state
            .entities
            .get(&place)
            .and_then(|record| record.scale)
            .unwrap_or(PlaceScale::Site)
    };
    match node {
        DemandNode::Place(place) => state
            .entities
            .get(&place)
            .filter(|record| record.kind == EntityKind::Place)
            .and_then(|record| record.scale),
        DemandNode::Institution(institution) => {
            if !is_institution_with_controller(state, institution) {
                return None;
            }
            let granted = granted_places(state, institution)
                .into_iter()
                .max_by_key(|place| (depth(state, *place), std::cmp::Reverse(*place)));
            Some(
                granted
                    .or_else(|| node_place(state, node))
                    .map_or(PlaceScale::Site, scale_of),
            )
        }
    }
}

/// The places an institution holds a subtree grant over, from its own grants.
fn granted_places(state: &WorldState, institution: SubjectId) -> BTreeSet<EntityId> {
    state
        .authority
        .get(&institution)
        .into_iter()
        .flatten()
        .filter_map(|grant| match grant.over {
            AuthorityTarget::PlaceSubtree(place)
                if state
                    .entities
                    .get(&place)
                    .is_some_and(|record| record.kind == EntityKind::Place) =>
            {
                Some(place)
            }
            _ => None,
        })
        .collect()
}

/// The typed ground a node's coverage counts over.
struct Scope {
    /// The node's own place, for a place node.
    anchor_place: Option<EntityId>,
    subjects: BTreeSet<SubjectId>,
    /// Whose knowledge the node's own facts are: the subjects standing at a
    /// place, or the institution itself.
    knowers: BTreeSet<SubjectId>,
    /// The places directly contained in a place node, or granted to an
    /// institution node.
    places: BTreeSet<EntityId>,
}

impl Scope {
    fn of(state: &WorldState, node: DemandNode, hierarchy: &hierarchy::Hierarchy) -> Self {
        match node {
            DemandNode::Place(place) => {
                let subjects: BTreeSet<SubjectId> = state
                    .positions
                    .iter()
                    .filter(|(_, position)| position.place == place)
                    .map(|(subject, _)| *subject)
                    .collect();
                Self {
                    anchor_place: Some(place),
                    knowers: subjects.clone(),
                    subjects,
                    places: state
                        .entities
                        .iter()
                        .filter(|(_, record)| {
                            record.kind == EntityKind::Place && record.container == Some(place)
                        })
                        .map(|(entity, _)| *entity)
                        .collect(),
                }
            }
            DemandNode::Institution(institution) => {
                let home = NodeId::of(state.world_id, &NodeAnchor::Institution(institution));
                let mut subjects: BTreeSet<SubjectId> = hierarchy
                    .home
                    .iter()
                    .filter(|(_, node)| **node == home)
                    .map(|(subject, _)| *subject)
                    .collect();
                subjects.insert(institution);
                Self {
                    anchor_place: None,
                    knowers: BTreeSet::from([institution]),
                    subjects,
                    places: granted_places(state, institution),
                }
            }
        }
    }

    fn has_place(&self, place: EntityId) -> bool {
        self.anchor_place == Some(place) || self.places.contains(&place)
    }

    fn institutions<'a>(
        &'a self,
        state: &'a WorldState,
    ) -> impl Iterator<Item = SubjectId> + 'a {
        self.subjects.iter().copied().filter(|subject| {
            state
                .subjects
                .get(subject)
                .is_some_and(|record| record.kind == SubjectKind::Institution)
        })
    }

    fn holds<'a>(
        &'a self,
        state: &'a WorldState,
        kind: CommitmentKind,
    ) -> impl Iterator<Item = &'a super::patch::Commitment> + 'a {
        self.subjects
            .iter()
            .filter_map(|subject| state.commitments.get(subject))
            .flat_map(|held| held.values())
            .filter(move |commitment| commitment.kind == kind)
    }
}

fn tally<T>(items: impl Iterator<Item = T>) -> u32 {
    u32::try_from(items.count()).unwrap_or(u32::MAX)
}

fn count(items: impl Iterator<Item = bool>) -> u32 {
    tally(items.filter(|counts| *counts))
}

fn size<T>(items: &BTreeSet<T>) -> u32 {
    u32::try_from(items.len()).unwrap_or(u32::MAX)
}

fn lens_coverage(
    state: &WorldState,
    node: DemandNode,
    scope: &Scope,
    scale: PlaceScale,
    lens: Lens,
) -> u32 {
    let in_scope = |target: &AuthorityTarget| match target {
        AuthorityTarget::Subject(subject) => scope.subjects.contains(subject),
        AuthorityTarget::PlaceSubtree(place) => scope.has_place(*place),
    };
    let held = |subject: &SubjectId| state.commitments.get(subject).into_iter().flat_map(|c| c.values());
    match lens {
        // Offices seated, institutions that govern what is here, forums.
        Lens::Charter => {
            let governing = count(scope.institutions(state).map(|institution| {
                state
                    .authority
                    .get(&institution)
                    .is_some_and(|grants| grants.iter().any(|grant| in_scope(&grant.over)))
            }));
            let seated = count(scope.institutions(state).flat_map(|institution| {
                state
                    .selection
                    .get(&institution)
                    .into_iter()
                    .flat_map(|offices| offices.values())
                    .map(|office| office.incumbent.is_some())
            }));
            let forums = count(
                state
                    .redress
                    .values()
                    .map(|forum| scope.subjects.contains(&forum.forum)),
            );
            governing + seated + forums
        }
        // Ties that cross the scope's edge.
        Lens::Tangle => {
            let outside = count(scope.subjects.iter().flat_map(held).map(|commitment| {
                commitment
                    .counterparty
                    .is_some_and(|other| !scope.subjects.contains(&other))
            }));
            let grants = count(state.authority.iter().flat_map(|(holder, grants)| {
                let holder_in = scope.subjects.contains(holder);
                grants
                    .iter()
                    .map(move |grant| holder_in != in_scope(&grant.over))
            }));
            let binds = count(state.dependencies.iter().flat_map(|(subject, targets)| {
                let subject_in = scope.subjects.contains(subject);
                targets.iter().map(move |target| match target {
                    super::DependencyTarget::Subject(other) => {
                        subject_in != scope.subjects.contains(other)
                    }
                    super::DependencyTarget::Route(edge) => {
                        subject_in
                            && state.edges.get(edge).is_some_and(|record| {
                                let (from, to) = record.endpoints();
                                scope.has_place(from) != scope.has_place(to)
                            })
                    }
                    super::DependencyTarget::Resource(_) => false,
                })
            }));
            outside + grants + binds
        }
        // Pressure, promises that fall due, forums that can hear a scope subject.
        Lens::Ember => {
            let pressures: u32 = scope
                .subjects
                .iter()
                .filter_map(|subject| state.pressures.get(subject))
                .map(|held| tally(held.iter()))
                .sum();
            let obligations = tally(scope.holds(state, CommitmentKind::Obligation));
            let standing = count(state.redress.values().map(|forum| {
                scope
                    .subjects
                    .iter()
                    .any(|subject| covers(state, forum.standing, Target::Subject(*subject)))
            }));
            pressures + obligations + standing
        }
        // Knowledge that is not shared by everyone, channels, declared traits.
        Lens::Veil => {
            let uneven = if scope.subjects.len() < 2 {
                0
            } else {
                count(state.facts.keys().map(|fact| {
                    let knowing = scope
                        .subjects
                        .iter()
                        .filter(|subject| {
                            state
                                .knowledge
                                .get(subject)
                                .is_some_and(|held| held.contains_key(fact))
                        })
                        .count();
                    knowing > 0 && knowing < scope.subjects.len()
                }))
            };
            let channels = count(state.channels.values().map(|channel| {
                channel
                    .controller
                    .is_some_and(|controller| scope.subjects.contains(&controller))
            }));
            let traits: u32 = scope
                .subjects
                .iter()
                .filter_map(|subject| state.traits.get(subject))
                .map(|held| tally(held.iter()))
                .sum();
            uneven + channels + traits
        }
        // Ordinary habit: routines, verbs besides speaking, what the anchor
        // knows, and the rooms inside a small place.
        Lens::Patina => {
            let routines = tally(scope.holds(state, CommitmentKind::Routine));
            let kinds: BTreeSet<&str> = scope
                .subjects
                .iter()
                .filter_map(|subject| state.affordance_grants.get(&DecisionScope {
                    subject_id: *subject,
                }))
                .flatten()
                .filter_map(|id| state.affordance_catalog.get(id))
                .map(|entry| entry.kind.0.as_str())
                .filter(|kind| *kind != "speak")
                .collect();
            let known: BTreeSet<EntityId> = scope
                .knowers
                .iter()
                .filter_map(|subject| state.knowledge.get(subject))
                .flat_map(|held| held.keys().copied())
                .collect();
            let contained = if matches!(scale, PlaceScale::Site | PlaceScale::Room) {
                size(&scope.places)
            } else {
                0
            };
            routines + tally(kinds.iter()) + size(&known) + contained
        }
        // What is held, what is leaned on, and the places one can leave.
        Lens::Ledger => {
            let resources: BTreeSet<EntityId> = scope
                .subjects
                .iter()
                .filter_map(|subject| state.holdings.get(subject))
                .flat_map(|held| held.keys().copied())
                .collect();
            let dependencies: u32 = scope
                .subjects
                .iter()
                .filter_map(|subject| state.dependencies.get(subject))
                .map(|held| tally(held.iter()))
                .sum();
            let open = count(scope.places.iter().map(|place| {
                state.edges.values().any(|record| {
                    let (from, to) = record.endpoints();
                    record.is_open() && (from == *place || to == *place)
                })
            }));
            size(&resources) + dependencies + open
        }
        // People with an inner life, and the promises between them.
        Lens::Hearth => {
            let persons: BTreeSet<SubjectId> = scope
                .subjects
                .iter()
                .copied()
                .filter(|subject| {
                    state
                        .subjects
                        .get(subject)
                        .is_some_and(|record| record.kind == SubjectKind::Person)
                })
                .collect();
            let with_material = count(
                persons
                    .iter()
                    .map(|person| state.persona_material.contains_key(person)),
            );
            let between = count(persons.iter().flat_map(held).map(|commitment| {
                commitment
                    .counterparty
                    .is_some_and(|other| persons.contains(&other))
            }));
            with_material + between
        }
        Lens::Numen => state
            .lens_work
            .iter()
            .find(|row| row.node == node && row.lens == lens)
            .map_or(0, |row| row.count),
    }
}

/// How much of `lens` the node already covers. A node that is no demand node
/// covers nothing.
pub(super) fn coverage(state: &WorldState, node: DemandNode, lens: Lens) -> u32 {
    let Some(scale) = node_scale(state, node) else {
        return 0;
    };
    let hierarchy = hierarchy::derive_hierarchy(state);
    let scope = Scope::of(state, node, &hierarchy);
    lens_coverage(state, node, &scope, scale, lens)
}

/// Every demand node, places before institutions, each in id order.
fn nodes(state: &WorldState) -> Vec<DemandNode> {
    let places = state
        .entities
        .iter()
        .filter(|(_, record)| record.kind == EntityKind::Place && record.scale.is_some())
        .map(|(place, _)| DemandNode::Place(*place));
    let institutions = state
        .subjects
        .keys()
        .copied()
        .filter(|subject| is_institution_with_controller(state, *subject))
        .map(DemandNode::Institution);
    places.chain(institutions).collect()
}

/// Every (node, lens) whose coverage falls short of the profile, for lenses the
/// world weighs. A pure function of state: nothing about focus, knobs or spend.
pub(super) fn derive_hunger(state: &WorldState) -> Vec<HungerRow> {
    let hierarchy = hierarchy::derive_hierarchy(state);
    let mut rows = Vec::new();
    for node in nodes(state) {
        let Some(scale) = node_scale(state, node) else {
            continue;
        };
        let scope = Scope::of(state, node, &hierarchy);
        for lens in Lens::ALL {
            if state.lens_weights.get(lens) == 0 {
                continue;
            }
            let wanted = state.detail_profile.target(scale, lens);
            let covered = lens_coverage(state, node, &scope, scale, lens);
            if covered < wanted {
                rows.push(HungerRow {
                    node,
                    scale,
                    lens,
                    target: wanted,
                    covered,
                });
            }
        }
    }
    rows
}

/// Whether the kernel derives hunger for this (node, lens) right now.
pub(super) fn hungers(state: &WorldState, node: DemandNode, lens: Lens) -> bool {
    derive_hunger(state)
        .iter()
        .any(|row| row.node == node && row.lens == lens)
}

/// Credits an admitted `Hunger` answer to its node when the patch wrote inside
/// the node's scope, for a lens measured by its work. `state` is the world after
/// the patch, so a subject the patch declared is already in scope.
pub(super) fn record_work(
    state: &mut WorldState,
    resolved: &ResolvedPatch,
    node: DemandNode,
    lens: Lens,
) {
    if !measured_by_work(lens) || node_scale(state, node).is_none() {
        return;
    }
    let hierarchy = hierarchy::derive_hierarchy(state);
    let scope = Scope::of(state, node, &hierarchy);
    let mut subjects: BTreeSet<SubjectId> =
        resolved.subjects.iter().map(|declared| declared.subject_id).collect();
    let mut places: BTreeSet<EntityId> = resolved
        .entities
        .iter()
        .filter(|declared| declared.entity.kind == EntityKind::Place)
        .map(|declared| declared.entity_id)
        .collect();
    for operation in &resolved.operations {
        let (touched, named, routes) = super::operation_ground(operation, &state.entities);
        subjects.extend(touched);
        places.extend(named);
        for route in routes {
            if let Some(record) = state.edges.get(&route) {
                let (from, to) = record.endpoints();
                places.extend([from, to]);
            }
        }
    }
    let wrote_inside = subjects.iter().any(|subject| scope.subjects.contains(subject))
        || places.iter().any(|place| scope.has_place(*place));
    if !wrote_inside {
        return;
    }
    match state
        .lens_work
        .iter_mut()
        .find(|row| row.node == node && row.lens == lens)
    {
        Some(row) => row.count = row.count.saturating_add(1),
        None => {
            state.lens_work.push(LensWork {
                node,
                lens,
                count: 1,
            });
            state.lens_work.sort_by_key(|row| (row.node, row.lens));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch::{
        AccessKind, AffordanceDeclaration, AffordanceKindName, AudienceSpec, AuthorityGrant,
        AuthorityKindName, ChannelDeclaration, Commitment, CommitmentKey, ComponentOp, Cost,
        Declaration, DependencyTarget, DraftHandle, EntityDeclaration, FactDeclaration,
        FactStandingRef, Forum, GrievanceKindName, Knowledge, KnowledgeSource, Mismatch, Office,
        OfficeName, OutcomeBand, PersonaMaterial, Precondition, PressureMagnitude, PressureSource,
        Quantity, ReachRef, Ref, RouteDeclaration, Statement,
    };
    use crate::attitude::TraitName;
    use crate::LensWeights;
    use crate::tests::{activate, auth_principal, command, creation, owner, speak_entry};
    use crate::{
        CallerId, CommandBody, CommandId, Confidence, ConsumerId, CreateWorld, JurisdictionKey,
        KernelError, NewController, PatchAnswer, SubjectDeclaration, SystemCapability,
        WorldKernel, WorldPatch,
    };
    use std::collections::BTreeMap;

    fn place(handle: &str, label: &str, container: Option<&str>, scale: PlaceScale) -> Declaration {
        Declaration::Entity(EntityDeclaration {
            handle: DraftHandle::new(handle),
            label: label.into(),
            kind: EntityKind::Place,
            container: container.map(|name| Ref::Draft(DraftHandle::new(name))),
            scale: Some(scale),
        })
    }

    fn place_in(handle: &str, label: &str, container: EntityId, scale: PlaceScale) -> Declaration {
        Declaration::Entity(EntityDeclaration {
            handle: DraftHandle::new(handle),
            label: label.into(),
            kind: EntityKind::Place,
            container: Some(Ref::Existing(container)),
            scale: Some(scale),
        })
    }

    fn at(handle: &str, label: &str, kind: SubjectKind, place: &str, extra: &[&str]) -> Declaration {
        let mut affordances = crate::patch::kernel_speak_grant();
        affordances.extend(extra.iter().map(|name| Ref::Draft(DraftHandle::new(*name))));
        Declaration::Subject(SubjectDeclaration {
            handle: DraftHandle::new(handle),
            label: label.into(),
            kind,
            controller: if kind == SubjectKind::Institution {
                NewController::OperationalAgent
            } else {
                NewController::NarrativePersona
            },
            affordances,
            position: Some(Ref::Draft(DraftHandle::new(place))),
            import_key: None,
        })
    }

    /// The fixture genesis plus a ladder: Realm > Region > Site > Closet (room),
    /// Ann and Bob (persons) and the Guild (institution) standing in the Region,
    /// a `muster` verb the Guild holds, two claimed facts, a channel Ann
    /// controls, a resource, and a gate from the Site to the Commons.
    fn ladder() -> CreateWorld {
        let mut world = creation(CommandId::new(), "Hunger");
        let claimed = |handle: &str| {
            Declaration::Fact(FactDeclaration {
                handle: DraftHandle::new(handle),
                label: handle.into(),
                statement: Statement::new(format!("The {handle} is so.")).unwrap(),
                standing: FactStandingRef::Claimed {
                    by: Ref::Draft(DraftHandle::new("ann")),
                },
            })
        };
        world.patch.declarations.extend([
            place("realm", "The Realm", None, PlaceScale::Realm),
            place("region", "The Region", Some("realm"), PlaceScale::Region),
            place("site", "The Site", Some("region"), PlaceScale::Site),
            place("closet", "The Closet", Some("site"), PlaceScale::Room),
            Declaration::Affordance(AffordanceDeclaration {
                handle: DraftHandle::new("muster"),
                kind: AffordanceKindName("muster".into()),
                roles: Vec::new(),
                preconditions: vec![Precondition::CanBroadcast {
                    via: AudienceSpec::Colocated,
                }],
                effect_slots: Vec::new(),
                outcome_bands: vec![OutcomeBand {
                    weight: 1,
                    effects: Vec::new(),
                }],
                carries_speech: true,
            }),
            at("ann", "Ann", SubjectKind::Person, "region", &[]),
            at("bob", "Bob", SubjectKind::Person, "region", &[]),
            at("guild", "Guild", SubjectKind::Institution, "region", &["muster"]),
            claimed("first"),
            claimed("second"),
            Declaration::Channel(ChannelDeclaration {
                handle: DraftHandle::new("bell"),
                label: "The Bell".into(),
                reach: ReachRef::Place(Ref::Draft(DraftHandle::new("region"))),
                controller: Some(Ref::Draft(DraftHandle::new("ann"))),
            }),
            Declaration::Entity(EntityDeclaration {
                handle: DraftHandle::new("grain"),
                label: "Grain".into(),
                kind: EntityKind::Resource,
                container: None,
                scale: None,
            }),
            Declaration::Route(RouteDeclaration {
                handle: DraftHandle::new("gate"),
                label: "The Gate".into(),
                from: Ref::Draft(DraftHandle::new("site")),
                to: Ref::Draft(DraftHandle::new(crate::tests::COMMONS)),
                access: AccessKind::Public,
                cost: Cost(1),
            }),
        ]);
        world
    }

    fn kernel_of(world: CreateWorld) -> (tempfile::TempDir, WorldKernel) {
        let directory = tempfile::tempdir().unwrap();
        let kernel = WorldKernel::create(
            directory.path().join("world.cc"),
            world,
            &auth_principal(owner()),
        )
        .expect("a created world")
        .0;
        (directory, kernel)
    }

    struct Ids {
        realm: EntityId,
        region: EntityId,
        site: EntityId,
        closet: EntityId,
        commons: EntityId,
        ann: SubjectId,
        bob: SubjectId,
        guild: SubjectId,
        council: SubjectId,
        witness: SubjectId,
        first: EntityId,
        second: EntityId,
        grain: EntityId,
    }

    fn ids(kernel: &WorldKernel) -> Ids {
        let snapshot = kernel.snapshot().unwrap();
        let place = |label: &str| snapshot.places.iter().find(|p| p.label == label).unwrap().id;
        let subject = |label: &str| snapshot.subjects.iter().find(|s| s.label == label).unwrap().id;
        let entity = |label: &str, kind: EntityKind| {
            kernel
                .state
                .entities
                .iter()
                .find(|(_, record)| record.label == label && record.kind == kind)
                .map(|(id, _)| *id)
                .unwrap()
        };
        Ids {
            realm: place("The Realm"),
            region: place("The Region"),
            site: place("The Site"),
            closet: place("The Closet"),
            commons: place("The Commons"),
            ann: subject("Ann"),
            bob: subject("Bob"),
            guild: subject("Guild"),
            council: subject("The Council"),
            witness: subject("The Witness"),
            first: entity("first", EntityKind::Fact),
            second: entity("second", EntityKind::Fact),
            grain: entity("Grain", EntityKind::Resource),
        }
    }

    fn cover(kernel: &WorldKernel, node: DemandNode, lens: Lens) -> u32 {
        coverage(&kernel.state, node, lens)
    }

    fn promise_by(
        kernel: &mut WorldKernel,
        who: SubjectId,
        kind: CommitmentKind,
        to: Option<SubjectId>,
    ) {
        let held = kernel.state.commitments.entry(who).or_default();
        let key = CommitmentKey {
            command: CommandId::new(),
            index: u32::try_from(held.len()).unwrap(),
        };
        held.insert(
            key,
            Commitment {
                kind,
                counterparty: to,
                due: crate::FictionalMinutes(500),
                period: (kind == CommitmentKind::Routine).then_some(crate::clock::TickMinutes::new(10).unwrap()),
                checks: Vec::new(),
                statement: Statement::new("What was promised.").unwrap(),
            },
        );
    }

    fn grant(kernel: &mut WorldKernel, holder: SubjectId, over: AuthorityTarget) {
        kernel
            .state
            .authority
            .entry(holder)
            .or_default()
            .insert(AuthorityGrant {
                kind: AuthorityKindName("rule".into()),
                over,
            });
    }

    fn know(kernel: &mut WorldKernel, who: SubjectId, fact: EntityId) {
        kernel.state.knowledge.entry(who).or_default().insert(
            fact,
            Knowledge {
                confidence: Confidence::Certain,
                source: KnowledgeSource::Witnessed,
                acquired_at: 0,
            },
        );
    }

    fn row(kernel: &WorldKernel, node: DemandNode, lens: Lens) -> Option<HungerRow> {
        derive_hunger(&kernel.state)
            .into_iter()
            .find(|row| row.node == node && row.lens == lens)
    }

    #[test]
    fn an_empty_realm_hungers_for_a_charter() {
        let (_directory, kernel) = kernel_of(ladder());
        let id = ids(&kernel);
        let found = row(&kernel, DemandNode::Place(id.realm), Lens::Charter).expect("a Charter row");
        assert_eq!(
            (found.scale, found.target, found.covered),
            (PlaceScale::Realm, 3, 0)
        );
        // A place nobody scaled is no demand node.
        assert!(
            derive_hunger(&kernel.state)
                .iter()
                .all(|row| row.node != DemandNode::Place(id.commons))
        );
        // A room wants almost nothing: only Patina and Hearth, one apiece.
        let closet: Vec<(Lens, u32)> = derive_hunger(&kernel.state)
            .into_iter()
            .filter(|row| row.node == DemandNode::Place(id.closet))
            .map(|row| (row.lens, row.target))
            .collect();
        assert_eq!(closet, vec![(Lens::Patina, 1), (Lens::Hearth, 1)]);
    }

    #[test]
    fn an_institutions_scale_follows_its_innermost_grant_then_its_seat_then_site() {
        let (_directory, mut kernel) = kernel_of(ladder());
        let id = ids(&kernel);
        let scale = |kernel: &WorldKernel, who: SubjectId| {
            node_scale(&kernel.state, DemandNode::Institution(who))
        };
        assert_eq!(scale(&kernel, id.guild), Some(PlaceScale::Region), "its seat");
        assert_eq!(scale(&kernel, id.council), Some(PlaceScale::Site), "an unscaled seat");
        grant(&mut kernel, id.guild, AuthorityTarget::PlaceSubtree(id.realm));
        assert_eq!(scale(&kernel, id.guild), Some(PlaceScale::Realm));
        grant(&mut kernel, id.guild, AuthorityTarget::PlaceSubtree(id.site));
        assert_eq!(scale(&kernel, id.guild), Some(PlaceScale::Site), "the innermost grant");
        grant(&mut kernel, id.guild, AuthorityTarget::PlaceSubtree(id.closet));
        assert_eq!(scale(&kernel, id.guild), Some(PlaceScale::Room));
        assert_eq!(scale(&kernel, id.ann), None, "a person is no demand node");
        assert_eq!(node_scale(&kernel.state, DemandNode::Place(id.commons)), None);
        kernel.state.positions.remove(&id.council);
        assert_eq!(scale(&kernel, id.council), Some(PlaceScale::Site), "no seat");
    }

    #[test]
    fn charter_counts_governing_institutions_seated_offices_and_forums() {
        let (_directory, mut kernel) = kernel_of(ladder());
        let id = ids(&kernel);
        let region = DemandNode::Place(id.region);
        assert_eq!(cover(&kernel, region, Lens::Charter), 0);
        grant(&mut kernel, id.guild, AuthorityTarget::PlaceSubtree(id.commons));
        assert_eq!(cover(&kernel, region, Lens::Charter), 0, "a grant over outside ground");
        grant(&mut kernel, id.guild, AuthorityTarget::PlaceSubtree(id.site));
        assert_eq!(cover(&kernel, region, Lens::Charter), 1);
        let warden = OfficeName("warden".into());
        let office = |incumbent| Office {
            incumbent,
            delegated: BTreeSet::from([AuthorityKindName("rule".into())]),
        };
        kernel
            .state
            .selection
            .entry(id.guild)
            .or_default()
            .insert(warden.clone(), office(None));
        assert_eq!(cover(&kernel, region, Lens::Charter), 1, "a vacant office");
        kernel
            .state
            .selection
            .get_mut(&id.guild)
            .unwrap()
            .insert(warden, office(Some(id.ann)));
        assert_eq!(cover(&kernel, region, Lens::Charter), 2);
        let forum = |forum| Forum {
            forum,
            standing: AuthorityTarget::PlaceSubtree(id.region),
        };
        kernel
            .state
            .redress
            .insert(GrievanceKindName("theft".into()), forum(id.guild));
        assert_eq!(cover(&kernel, region, Lens::Charter), 3);
        kernel
            .state
            .redress
            .insert(GrievanceKindName("slander".into()), forum(id.council));
        assert_eq!(cover(&kernel, region, Lens::Charter), 3, "a forum seated outside");
    }

    #[test]
    fn tangle_counts_ties_that_cross_the_scope_edge() {
        let (_directory, mut kernel) = kernel_of(ladder());
        let id = ids(&kernel);
        let region = DemandNode::Place(id.region);
        assert_eq!(cover(&kernel, region, Lens::Tangle), 0);
        promise_by(&mut kernel, id.ann, CommitmentKind::Goal, None);
        promise_by(&mut kernel, id.ann, CommitmentKind::Obligation, Some(id.bob));
        assert_eq!(cover(&kernel, region, Lens::Tangle), 0, "a promise inside the scope");
        promise_by(&mut kernel, id.ann, CommitmentKind::Obligation, Some(id.witness));
        assert_eq!(cover(&kernel, region, Lens::Tangle), 1);
        grant(&mut kernel, id.council, AuthorityTarget::PlaceSubtree(id.region));
        assert_eq!(cover(&kernel, region, Lens::Tangle), 2, "an outsider rules in");
        grant(&mut kernel, id.guild, AuthorityTarget::PlaceSubtree(id.commons));
        assert_eq!(cover(&kernel, region, Lens::Tangle), 3, "an insider rules out");
        grant(&mut kernel, id.guild, AuthorityTarget::PlaceSubtree(id.site));
        assert_eq!(cover(&kernel, region, Lens::Tangle), 3, "a grant inside");
        grant(&mut kernel, id.council, AuthorityTarget::Subject(id.witness));
        assert_eq!(cover(&kernel, region, Lens::Tangle), 3, "two outsiders");
        grant(&mut kernel, id.guild, AuthorityTarget::Subject(id.witness));
        assert_eq!(cover(&kernel, region, Lens::Tangle), 4, "an insider over an outsider");
        let binds = kernel.state.dependencies.entry(id.ann).or_default();
        binds.insert(DependencyTarget::Subject(id.bob));
        binds.insert(DependencyTarget::Resource(id.grain));
        assert_eq!(cover(&kernel, region, Lens::Tangle), 4, "a neighbour and a thing");
        kernel
            .state
            .dependencies
            .entry(id.ann)
            .or_default()
            .insert(DependencyTarget::Subject(id.witness));
        assert_eq!(cover(&kernel, region, Lens::Tangle), 5);
        // The gate runs from the Site, a direct child, out to the Commons.
        let gate = *kernel.state.edges.keys().next().unwrap();
        kernel
            .state
            .dependencies
            .entry(id.ann)
            .or_default()
            .insert(DependencyTarget::Route(gate));
        assert_eq!(cover(&kernel, region, Lens::Tangle), 6);
    }

    #[test]
    fn ember_counts_pressure_obligations_and_forums_with_standing() {
        let (_directory, mut kernel) = kernel_of(ladder());
        let id = ids(&kernel);
        let region = DemandNode::Place(id.region);
        assert_eq!(cover(&kernel, region, Lens::Ember), 0);
        for who in [id.ann, id.witness] {
            kernel
                .state
                .pressures
                .entry(who)
                .or_default()
                .insert(PressureSource::Subject(id.bob), PressureMagnitude(3));
        }
        assert_eq!(cover(&kernel, region, Lens::Ember), 1, "pressure on an outsider");
        promise_by(&mut kernel, id.ann, CommitmentKind::Routine, None);
        promise_by(&mut kernel, id.ann, CommitmentKind::Goal, None);
        assert_eq!(cover(&kernel, region, Lens::Ember), 1);
        promise_by(&mut kernel, id.bob, CommitmentKind::Obligation, Some(id.ann));
        assert_eq!(cover(&kernel, region, Lens::Ember), 2);
        promise_by(&mut kernel, id.witness, CommitmentKind::Obligation, Some(id.ann));
        assert_eq!(cover(&kernel, region, Lens::Ember), 2, "an outsider's obligation");
        let forum = |standing| Forum {
            forum: id.council,
            standing,
        };
        kernel.state.redress.insert(
            GrievanceKindName("theft".into()),
            forum(AuthorityTarget::Subject(id.witness)),
        );
        assert_eq!(cover(&kernel, region, Lens::Ember), 2, "standing over an outsider");
        kernel.state.redress.insert(
            GrievanceKindName("slander".into()),
            forum(AuthorityTarget::Subject(id.ann)),
        );
        assert_eq!(cover(&kernel, region, Lens::Ember), 3);
    }

    #[test]
    fn veil_counts_uneven_knowledge_channels_and_traits() {
        let (_directory, mut kernel) = kernel_of(ladder());
        let id = ids(&kernel);
        let region = DemandNode::Place(id.region);
        assert_eq!(cover(&kernel, region, Lens::Veil), 1, "the Bell is Ann's");
        know(&mut kernel, id.ann, id.first);
        assert_eq!(cover(&kernel, region, Lens::Veil), 2, "known by one of three");
        know(&mut kernel, id.bob, id.first);
        know(&mut kernel, id.ann, id.second);
        assert_eq!(cover(&kernel, region, Lens::Veil), 3);
        know(&mut kernel, id.guild, id.first);
        assert_eq!(cover(&kernel, region, Lens::Veil), 2, "known by all");
        know(&mut kernel, id.witness, id.second);
        assert_eq!(cover(&kernel, region, Lens::Veil), 2, "an outsider's knowledge");
        kernel
            .state
            .traits
            .entry(id.ann)
            .or_default()
            .insert(TraitName("lame".into()), BTreeSet::from([id.first]));
        assert_eq!(cover(&kernel, region, Lens::Veil), 3);
        // The Guild alone has nothing to be uneven against.
        assert_eq!(cover(&kernel, DemandNode::Institution(id.guild), Lens::Veil), 0);
    }

    #[test]
    fn patina_counts_routines_other_verbs_what_the_anchor_knows_and_small_rooms() {
        let (_directory, mut kernel) = kernel_of(ladder());
        let id = ids(&kernel);
        let region = DemandNode::Place(id.region);
        assert_eq!(cover(&kernel, region, Lens::Patina), 1, "muster counts, speak does not");
        promise_by(&mut kernel, id.ann, CommitmentKind::Routine, None);
        promise_by(&mut kernel, id.ann, CommitmentKind::Goal, None);
        assert_eq!(cover(&kernel, region, Lens::Patina), 2);
        know(&mut kernel, id.ann, id.first);
        know(&mut kernel, id.bob, id.first);
        assert_eq!(cover(&kernel, region, Lens::Patina), 3, "one fact, however many know it");
        know(&mut kernel, id.witness, id.second);
        assert_eq!(cover(&kernel, region, Lens::Patina), 3);
        assert_eq!(cover(&kernel, DemandNode::Place(id.site), Lens::Patina), 1, "the closet");
        assert_eq!(cover(&kernel, DemandNode::Place(id.closet), Lens::Patina), 0);
        let guild = DemandNode::Institution(id.guild);
        assert_eq!(cover(&kernel, guild, Lens::Patina), 1, "its verb, none of Ann's facts");
        know(&mut kernel, id.guild, id.second);
        assert_eq!(cover(&kernel, guild, Lens::Patina), 2);
    }

    #[test]
    fn ledger_counts_resources_dependencies_and_places_with_a_way_out() {
        let (_directory, mut kernel) = kernel_of(ladder());
        let id = ids(&kernel);
        let region = DemandNode::Place(id.region);
        assert_eq!(cover(&kernel, region, Lens::Ledger), 1, "the Site has the gate");
        assert_eq!(cover(&kernel, DemandNode::Place(id.realm), Lens::Ledger), 0);
        for (who, qty) in [(id.ann, 4), (id.bob, 2)] {
            kernel
                .state
                .holdings
                .entry(who)
                .or_default()
                .insert(id.grain, Quantity(qty));
        }
        assert_eq!(cover(&kernel, region, Lens::Ledger), 2, "distinct resources");
        for who in [id.bob, id.witness] {
            kernel
                .state
                .dependencies
                .entry(who)
                .or_default()
                .insert(DependencyTarget::Resource(id.grain));
        }
        assert_eq!(cover(&kernel, region, Lens::Ledger), 3);
        let crate::patch::EdgeRecord::Route { open, .. } =
            kernel.state.edges.values_mut().next().unwrap();
        *open = false;
        assert_eq!(cover(&kernel, region, Lens::Ledger), 2, "a closed route is no way out");
    }

    #[test]
    fn hearth_counts_persons_with_material_and_promises_between_persons() {
        let (_directory, mut kernel) = kernel_of(ladder());
        let id = ids(&kernel);
        let region = DemandNode::Place(id.region);
        assert_eq!(cover(&kernel, region, Lens::Hearth), 0);
        let material = PersonaMaterial {
            values: Vec::new(),
            voice: Statement::new("Plain.").unwrap(),
            memories: Vec::new(),
            reads: BTreeMap::new(),
        };
        kernel.state.persona_material.insert(id.ann, material.clone());
        kernel.state.persona_material.insert(id.guild, material);
        assert_eq!(cover(&kernel, region, Lens::Hearth), 1, "an institution has no hearth");
        promise_by(&mut kernel, id.ann, CommitmentKind::Obligation, Some(id.bob));
        assert_eq!(cover(&kernel, region, Lens::Hearth), 2);
        promise_by(&mut kernel, id.ann, CommitmentKind::Obligation, Some(id.guild));
        promise_by(&mut kernel, id.ann, CommitmentKind::Obligation, Some(id.witness));
        assert_eq!(cover(&kernel, region, Lens::Hearth), 2);
    }

    #[test]
    fn an_institutions_scope_is_itself_its_homed_members_and_its_granted_places() {
        let (_directory, mut kernel) = kernel_of(ladder());
        let id = ids(&kernel);
        let guild = DemandNode::Institution(id.guild);
        grant(&mut kernel, id.guild, AuthorityTarget::PlaceSubtree(id.site));
        let hierarchy = hierarchy::derive_hierarchy(&kernel.state);
        let scope = Scope::of(&kernel.state, guild, &hierarchy);
        assert_eq!(scope.subjects, BTreeSet::from([id.guild]));
        assert_eq!(scope.places, BTreeSet::from([id.site]));
        assert_eq!(scope.knowers, BTreeSet::from([id.guild]));
        // Ann takes an office and so hangs from the Guild; Bob does not.
        kernel.state.selection.entry(id.guild).or_default().insert(
            OfficeName("warden".into()),
            Office {
                incumbent: Some(id.ann),
                delegated: BTreeSet::from([AuthorityKindName("rule".into())]),
            },
        );
        let hierarchy = hierarchy::derive_hierarchy(&kernel.state);
        let scope = Scope::of(&kernel.state, guild, &hierarchy);
        assert_eq!(scope.subjects, BTreeSet::from([id.guild, id.ann]));
        assert_eq!(cover(&kernel, guild, Lens::Charter), 2, "its grant and its seated office");
        promise_by(&mut kernel, id.ann, CommitmentKind::Obligation, Some(id.bob));
        assert_eq!(cover(&kernel, guild, Lens::Hearth), 0, "Bob is not homed here");
        let scope = Scope::of(&kernel.state, DemandNode::Place(id.region), &hierarchy);
        assert_eq!(scope.subjects, BTreeSet::from([id.ann, id.bob, id.guild]));
        assert_eq!(scope.places, BTreeSet::from([id.site]));
        assert!(scope.has_place(id.region) && scope.has_place(id.site));
        assert!(!scope.has_place(id.closet) && !scope.has_place(id.realm));
    }

    #[test]
    fn a_lens_the_world_does_not_weigh_derives_no_row() {
        let mut world = ladder();
        world.lens_weights = LensWeights::new(
            Lens::ALL
                .into_iter()
                .map(|lens| (lens, u32::from(lens != Lens::Charter)))
                .collect(),
        );
        let (_directory, kernel) = kernel_of(world);
        let rows = derive_hunger(&kernel.state);
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|row| row.lens != Lens::Charter));
    }

    #[test]
    fn a_world_whose_every_node_meets_its_profile_derives_no_hunger() {
        let mut world = ladder();
        world.detail_profile = Some(DetailProfile::new([[0; 8]; 5]));
        let (_directory, kernel) = kernel_of(world);
        assert_eq!(kernel.state.detail_profile, DetailProfile::new([[0; 8]; 5]));
        assert!(derive_hunger(&kernel.state).is_empty());
        // The profile is the world's: one raised target makes exactly that
        // scale's nodes hungry.
        let mut rows = [[0; 8]; 5];
        rows[PlaceScale::Room as usize][Lens::Charter as usize] = 2;
        let mut world = ladder();
        world.detail_profile = Some(DetailProfile::new(rows));
        let (_directory, kernel) = kernel_of(world);
        let id = ids(&kernel);
        let hungry = derive_hunger(&kernel.state);
        assert_eq!(hungry.len(), 1);
        assert_eq!(
            (hungry[0].node, hungry[0].lens, hungry[0].target),
            (DemandNode::Place(id.closet), Lens::Charter, 2)
        );
    }

    #[test]
    fn a_default_profile_world_with_no_scale_keeps_its_old_state_shape() {
        let bytes = |kernel: &WorldKernel| rmp_serde::to_vec_named(&kernel.state).unwrap();
        // A msgpack map key: the fixstr tag, then the name, so `scale_intent`
        // does not pass for `scale`.
        let holds = |bytes: &[u8], key: &str| {
            let mut needle = vec![0xa0 | u8::try_from(key.len()).unwrap()];
            needle.extend(key.as_bytes());
            bytes.windows(needle.len()).any(|window| window == needle)
        };
        let (_directory, kernel) = kernel_of(creation(CommandId::new(), "Plain"));
        let plain = bytes(&kernel);
        for key in ["scale", "lens_work", "detail_profile"] {
            assert!(!holds(&plain, key), "{key} leaked into a world that never used it");
        }
        assert!(DetailProfile::default().is_default());
        assert!(!DetailProfile::new([[9; 8]; 5]).is_default());
        let (_directory, scaled) = kernel_of(ladder());
        assert!(holds(&bytes(&scaled), "scale"));
        let mut world = creation(CommandId::new(), "Profiled");
        world.detail_profile = Some(DetailProfile::new([[9; 8]; 5]));
        let (_directory, profiled) = kernel_of(world);
        assert!(holds(&bytes(&profiled), "detail_profile"));
    }

    fn rejected(world: CreateWorld) -> Vec<Mismatch> {
        let directory = tempfile::tempdir().unwrap();
        match WorldKernel::create(
            directory.path().join("world.cc"),
            world,
            &auth_principal(owner()),
        ) {
            Err(KernelError::PatchRejected(set)) => set,
            Err(other) => panic!("expected a patch refusal, got {other:?}"),
            Ok(_) => panic!("expected a patch refusal"),
        }
    }

    #[test]
    fn a_child_is_strictly_finer_than_its_container_and_a_room_holds_nothing_scaled() {
        let nested = |outer, inner| {
            let mut world = creation(CommandId::new(), "Ladder");
            world.patch.declarations.extend([
                place("outer", "Outer", None, outer),
                place("inner", "Inner", Some("outer"), inner),
            ]);
            world
        };
        let not_finer = vec![Mismatch::ScaleNotFiner {
            site: crate::patch::Site::Declaration(DraftHandle::new("inner")),
        }];
        assert_eq!(rejected(nested(PlaceScale::Site, PlaceScale::Region)), not_finer);
        assert_eq!(rejected(nested(PlaceScale::Site, PlaceScale::Site)), not_finer);
        assert_eq!(rejected(nested(PlaceScale::Room, PlaceScale::Room)), not_finer);
        assert_eq!(rejected(nested(PlaceScale::Room, PlaceScale::Realm)), not_finer);
        let (_d, kernel) = kernel_of(nested(PlaceScale::Site, PlaceScale::Room));
        assert_eq!(kernel.state.entities.len(), 3);
        // An unscaled child of a room constrains nothing.
        let mut world = creation(CommandId::new(), "Loose");
        world.patch.declarations.extend([
            place("room", "Room", None, PlaceScale::Room),
            Declaration::Entity(EntityDeclaration {
                handle: DraftHandle::new("shelf"),
                label: "Shelf".into(),
                kind: EntityKind::Place,
                container: Some(Ref::Draft(DraftHandle::new("room"))),
                scale: None,
            }),
        ]);
        let (_d, kernel) = kernel_of(world);
        assert!(kernel.state.entities.values().any(|record| record.label == "Shelf"));
        // A resource has no scale to carry.
        let mut world = creation(CommandId::new(), "Odd");
        world.patch.declarations.push(Declaration::Entity(EntityDeclaration {
            handle: DraftHandle::new("coin"),
            label: "Coin".into(),
            kind: EntityKind::Resource,
            container: None,
            scale: Some(PlaceScale::Site),
        }));
        assert_eq!(
            rejected(world),
            vec![Mismatch::ScaleOnNonPlace {
                site: crate::patch::Site::Declaration(DraftHandle::new("coin"))
            }]
        );
    }

    #[test]
    fn a_scaled_child_is_checked_against_a_standing_container() {
        let (_directory, mut kernel, id) = active();
        let realm = DemandNode::Place(id.realm);
        let coarse = WorldPatch {
            declarations: vec![place_in("big", "Big", id.region, PlaceScale::Realm)],
            operations: Vec::new(),
            evidence: Vec::new(),
        };
        let err = owner_admit(&mut kernel, hunger(realm, Lens::Numen), coarse).unwrap_err();
        assert!(
            matches!(&err, KernelError::PatchRejected(set) if set.iter().any(|m| matches!(m, Mismatch::ScaleNotFiner { .. }))),
            "{err:?}"
        );
    }

    /// A world that wants five Numen everywhere, so a few answers leave it hungry.
    fn active() -> (tempfile::TempDir, WorldKernel, Ids) {
        let mut world = ladder();
        let mut rows = DetailProfile::default().0;
        for row in &mut rows {
            row[Lens::Numen as usize] = 5;
        }
        world.detail_profile = Some(DetailProfile::new(rows));
        let (directory, mut kernel) = kernel_of(world);
        activate(&mut kernel);
        let id = ids(&kernel);
        (directory, kernel, id)
    }

    fn admit(
        kernel: &mut WorldKernel,
        caller: CallerId,
        answer: Option<PatchAnswer>,
        patch: WorldPatch,
    ) -> Result<(), KernelError> {
        let snapshot = kernel.snapshot().unwrap();
        kernel
            .submit(
                command(
                    &snapshot,
                    CommandId::new(),
                    caller.clone(),
                    CommandBody::AdmitPatch {
                        answers: answer,
                        patch,
                    },
                ),
                &crate::AuthenticatedCaller::fixture(caller),
            )
            .map(|_| ())
    }

    fn owner_admit(
        kernel: &mut WorldKernel,
        answer: Option<PatchAnswer>,
        patch: WorldPatch,
    ) -> Result<(), KernelError> {
        admit(kernel, CallerId::Principal(owner()), answer, patch)
    }

    fn hunger(node: DemandNode, lens: Lens) -> Option<PatchAnswer> {
        Some(PatchAnswer::Hunger { node, lens })
    }

    fn ops(operations: Vec<ComponentOp>) -> WorldPatch {
        WorldPatch {
            declarations: Vec::new(),
            operations,
            evidence: Vec::new(),
        }
    }

    #[test]
    fn a_hunger_answer_is_refused_in_draft_and_when_nothing_is_derived() {
        let (_directory, mut draft) = kernel_of(ladder());
        let id = ids(&draft);
        let err = owner_admit(
            &mut draft,
            hunger(DemandNode::Place(id.realm), Lens::Charter),
            ops(vec![]),
        )
        .unwrap_err();
        assert!(matches!(err, KernelError::AnswerNotDerived));
        let (_directory, mut kernel, id) = active();
        for (node, lens) in [
            (DemandNode::Place(id.commons), Lens::Charter),
            (DemandNode::Place(id.closet), Lens::Charter),
            (DemandNode::Institution(id.ann), Lens::Charter),
        ] {
            let err = owner_admit(&mut kernel, hunger(node, lens), ops(vec![])).unwrap_err();
            assert!(matches!(err, KernelError::AnswerNotDerived), "{node:?} {lens:?}");
        }
    }

    fn grant_site_to_guild(id: &Ids) -> ComponentOp {
        ComponentOp::GrantAuthority {
            holder: Ref::Existing(id.guild),
            grant: crate::patch::AuthorityGrantRef {
                kind: AuthorityKindName("rule".into()),
                over: crate::patch::AuthorityTargetRef::PlaceSubtree(Ref::Existing(id.site)),
            },
        }
    }

    #[test]
    fn a_hunger_commit_must_raise_its_own_coverage() {
        let (_directory, mut kernel, id) = active();
        let region = DemandNode::Place(id.region);
        let before = kernel.state.clone();
        let fact_only = WorldPatch {
            declarations: vec![Declaration::Fact(FactDeclaration {
                handle: DraftHandle::new("rumour"),
                label: "rumour".into(),
                statement: Statement::new("A rumour.").unwrap(),
                standing: FactStandingRef::Claimed {
                    by: Ref::Existing(id.ann),
                },
            })],
            operations: Vec::new(),
            evidence: Vec::new(),
        };
        let err = owner_admit(&mut kernel, hunger(region, Lens::Charter), fact_only).unwrap_err();
        assert!(matches!(err, KernelError::AnswerNotSatisfied));
        assert_eq!(kernel.state, before, "a refusal mutates nothing");
        let seat = ops(vec![
            grant_site_to_guild(&id),
            ComponentOp::OpenOffice {
                institution: Ref::Existing(id.guild),
                office: OfficeName("warden".into()),
                delegated: BTreeSet::from([AuthorityKindName("rule".into())]),
            },
            ComponentOp::InstallIncumbent {
                institution: Ref::Existing(id.guild),
                office: OfficeName("warden".into()),
                incumbent: Ref::Existing(id.ann),
            },
        ]);
        let hungry = row(&kernel, region, Lens::Charter).unwrap().covered;
        owner_admit(&mut kernel, hunger(region, Lens::Charter), seat).expect("a charter");
        assert_eq!(cover(&kernel, region, Lens::Charter), hungry + 2);
        assert!(kernel.state.lens_work.is_empty(), "only work-measured lenses record work");
    }

    #[test]
    fn numen_counts_its_own_work_and_only_work_inside_its_scope() {
        let (_directory, mut kernel, id) = active();
        let realm = DemandNode::Place(id.realm);
        assert_eq!(cover(&kernel, realm, Lens::Numen), 0);
        let know_in = |who| {
            ops(vec![ComponentOp::AcquireKnowledge {
                subject: Ref::Existing(who),
                fact: Ref::Existing(id.first),
                source: crate::patch::AuthoredSource::Witnessed,
                confidence: Confidence::Certain,
            }])
        };
        // The Witness stands in the Commons, Ann in the Region: neither is in
        // the Realm's own scope (who stands there, and its direct children).
        for who in [id.witness, id.ann] {
            let err = owner_admit(&mut kernel, hunger(realm, Lens::Numen), know_in(who))
                .unwrap_err();
            assert!(matches!(err, KernelError::AnswerNotSatisfied));
            assert!(kernel.state.lens_work.is_empty());
        }
        let region = DemandNode::Place(id.region);
        owner_admit(&mut kernel, hunger(region, Lens::Numen), know_in(id.ann)).expect("in scope");
        assert_eq!(cover(&kernel, region, Lens::Numen), 1);
        owner_admit(&mut kernel, hunger(region, Lens::Numen), know_in(id.bob)).expect("again");
        assert_eq!(cover(&kernel, region, Lens::Numen), 2);
        assert_eq!(cover(&kernel, realm, Lens::Numen), 0, "work is per node");
        assert_eq!(cover(&kernel, DemandNode::Place(id.site), Lens::Numen), 0);
    }

    #[test]
    fn a_patch_that_declares_inside_the_scope_counts_as_work_there() {
        let (_directory, mut kernel, id) = active();
        let realm = DemandNode::Place(id.realm);
        let newcomer = WorldPatch {
            declarations: vec![Declaration::Subject(SubjectDeclaration {
                handle: DraftHandle::new("monk"),
                label: "Monk".into(),
                kind: SubjectKind::Person,
                controller: NewController::External {
                    consumer: ConsumerId::of_name("coverage"),
                },
                affordances: BTreeSet::new(),
                position: Some(Ref::Existing(id.realm)),
                import_key: None,
            })],
            operations: Vec::new(),
            evidence: Vec::new(),
        };
        owner_admit(&mut kernel, hunger(realm, Lens::Numen), newcomer).expect("a monk");
        assert_eq!(cover(&kernel, realm, Lens::Numen), 1);
        let shrine = WorldPatch {
            declarations: vec![place_in("shrine", "Shrine", id.realm, PlaceScale::Region)],
            operations: Vec::new(),
            evidence: Vec::new(),
        };
        owner_admit(&mut kernel, hunger(realm, Lens::Numen), shrine).expect("a shrine");
        assert_eq!(cover(&kernel, realm, Lens::Numen), 2);
        let deep = WorldPatch {
            declarations: vec![place_in("hut", "Hut", id.region, PlaceScale::District)],
            operations: Vec::new(),
            evidence: Vec::new(),
        };
        let err = owner_admit(&mut kernel, hunger(realm, Lens::Numen), deep).unwrap_err();
        assert!(matches!(err, KernelError::AnswerNotSatisfied));
    }

    #[test]
    fn a_route_operation_writes_at_both_of_its_endpoints() {
        let (_directory, mut kernel, id) = active();
        let region = DemandNode::Place(id.region);
        let gate = *kernel.state.edges.keys().next().unwrap();
        owner_admit(
            &mut kernel,
            hunger(region, Lens::Numen),
            ops(vec![ComponentOp::CloseRoute {
                route: Ref::Existing(gate),
            }]),
        )
        .expect("the gate's Site end is a direct child of the Region");
        assert_eq!(cover(&kernel, region, Lens::Numen), 1);
        let realm = DemandNode::Place(id.realm);
        let err = owner_admit(
            &mut kernel,
            hunger(realm, Lens::Numen),
            ops(vec![ComponentOp::OpenRoute {
                route: Ref::Existing(gate),
            }]),
        )
        .unwrap_err();
        assert!(matches!(err, KernelError::AnswerNotSatisfied), "{err:?}");
    }

    #[test]
    fn a_new_nation_makes_new_nodes_that_start_hungry() {
        let (_directory, mut kernel, id) = active();
        let realm = DemandNode::Place(id.realm);
        let nation = WorldPatch {
            declarations: vec![
                place_in("march", "The March", id.realm, PlaceScale::Region),
                Declaration::Subject(SubjectDeclaration {
                    handle: DraftHandle::new("crown"),
                    label: "The Crown".into(),
                    kind: SubjectKind::Institution,
                    controller: NewController::OperationalAgent,
                    affordances: BTreeSet::from([speak_entry(&kernel)]),
                    position: Some(Ref::Existing(id.realm)),
                    import_key: None,
                }),
            ],
            operations: vec![ComponentOp::GrantAuthority {
                holder: Ref::Draft(DraftHandle::new("crown")),
                grant: crate::patch::AuthorityGrantRef {
                    kind: AuthorityKindName("rule".into()),
                    over: crate::patch::AuthorityTargetRef::PlaceSubtree(Ref::Draft(
                        DraftHandle::new("march"),
                    )),
                },
            }],
            evidence: Vec::new(),
        };
        owner_admit(&mut kernel, hunger(realm, Lens::Charter), nation).expect("a nation");
        let snapshot = kernel.snapshot().unwrap();
        let march = snapshot.places.iter().find(|p| p.label == "The March").unwrap();
        assert_eq!(march.scale, Some(PlaceScale::Region));
        let crown = snapshot.subjects.iter().find(|s| s.label == "The Crown").unwrap().id;
        let found = |node, lens| {
            snapshot
                .hunger
                .iter()
                .find(|row| row.node == node && row.lens == lens)
        };
        let region = found(DemandNode::Place(march.id), Lens::Charter).expect("the new region");
        assert_eq!((region.target, region.covered), (2, 0));
        let seat = found(DemandNode::Institution(crown), Lens::Charter).expect("the new nation");
        assert_eq!(seat.scale, PlaceScale::Region);
        assert_eq!((seat.target, seat.covered), (2, 1));
        assert_eq!(found(realm, Lens::Charter).unwrap().covered, 1);
    }

    #[test]
    fn an_elaborator_answers_hunger_only_where_its_ground_covers_the_node() {
        let (_directory, mut kernel, id) = active();
        let region = DemandNode::Place(id.region);
        let elaborator = |jurisdiction| {
            CallerId::System(SystemCapability::Elaborator { jurisdiction })
        };
        let seat = || ops(vec![grant_site_to_guild(&id)]);
        let by = |root| elaborator(JurisdictionKey::PlaceSubtree(root));
        let err = admit(&mut kernel, by(id.commons), hunger(region, Lens::Charter), seat())
            .unwrap_err();
        assert!(matches!(err, KernelError::Unauthorized), "{err:?}");
        let err = admit(
            &mut kernel,
            elaborator(JurisdictionKey::Uncovered),
            hunger(region, Lens::Charter),
            seat(),
        )
        .unwrap_err();
        assert!(matches!(err, KernelError::Unauthorized), "{err:?}");
        admit(&mut kernel, by(id.realm), hunger(region, Lens::Charter), seat())
            .expect("the realm's elaborator may answer a hunger inside it");
        // A seatless institution stands nowhere and only the residual covers it.
        kernel.state.positions.remove(&id.council);
        let council = DemandNode::Institution(id.council);
        assert_eq!(node_place(&kernel.state, council), None);
        let err = admit(&mut kernel, by(id.realm), hunger(council, Lens::Charter), seat())
            .unwrap_err();
        assert!(matches!(err, KernelError::Unauthorized), "{err:?}");
    }
}
