//! The gestalt hierarchy: who hangs from whom, derived from world state on
//! every read.
//!
//! This organ owns the tree and nothing else. [`derive_hierarchy`] is pure over
//! a `&WorldState`: no clock, no entropy, no mailbox, no filesystem. Nothing it
//! returns is stored, cached or admitted; a node, a [`NodeId`] and a home
//! parent change only because the world changed through an ordinary command
//! (an office granted, an authority granted, a subject moved).
//!
//! Like the agency graph it is wider than any subject view, so it is reachable
//! from `WorldMailbox` and from neither `ControllerPort` nor `ElaborationPort`.
//! The agency graph stays the adjacency inside one node.
//!
//! Home-parent rule, the first that exists: the institution in which the
//! subject holds an office (several: fewest live members, then lowest id); the
//! institution holding an authority grant over the subject (several: lowest
//! id); the innermost institution holding a grant over a place subtree that
//! contains its position (several over one place: lowest id); the place node
//! of its own position; the root. A subject never hangs from itself. Two
//! institutions that would hang from each other are a cycle, broken at its
//! lowest id, which hangs from the root. Other ties stay context, not a second
//! parent: one home per subject.

use super::{
    ControllerMode, EntityId, EntityKind, FictionalMinutes, SubjectId, SubjectKind, WorldId,
    WorldState, cover::derive_uuid, patch::AuthorityTarget,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Fixed, never regenerated: two worlds in one process are separated by the
/// world id inside the name, as cover ids are.
const NODE_NAMESPACE: &str = "ghostlight.gestalt.node.v1";

/// Derived from `(world, anchor)`, so the same anchor in the same world is the
/// same node on every read and across every unrelated commit.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct NodeId(Uuid);

impl NodeId {
    pub(crate) fn of(world: WorldId, anchor: &NodeAnchor) -> Self {
        Self(derive_uuid(
            NODE_NAMESPACE,
            &format!("node|{world:?}|{anchor:?}"),
        ))
    }
}

/// What a node stands on. `Subject` names a leaf: a derived hierarchy lists
/// leaves as a node's `loose` subjects and mints no node for them, so the
/// variant exists to give a leaf one stable id when a planner needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "anchor", content = "id", rename_all = "snake_case")]
pub enum NodeAnchor {
    World,
    Institution(SubjectId),
    Place(EntityId),
    Subject(SubjectId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    pub anchor: NodeAnchor,
    /// `None` for the root alone.
    pub parent: Option<NodeId>,
    /// Ascending by id.
    pub children: Vec<NodeId>,
    /// The institution subject that speaks for its own node, when it has a
    /// non-Human controller. `None` for the root and for place nodes.
    pub voice: Option<SubjectId>,
    /// Subjects that hang directly from this node and are not nodes
    /// themselves. Ascending. Never the Human subject.
    pub loose: Vec<SubjectId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hierarchy {
    root: NodeId,
    pub nodes: BTreeMap<NodeId, Node>,
    /// Every placed subject's one parent node, the Human subject included:
    /// the player is placed, never a voice.
    pub home: BTreeMap<SubjectId, NodeId>,
    /// When each voice last consumed a decision opportunity; absent means
    /// never. Read from the kernel's `last_opportunity_at`.
    pub last_attended: BTreeMap<SubjectId, FictionalMinutes>,
    /// The voices that are populations. A closed place node still speaks for
    /// its populations; its persons are silent.
    pub populations: BTreeSet<SubjectId>,
    /// For every place, the node that governs it: its own place node if one
    /// exists, else its innermost governing institution, else the nearest
    /// enclosing place node, else the root.
    governing: BTreeMap<EntityId, NodeId>,
}

impl Hierarchy {
    pub fn root(&self) -> NodeId {
        self.root
    }

    /// The chain of nodes that govern `place`, innermost first and ending at
    /// the root. A place the world does not hold is governed by the root
    /// alone.
    pub fn focus_path(&self, place: EntityId) -> Vec<NodeId> {
        let mut path = Vec::new();
        let mut current = Some(self.governing.get(&place).copied().unwrap_or(self.root));
        while let Some(id) = current {
            path.push(id);
            current = self.nodes.get(&id).and_then(|node| node.parent);
        }
        path
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Home {
    Institution(SubjectId),
    Place(EntityId),
    Root,
}

/// The place and its containers, innermost first. Bounded by the entity count,
/// so a corrupt containment loop cannot spin.
fn place_chain(state: &WorldState, place: EntityId) -> Vec<EntityId> {
    let mut chain = Vec::new();
    let mut current = Some(place);
    for _ in 0..=state.entities.len() {
        let Some(node) = current else { break };
        chain.push(node);
        current = state
            .entities
            .get(&node)
            .and_then(|record| record.container);
    }
    chain
}

pub(super) fn derive_hierarchy(state: &WorldState) -> Hierarchy {
    // Who exists to the hierarchy: every subject with a controller. Voices are
    // the ones that are not Human.
    let mut placed: BTreeSet<SubjectId> = BTreeSet::new();
    let mut voices: BTreeSet<SubjectId> = BTreeSet::new();
    for (scope, controller) in &state.controller_assignments {
        match controller.mode() {
            Some(ControllerMode::Human) => {
                placed.insert(scope.subject_id);
            }
            Some(_) => {
                placed.insert(scope.subject_id);
                voices.insert(scope.subject_id);
            }
            None => {}
        }
    }
    let institutions: BTreeSet<SubjectId> = voices
        .iter()
        .copied()
        .filter(|subject| {
            state
                .subjects
                .get(subject)
                .is_some_and(|record| record.kind == SubjectKind::Institution)
        })
        .collect();

    // Office incumbency: subject -> (institution, its live member count).
    let members = |institution: SubjectId| -> usize {
        state
            .selection
            .get(&institution)
            .map(|offices| {
                offices
                    .values()
                    .filter_map(|office| office.incumbent)
                    .filter(|incumbent| placed.contains(incumbent))
                    .collect::<BTreeSet<_>>()
                    .len()
            })
            .unwrap_or(0)
    };
    let mut offices_held: BTreeMap<SubjectId, Vec<SubjectId>> = BTreeMap::new();
    for institution in &institutions {
        for office in state.selection.get(institution).into_iter().flat_map(|o| o.values()) {
            if let Some(incumbent) = office.incumbent
                && placed.contains(&incumbent)
            {
                let held = offices_held.entry(incumbent).or_default();
                if !held.contains(institution) {
                    held.push(*institution);
                }
            }
        }
    }

    // Authority grants held by an institution, by what they cover.
    let mut over_subject: BTreeMap<SubjectId, BTreeSet<SubjectId>> = BTreeMap::new();
    let mut over_place: BTreeMap<EntityId, BTreeSet<SubjectId>> = BTreeMap::new();
    for (holder, grants) in &state.authority {
        if !institutions.contains(holder) {
            continue;
        }
        for grant in grants {
            match grant.over {
                AuthorityTarget::Subject(subject) => {
                    over_subject.entry(subject).or_default().insert(*holder);
                }
                AuthorityTarget::PlaceSubtree(place) => {
                    over_place.entry(place).or_default().insert(*holder);
                }
            }
        }
    }

    let mut home_of: BTreeMap<SubjectId, Home> = BTreeMap::new();
    for subject in &placed {
        let own = *subject;
        let by_office = offices_held.get(&own).and_then(|held| {
            held.iter()
                .copied()
                .filter(|institution| *institution != own)
                .min_by_key(|institution| (members(*institution), *institution))
        });
        let by_grant = || {
            over_subject
                .get(&own)
                .and_then(|holders| holders.iter().copied().find(|holder| *holder != own))
        };
        let by_place = || {
            let position = state.positions.get(&own)?;
            place_chain(state, position.place).into_iter().find_map(|place| {
                over_place
                    .get(&place)
                    .and_then(|holders| holders.iter().copied().find(|holder| *holder != own))
            })
        };
        let home = by_office
            .or_else(by_grant)
            .or_else(by_place)
            .map(Home::Institution)
            .or_else(|| state.positions.get(&own).map(|position| Home::Place(position.place)))
            .unwrap_or(Home::Root);
        home_of.insert(own, home);
    }

    // A cycle can only run through institutions. Break each at its lowest id.
    let mut settled: BTreeSet<SubjectId> = BTreeSet::new();
    for start in &institutions {
        let mut path: Vec<SubjectId> = Vec::new();
        let mut current = *start;
        loop {
            if settled.contains(&current) {
                break;
            }
            if let Some(at) = path.iter().position(|seen| *seen == current) {
                let lowest = path[at..].iter().copied().min().expect("a cycle is non-empty");
                home_of.insert(lowest, Home::Root);
                break;
            }
            path.push(current);
            match home_of.get(&current) {
                Some(Home::Institution(parent)) => current = *parent,
                _ => break,
            }
        }
        settled.extend(path);
    }

    // Place nodes exist only where some subject hangs from one.
    let place_nodes: BTreeSet<EntityId> = home_of
        .values()
        .filter_map(|home| match home {
            Home::Place(place) => Some(*place),
            _ => None,
        })
        .collect();
    let world = state.world_id;
    let root = NodeId::of(world, &NodeAnchor::World);
    let institution_node = |institution: SubjectId| NodeId::of(world, &NodeAnchor::Institution(institution));
    let place_node = |place: EntityId| NodeId::of(world, &NodeAnchor::Place(place));
    let node_of_home = |home: &Home| match home {
        Home::Institution(institution) => institution_node(*institution),
        Home::Place(place) => place_node(*place),
        Home::Root => root,
    };

    let mut nodes: BTreeMap<NodeId, Node> = BTreeMap::new();
    nodes.insert(
        root,
        Node {
            id: root,
            anchor: NodeAnchor::World,
            parent: None,
            children: Vec::new(),
            voice: None,
            loose: Vec::new(),
        },
    );
    for institution in &institutions {
        let id = institution_node(*institution);
        nodes.insert(
            id,
            Node {
                id,
                anchor: NodeAnchor::Institution(*institution),
                parent: Some(node_of_home(&home_of[institution])),
                children: Vec::new(),
                voice: Some(*institution),
                loose: Vec::new(),
            },
        );
    }
    for place in &place_nodes {
        let id = place_node(*place);
        let parent = place_chain(state, *place)
            .into_iter()
            .skip(1)
            .find(|ancestor| place_nodes.contains(ancestor))
            .map(place_node)
            .unwrap_or(root);
        nodes.insert(
            id,
            Node {
                id,
                anchor: NodeAnchor::Place(*place),
                parent: Some(parent),
                children: Vec::new(),
                voice: None,
                loose: Vec::new(),
            },
        );
    }

    let mut home: BTreeMap<SubjectId, NodeId> = BTreeMap::new();
    for (subject, subject_home) in &home_of {
        let parent = node_of_home(subject_home);
        home.insert(*subject, parent);
        if voices.contains(subject) && !institutions.contains(subject) {
            nodes
                .get_mut(&parent)
                .expect("a home names a node that was just minted")
                .loose
                .push(*subject);
        }
    }
    let links: Vec<(NodeId, NodeId)> = nodes
        .values()
        .filter_map(|node| node.parent.map(|parent| (parent, node.id)))
        .collect();
    for (parent, child) in links {
        nodes
            .get_mut(&parent)
            .expect("a parent is a minted node")
            .children
            .push(child);
    }
    // `home_of` iterates ascending, so `loose` is already ascending; children
    // arrive in node-id order from `nodes`.

    let mut governing: BTreeMap<EntityId, NodeId> = BTreeMap::new();
    for (place, record) in &state.entities {
        if record.kind != EntityKind::Place {
            continue;
        }
        let chain = place_chain(state, *place);
        let node = if place_nodes.contains(place) {
            place_node(*place)
        } else if let Some(holder) = chain
            .iter()
            .find_map(|link| over_place.get(link).and_then(|holders| holders.first()))
        {
            institution_node(*holder)
        } else {
            chain
                .iter()
                .find(|link| place_nodes.contains(link))
                .map(|link| place_node(*link))
                .unwrap_or(root)
        };
        governing.insert(*place, node);
    }

    let last_attended = voices
        .iter()
        .filter_map(|voice| {
            state
                .last_opportunity_at
                .get(voice)
                .map(|at| (*voice, *at))
        })
        .collect();

    let populations = voices
        .iter()
        .copied()
        .filter(|voice| {
            state
                .subjects
                .get(voice)
                .is_some_and(|record| record.kind == SubjectKind::Population)
        })
        .collect();

    Hierarchy {
        root,
        nodes,
        home,
        last_attended,
        populations,
        governing,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::patch::{
        AuthorityGrant, AuthorityKindName, EntityRecord, Office, OfficeName, Position,
    };
    use crate::{
        ControllerAssignment, ControllerId, DecisionScope, PrincipalId, SubjectState,
    };

    pub(crate) struct Fixture {
        pub(crate) state: WorldState,
        next: u128,
    }

    impl Fixture {
        pub(crate) fn new() -> Self {
            Self {
                state: WorldState::empty(
                    WorldId(Uuid::from_u128(0xfeed)),
                    PrincipalId::new("owner"),
                    "Hierarchy".into(),
                    None,
                ),
                next: 1,
            }
        }

        fn uuid(&mut self) -> Uuid {
            self.next += 1;
            Uuid::from_u128(self.next)
        }

        pub(crate) fn place(&mut self, label: &str, container: Option<EntityId>) -> EntityId {
            let id = EntityId(self.uuid());
            self.state.entities.insert(
                id,
                EntityRecord {
                    label: label.into(),
                    kind: EntityKind::Place,
                    container,
                    scale: None,
                },
            );
            id
        }

        pub(crate) fn subject(&mut self, label: &str, kind: SubjectKind, at: Option<EntityId>) -> SubjectId {
            let id = SubjectId(self.uuid());
            let controller_id = ControllerId(self.uuid());
            self.state.subjects.insert(
                id,
                SubjectState {
                    label: label.into(),
                    kind,
                    import_key: None,
                },
            );
            self.state.controller_assignments.insert(
                DecisionScope { subject_id: id },
                ControllerAssignment::NarrativePersona { controller_id },
            );
            if let Some(place) = at {
                self.state.positions.insert(id, Position { place });
            }
            id
        }

        pub(crate) fn player(&mut self, at: EntityId) -> SubjectId {
            let id = self.subject("Player", SubjectKind::Person, Some(at));
            let controller_id = ControllerId(self.uuid());
            self.state.controller_assignments.insert(
                DecisionScope { subject_id: id },
                ControllerAssignment::Human {
                    controller_id,
                    principal: PrincipalId::new("player"),
                },
            );
            id
        }

        pub(crate) fn office(&mut self, institution: SubjectId, name: &str, incumbent: SubjectId) {
            self.state.selection.entry(institution).or_default().insert(
                OfficeName(name.into()),
                Office {
                    incumbent: Some(incumbent),
                    delegated: [AuthorityKindName("rule".into())].into(),
                },
            );
        }

        pub(crate) fn grant(&mut self, holder: SubjectId, over: AuthorityTarget) {
            self.state.authority.entry(holder).or_default().insert(AuthorityGrant {
                kind: AuthorityKindName("rule".into()),
                over,
            });
        }
    }

    fn parent_of(hierarchy: &Hierarchy, node: NodeId) -> Option<NodeId> {
        hierarchy.nodes[&node].parent
    }

    fn inst(hierarchy: &Hierarchy, world: &WorldState, subject: SubjectId) -> NodeId {
        let id = NodeId::of(world.world_id, &NodeAnchor::Institution(subject));
        assert!(hierarchy.nodes.contains_key(&id), "no institution node");
        id
    }

    #[test]
    fn hierarchy_is_deterministic_and_ids_survive_an_unrelated_commit() {
        let mut f = Fixture::new();
        let town = f.place("Town", None);
        let council = f.subject("Council", SubjectKind::Institution, None);
        let alice = f.subject("Alice", SubjectKind::Person, Some(town));
        f.grant(council, AuthorityTarget::PlaceSubtree(town));
        f.office(council, "mayor", alice);
        let first = derive_hierarchy(&f.state);
        assert_eq!(first, derive_hierarchy(&f.state));
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&derive_hierarchy(&f.state)).unwrap()
        );
        // Time passes and an unrelated subject acts: no node changes identity.
        f.state.now = FictionalMinutes(500);
        f.state.revision += 7;
        f.state.last_opportunity_at.insert(alice, FictionalMinutes(40));
        let later = derive_hierarchy(&f.state);
        assert_eq!(
            first.nodes.keys().collect::<Vec<_>>(),
            later.nodes.keys().collect::<Vec<_>>()
        );
        assert_eq!(first.home, later.home);
        assert_eq!(later.last_attended.get(&alice), Some(&FictionalMinutes(40)));
        assert!(first.last_attended.is_empty());
        // The same anchor in another world is another node.
        let other = NodeId::of(WorldId(Uuid::from_u128(0xbeef)), &NodeAnchor::World);
        assert_ne!(other, first.root());
    }

    #[test]
    fn every_voice_has_exactly_one_home_and_a_chain_to_the_root() {
        let mut f = Fixture::new();
        let region = f.place("Region", None);
        let town = f.place("Town", Some(region));
        let tavern = f.place("Tavern", Some(town));
        let empire = f.subject("Empire", SubjectKind::Institution, None);
        let council = f.subject("Council", SubjectKind::Institution, Some(town));
        let guild = f.subject("Guild", SubjectKind::Institution, Some(tavern));
        let folk = f.subject("Townsfolk", SubjectKind::Population, Some(town));
        let alice = f.subject("Alice", SubjectKind::Person, Some(tavern));
        let bob = f.subject("Bob", SubjectKind::Person, Some(region));
        let nowhere = f.subject("Drifter", SubjectKind::Person, None);
        let player = f.player(tavern);
        f.grant(empire, AuthorityTarget::Subject(council));
        f.grant(council, AuthorityTarget::PlaceSubtree(town));
        f.office(guild, "master", alice);
        let hierarchy = derive_hierarchy(&f.state);

        let voices = [empire, council, guild, folk, alice, bob, nowhere];
        for voice in voices {
            let mut at = hierarchy.home[&voice];
            let mut seen = BTreeSet::new();
            loop {
                assert!(seen.insert(at), "a chain revisited a node");
                match parent_of(&hierarchy, at) {
                    Some(up) => at = up,
                    None => break,
                }
            }
            assert_eq!(at, hierarchy.root(), "a chain ended off the root");
            // Exactly one place holds it: as a child node or as a loose subject.
            let holders = hierarchy
                .nodes
                .values()
                .filter(|node| node.loose.contains(&voice) || {
                    node.anchor == NodeAnchor::Institution(voice)
                })
                .count();
            assert_eq!(holders, 1, "a voice is held by {holders} nodes");
        }
        assert_eq!(hierarchy.home.len(), voices.len() + 1, "the player is placed too");
        assert!(hierarchy.home.contains_key(&player));
        // A population is a single loose voice, hung by the same rule.
        assert_eq!(hierarchy.home[&folk], inst(&hierarchy, &f.state, council));
        assert_eq!(hierarchy.home[&nowhere], hierarchy.root());
        // Children and parents agree.
        for node in hierarchy.nodes.values() {
            for child in &node.children {
                assert_eq!(hierarchy.nodes[child].parent, Some(node.id));
            }
        }
    }

    #[test]
    fn institutions_come_before_places() {
        let mut f = Fixture::new();
        let town = f.place("Town", None);
        let tap_room = f.place("Tap-room", Some(town));
        let field = f.place("Field", None);
        let council = f.subject("Council", SubjectKind::Institution, None);
        let guild = f.subject("Guild", SubjectKind::Institution, None);
        let in_guild = f.subject("Guildsman", SubjectKind::Person, Some(tap_room));
        let plain = f.subject("Drinker", SubjectKind::Person, Some(tap_room));
        let farmer = f.subject("Farmer", SubjectKind::Person, Some(field));
        f.grant(council, AuthorityTarget::PlaceSubtree(town));
        f.office(guild, "member", in_guild);
        let hierarchy = derive_hierarchy(&f.state);
        assert_eq!(hierarchy.home[&in_guild], inst(&hierarchy, &f.state, guild));
        assert_eq!(hierarchy.home[&plain], inst(&hierarchy, &f.state, council));
        let field_node = NodeId::of(f.state.world_id, &NodeAnchor::Place(field));
        assert_eq!(hierarchy.home[&farmer], field_node);
        assert_eq!(parent_of(&hierarchy, field_node), Some(hierarchy.root()));
        // A place node exists only where somebody hangs from it.
        assert_eq!(
            hierarchy
                .nodes
                .values()
                .filter(|node| matches!(node.anchor, NodeAnchor::Place(_)))
                .count(),
            1
        );
    }

    #[test]
    fn an_authority_grant_over_the_subject_beats_a_place_grant() {
        let mut f = Fixture::new();
        let town = f.place("Town", None);
        let council = f.subject("Council", SubjectKind::Institution, None);
        let temple = f.subject("Temple", SubjectKind::Institution, None);
        let priest = f.subject("Priest", SubjectKind::Person, Some(town));
        f.grant(council, AuthorityTarget::PlaceSubtree(town));
        f.grant(temple, AuthorityTarget::Subject(priest));
        let hierarchy = derive_hierarchy(&f.state);
        assert_eq!(hierarchy.home[&priest], inst(&hierarchy, &f.state, temple));
    }

    #[test]
    fn the_innermost_place_grant_governs_and_several_offices_pick_the_smaller_body() {
        let mut f = Fixture::new();
        let region = f.place("Region", None);
        let town = f.place("Town", Some(region));
        let crown = f.subject("Crown", SubjectKind::Institution, None);
        let council = f.subject("Council", SubjectKind::Institution, None);
        let big = f.subject("Big", SubjectKind::Institution, None);
        let small = f.subject("Small", SubjectKind::Institution, None);
        let walker = f.subject("Walker", SubjectKind::Person, Some(town));
        let other_a = f.subject("A", SubjectKind::Person, None);
        let other_b = f.subject("B", SubjectKind::Person, None);
        let sitter = f.subject("Sitter", SubjectKind::Person, Some(town));
        f.grant(crown, AuthorityTarget::PlaceSubtree(region));
        f.grant(council, AuthorityTarget::PlaceSubtree(town));
        f.office(big, "a", other_a);
        f.office(big, "b", other_b);
        f.office(big, "c", sitter);
        f.office(small, "a", sitter);
        let hierarchy = derive_hierarchy(&f.state);
        assert_eq!(hierarchy.home[&walker], inst(&hierarchy, &f.state, council));
        assert_eq!(hierarchy.home[&sitter], inst(&hierarchy, &f.state, small));
    }

    #[test]
    fn a_cycle_is_broken_at_its_lowest_id() {
        let mut f = Fixture::new();
        let one = f.subject("One", SubjectKind::Institution, None);
        let two = f.subject("Two", SubjectKind::Institution, None);
        f.grant(one, AuthorityTarget::Subject(two));
        f.grant(two, AuthorityTarget::Subject(one));
        let (low, high) = if one < two { (one, two) } else { (two, one) };
        let hierarchy = derive_hierarchy(&f.state);
        assert_eq!(hierarchy.home[&low], hierarchy.root());
        assert_eq!(hierarchy.home[&high], inst(&hierarchy, &f.state, low));
    }

    #[test]
    fn a_tail_leading_into_a_cycle_keeps_its_parent_when_the_cycle_breaks() {
        let mut f = Fixture::new();
        let tail = f.subject("Tail", SubjectKind::Institution, None);
        let one = f.subject("One", SubjectKind::Institution, None);
        let two = f.subject("Two", SubjectKind::Institution, None);
        f.grant(one, AuthorityTarget::Subject(tail));
        f.grant(one, AuthorityTarget::Subject(two));
        f.grant(two, AuthorityTarget::Subject(one));
        let hierarchy = derive_hierarchy(&f.state);
        assert_eq!(hierarchy.home[&tail], inst(&hierarchy, &f.state, one));
        assert_eq!(hierarchy.home[&one], hierarchy.root());
        assert_eq!(hierarchy.home[&two], inst(&hierarchy, &f.state, one));
    }

    #[test]
    fn the_player_is_placed_and_never_a_voice() {
        let mut f = Fixture::new();
        let town = f.place("Town", None);
        let council = f.subject("Council", SubjectKind::Institution, None);
        let player = f.player(town);
        f.grant(council, AuthorityTarget::PlaceSubtree(town));
        f.office(council, "seat", player);
        let hierarchy = derive_hierarchy(&f.state);
        assert_eq!(hierarchy.home[&player], inst(&hierarchy, &f.state, council));
        assert!(
            hierarchy
                .nodes
                .values()
                .all(|node| node.voice != Some(player) && !node.loose.contains(&player))
        );
        assert!(!hierarchy.last_attended.contains_key(&player));
    }

    #[test]
    fn the_focus_path_follows_governance() {
        let mut f = Fixture::new();
        let town = f.place("Town", None);
        let tap_room = f.place("Tap-room", Some(town));
        let heath = f.place("Heath", None);
        let empire = f.subject("Empire", SubjectKind::Institution, None);
        let council = f.subject("Council", SubjectKind::Institution, None);
        f.subject("Drinker", SubjectKind::Person, Some(tap_room));
        f.grant(council, AuthorityTarget::PlaceSubtree(town));
        f.grant(empire, AuthorityTarget::Subject(council));
        let hierarchy = derive_hierarchy(&f.state);
        assert_eq!(
            hierarchy.focus_path(tap_room),
            vec![
                inst(&hierarchy, &f.state, council),
                inst(&hierarchy, &f.state, empire),
                hierarchy.root(),
            ]
        );
        // An ungoverned place is governed by the root alone.
        assert_eq!(hierarchy.focus_path(heath), vec![hierarchy.root()]);
    }

    #[test]
    fn a_place_node_hangs_from_the_nearest_enclosing_place_node() {
        let mut f = Fixture::new();
        let region = f.place("Region", None);
        let hamlet = f.place("Hamlet", Some(region));
        let barn = f.place("Barn", Some(hamlet));
        f.subject("Reeve", SubjectKind::Person, Some(region));
        f.subject("Hand", SubjectKind::Person, Some(barn));
        let hierarchy = derive_hierarchy(&f.state);
        let region_node = NodeId::of(f.state.world_id, &NodeAnchor::Place(region));
        let barn_node = NodeId::of(f.state.world_id, &NodeAnchor::Place(barn));
        assert_eq!(parent_of(&hierarchy, barn_node), Some(region_node));
        assert_eq!(
            hierarchy.focus_path(hamlet),
            vec![region_node, hierarchy.root()]
        );
    }
}
