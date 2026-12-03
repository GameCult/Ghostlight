//! The DM's gears: one timeline's standing knobs for the world beyond the room.
//!
//! The document is scheduling state, never world truth. It holds how often each
//! distance band takes a turn, how far the focus opens, how many node turns a
//! wave may spend, what each background lane may spend in one post-turn window,
//! the focus the DM added with a lease in fictional minutes, and the nodes the
//! DM asked to run now. The planner and the elaborator's sweep read it; nothing
//! else decides how much the world beyond the room moves. The DM changes it only
//! through the `tune` and `run_world` tools, and the player's own place is never
//! in it: that focus is derived from the world each time.
//!
//! Demotion is lazy. A lease names the fictional minute it ends at; past it the
//! entry is simply not focus, and the next `tune` drops it from the document.
//! Every wave records the knobs it planned under.

use anyhow::Context;
use chrono::Utc;
use cultcache_rs::{CacheBackingStore, CultCacheEnvelope, OwnedRedbMessagePackBackingStore};
use ghostlight::{
    CoverBudget, EntityId, GestaltKnobs, Hierarchy, LaneTokens, NodeAnchor, NodeId, RecordedKnobs, SubjectId,
    SubjectKind, TickMinutes, WorldSnapshot, id_text, id_text_matches, node_label,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{ops::RangeInclusive, path::Path, sync::Arc};
use tokio::sync::Mutex;

const TYPE: &str = "ghostlight.dungeon_gestalt_knobs.v1";
const KEY: &str = "knobs";

/// The longest a band period or a lease may be: the clock's own span.
const LONGEST_MINUTES: i64 = 525_600;
const MOST_BANDS: usize = 8;
const DEPTHS: RangeInclusive<i64> = 1..=8;
const NODE_TURNS: RangeInclusive<i64> = 1..=32;
const MOST_ALLOWANCE: i64 = 5_000_000;
/// Leases and forced nodes the document holds at once.
const MOST_ENTRIES: usize = 8;

/// What a focus entry or a forced run names: a place, or an institution whose
/// node it is. Both are ids `table_view` prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Target {
    Place(EntityId),
    Institution(SubjectId),
}

impl Target {
    /// What the world calls the target, `-` when it no longer holds it.
    pub(crate) fn label(&self, world: &WorldSnapshot) -> String {
        target_label(self, world)
    }

    fn text(&self) -> String {
        match self {
            Self::Place(id) => id_text(id),
            Self::Institution(id) => id_text(id),
        }
    }

    /// The node this target stands for in `hierarchy`: the node that governs a
    /// place, an institution's own node. None for an institution the hierarchy
    /// no longer holds.
    pub(crate) fn node(&self, hierarchy: &Hierarchy) -> Option<NodeId> {
        match self {
            Self::Place(place) => hierarchy.focus_path(*place).first().copied(),
            Self::Institution(subject) => hierarchy
                .nodes
                .values()
                .find(|node| node.anchor == NodeAnchor::Institution(*subject))
                .map(|node| node.id),
        }
    }
}

/// A focus entry the DM added: it holds until the world's clock reaches `until`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Lease {
    pub(crate) target: Target,
    pub(crate) until: u64,
}

/// One timeline's knobs, document `ghostlight.dungeon_gestalt_knobs.v1`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DmKnobs {
    pub(crate) knobs: RecordedKnobs,
    /// What each background lane may spend in one post-turn window.
    pub(crate) allowances: LaneTokens,
    pub(crate) focus: Vec<Lease>,
    /// Nodes the DM asked to run in the next post-turn wave; that wave takes them.
    pub(crate) forced: Vec<Target>,
}

impl Default for DmKnobs {
    /// A Begin's knobs: bands of an hour, six hours, a day and a week by
    /// distance from the focus, the focus opened two nodes up, four node turns
    /// a wave, each node's cover at four cells of six, and the allowances sized
    /// to what the retired four-session sweep and its wave were: no cost has
    /// been measured yet, so the DM tunes from the averages its view prints.
    fn default() -> Self {
        Self {
            knobs: RecordedKnobs {
                bands: vec![60, 360, 1440, 10_080],
                depth: 2,
                max_node_turns: 4,
                cells: 4,
                constituent_cap: 6,
                urgency_slots: 1,
            },
            allowances: LaneTokens { wave: 200_000, elaboration: 200_000 },
            focus: Vec::new(),
            forced: Vec::new(),
        }
    }
}

impl DmKnobs {
    /// The planner's knobs. A document whose values the planner would refuse
    /// never reaches it: `tune` admits only values this reads.
    pub(crate) fn gestalt(&self) -> anyhow::Result<GestaltKnobs> {
        let bands = self
            .knobs
            .bands
            .iter()
            .map(|minutes| TickMinutes::new(*minutes).with_context(|| format!("band {minutes} is outside the clock's span")))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let knobs = GestaltKnobs {
            bands,
            depth: self.knobs.depth,
            max_node_turns: self.knobs.max_node_turns,
            cover: CoverBudget {
                cells: self.knobs.cells,
                constituent_cap: self.knobs.constituent_cap,
                urgency_slots: self.knobs.urgency_slots,
            },
        };
        knobs.validate()?;
        Ok(knobs)
    }

    /// The DM's focus entries still holding at fictional minute `now`.
    pub(crate) fn standing(&self, now: u64) -> impl Iterator<Item = &Lease> {
        self.focus.iter().filter(move |lease| lease.until > now)
    }
}

/// The timeline's knobs in one CultCache file.
pub(crate) struct KnobStore {
    store: OwnedRedbMessagePackBackingStore,
    knobs: DmKnobs,
}

pub(crate) type KnobLog = Arc<Mutex<KnobStore>>;

impl KnobStore {
    /// Opens the file, writing a Begin's knobs into a timeline that has none.
    pub(crate) fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let store = OwnedRedbMessagePackBackingStore::new(path.as_ref())?;
        store.validate_path_identity().context("knob store path identity is invalid")?;
        let mut rows = store.pull_all()?;
        let knobs = match rows.pop() {
            None => None,
            Some(row) => {
                anyhow::ensure!(rows.is_empty() && row.r#type == TYPE && row.key == KEY, "the knob store holds a foreign record");
                Some(rmp_serde::from_slice::<DmKnobs>(&row.payload).context("the knobs did not decode")?)
            }
        };
        let mut opened = Self { store, knobs: knobs.clone().unwrap_or_default() };
        opened.knobs.gestalt().context("the stored knobs are not plannable")?;
        if knobs.is_none() {
            opened.replace(opened.knobs.clone())?;
        }
        Ok(opened)
    }

    pub(crate) fn current(&self) -> DmKnobs {
        self.knobs.clone()
    }

    pub(crate) fn replace(&mut self, knobs: DmKnobs) -> anyhow::Result<()> {
        let row = CultCacheEnvelope {
            key: KEY.into(),
            r#type: TYPE.into(),
            payload: rmp_serde::to_vec_named(&knobs)?,
            stored_at: Utc::now().to_rfc3339(),
            schema_id: Some(TYPE.into()),
        };
        self.store.validate_path_identity().context("knob store ownership was lost")?;
        self.store.push(&row)?;
        self.knobs = knobs;
        Ok(())
    }
}

/// A whole number inside `range`, or the refusal quoting what was given.
fn whole(name: &str, value: &Value, range: RangeInclusive<i64>) -> Result<i64, String> {
    let Some(number) = value.as_i64() else {
        return Err(format!("{name} must be a whole number, got {value}"));
    };
    if range.contains(&number) {
        Ok(number)
    } else {
        Err(format!("{name} {number} is refused: it must be {} to {}", range.start(), range.end()))
    }
}

/// The place or institution `text` names, by the id `table_view` prints.
fn resolve(text: &str, world: &WorldSnapshot) -> Result<Target, String> {
    if let Some(place) = world.places.iter().find(|place| id_text_matches(place.id, text)) {
        return Ok(Target::Place(place.id));
    }
    match world.subjects.iter().find(|subject| id_text_matches(subject.id, text)) {
        Some(subject) if subject.kind == SubjectKind::Institution && !subject.retired => {
            Ok(Target::Institution(subject.id))
        }
        Some(subject) => Err(format!(
            "`{text}` names {}, which is not an institution; name its place or its institution",
            subject.label
        )),
        None => Err(format!("`{text}` names no place or institution in the world")),
    }
}

fn arguments_object(arguments: &str, tool: &str) -> Result<serde_json::Map<String, Value>, String> {
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(fields)) => Ok(fields),
        _ => Err(format!("{tool}'s arguments are not a JSON object: `{arguments}`")),
    }
}

fn texts(name: &str, value: &Value) -> Result<Vec<String>, String> {
    let Some(items) = value.as_array() else {
        return Err(format!("{name} must be a list, got {value}"));
    };
    items
        .iter()
        .map(|item| item.as_str().map(str::to_owned).ok_or_else(|| format!("{name} holds {item}, which is not an id")))
        .collect()
}

/// `tune`'s arguments applied to `current` at fictional minute `now`: the new
/// knobs and what changed, or the refusal naming the first value outside its
/// bound. Nothing changes unless every value is admitted.
pub(crate) fn tune(
    current: &DmKnobs,
    arguments: &str,
    world: &WorldSnapshot,
    now: u64,
) -> Result<(DmKnobs, String), String> {
    let fields = arguments_object(arguments, "tune")?;
    let mut next = current.clone();
    next.focus.retain(|lease| lease.until > now);
    let mut changed = Vec::new();
    for (name, value) in &fields {
        match name.as_str() {
            "bands" => {
                let items = value.as_array().ok_or_else(|| format!("bands must be a list, got {value}"))?;
                if items.is_empty() || items.len() > MOST_BANDS {
                    return Err(format!("bands holds {} periods, refused: it takes 1 to {MOST_BANDS}", items.len()));
                }
                next.knobs.bands = items
                    .iter()
                    .map(|item| whole("band", item, 1..=LONGEST_MINUTES).map(|minutes| minutes as u32))
                    .collect::<Result<_, _>>()?;
                changed.push(format!("bands {:?} minutes", next.knobs.bands));
            }
            "depth" => {
                next.knobs.depth = whole("depth", value, DEPTHS)? as u8;
                changed.push(format!("depth {}", next.knobs.depth));
            }
            "max_node_turns" => {
                next.knobs.max_node_turns = whole("max_node_turns", value, NODE_TURNS)? as u16;
                changed.push(format!("max_node_turns {}", next.knobs.max_node_turns));
            }
            "wave_allowance" => {
                next.allowances.wave = whole("wave_allowance", value, 0..=MOST_ALLOWANCE)? as u64;
                changed.push(format!("wave allowance {} tokens", next.allowances.wave));
            }
            "elaboration_allowance" => {
                next.allowances.elaboration = whole("elaboration_allowance", value, 0..=MOST_ALLOWANCE)? as u64;
                changed.push(format!("elaboration allowance {} tokens", next.allowances.elaboration));
            }
            "focus_remove" => {
                for text in texts("focus_remove", value)? {
                    let before = next.focus.len();
                    next.focus.retain(|lease| lease.target.text() != text);
                    if next.focus.len() == before {
                        return Err(format!("`{text}` is not one of your focus entries"));
                    }
                    changed.push(format!("focus on {text} removed"));
                }
            }
            "focus_add" => {}
            other => return Err(format!("tune takes no `{other}`")),
        }
    }
    if let Some(value) = fields.get("focus_add") {
        let items = value.as_array().ok_or_else(|| format!("focus_add must be a list, got {value}"))?;
        for item in items {
            let entry = item.as_object().ok_or_else(|| format!("focus_add holds {item}, which is not an entry"))?;
            let text = entry
                .get("target")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("focus_add entry {item} names no target"))?;
            let minutes = whole("lease_minutes", entry.get("lease_minutes").unwrap_or(&Value::Null), 1..=LONGEST_MINUTES)?;
            let target = resolve(text, world)?;
            next.focus.retain(|lease| lease.target != target);
            next.focus.push(Lease { target, until: now.saturating_add(minutes as u64) });
            changed.push(format!("focus on {text} for {minutes} minutes"));
        }
    }
    if changed.is_empty() {
        return Err("tune changed nothing: name bands, depth, max_node_turns, wave_allowance, elaboration_allowance, focus_add or focus_remove".into());
    }
    if next.focus.len() > MOST_ENTRIES {
        return Err(format!("{} focus entries is refused: {MOST_ENTRIES} at most", next.focus.len()));
    }
    next.gestalt().map_err(|error| error.to_string())?;
    Ok((next, format!("tuned: {}. Allowances bind the window already open too: a lane held above its new allowance is exhausted.", changed.join("; "))))
}

/// `run_world`'s arguments: the targets it names, resolved against the world.
pub(crate) fn run_world(arguments: &str, world: &WorldSnapshot) -> Result<Vec<Target>, String> {
    let fields = arguments_object(arguments, "run_world")?;
    let value = fields.get("targets").ok_or_else(|| format!("run_world needs `targets`: `{arguments}`"))?;
    let mut targets = Vec::new();
    for text in texts("targets", value)? {
        let target = resolve(&text, world)?;
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    if targets.is_empty() || targets.len() > MOST_ENTRIES {
        return Err(format!("run_world takes 1 to {MOST_ENTRIES} targets, got {}", targets.len()));
    }
    Ok(targets)
}

/// Average tokens a node turn cost, by band, from the waves the timeline has
/// closed: `(average, node turns)` for each band, the last band taking every
/// distance beyond it.
pub(crate) fn band_costs(nodes: impl Iterator<Item = (u8, u64)>, bands: usize) -> Vec<(u64, u64)> {
    let mut totals = vec![(0u64, 0u64); bands];
    for (distance, tokens) in nodes {
        let band = usize::from(distance).min(bands - 1);
        totals[band].0 += tokens;
        totals[band].1 += 1;
    }
    totals
        .into_iter()
        .map(|(tokens, turns)| (tokens.checked_div(turns).unwrap_or(0), turns))
        .collect()
}

/// The section of the DM's opening view that shows its gears: the knobs, where
/// attention is, what is queued and what each band has cost.
pub(crate) fn gears_view(
    knobs: &DmKnobs,
    world: &WorldSnapshot,
    hierarchy: &Hierarchy,
    player_places: &[EntityId],
    costs: &[(u64, u64)],
) -> String {
    let mut out = String::from(
        "The world beyond the room, and the gears you may turn (`tune`, `run_world`; time stays yours, and nothing here runs a node that is not due unless you ask):\n",
    );
    let bands: Vec<String> = knobs.knobs.bands.iter().map(u32::to_string).collect();
    out.push_str(&format!(
        "- Bands, minutes between a node's turns by distance from the focus, nearest first: {}. Depth {} (nodes open along each focus path), at most {} node turns a wave.\n",
        bands.join(", "),
        knobs.knobs.depth,
        knobs.knobs.max_node_turns
    ));
    out.push_str(&format!(
        "- Allowances in one post-turn window: wave {} tokens, elaboration {} tokens.\n",
        knobs.allowances.wave, knobs.allowances.elaboration
    ));
    for place in player_places {
        let path: Vec<String> = hierarchy.focus_path(*place).into_iter().map(|node| node_label(node, world, hierarchy)).collect();
        out.push_str(&format!("- The player's focus runs {}.\n", path.join(" > ")));
    }
    for lease in knobs.standing(world.now.0) {
        out.push_str(&format!(
            "- Your focus: {} [{}], {} more minutes.\n",
            target_label(&lease.target, world),
            lease.target.text(),
            lease.until - world.now.0
        ));
    }
    if !knobs.forced.is_empty() {
        let named: Vec<String> = knobs.forced.iter().map(|target| target_label(target, world)).collect();
        out.push_str(&format!("- Asked to run in this turn's wave: {}.\n", named.join(", ")));
    }
    let spent: Vec<String> = costs
        .iter()
        .enumerate()
        .map(|(band, (average, turns))| {
            if *turns == 0 {
                format!("band {band}: no node turn yet")
            } else {
                format!("band {band}: {average} tokens over {turns} node turns")
            }
        })
        .collect();
    out.push_str(&format!("- What a node turn has cost on average: {}.\n\n", spent.join("; ")));
    out
}

pub(crate) fn target_label(target: &Target, world: &WorldSnapshot) -> String {
    match target {
        Target::Place(id) => world.places.iter().find(|place| place.id == *id).map(|place| place.label.clone()),
        Target::Institution(id) => world.subjects.iter().find(|subject| subject.id == *id).map(|subject| subject.label.clone()),
    }
    .unwrap_or_else(|| "-".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{play::tests::ScriptedPort, waves::tests::Fixture};
    use serde_json::json;

    fn opaque<T: serde::de::DeserializeOwned>() -> T {
        serde_json::from_value(json!(uuid::Uuid::new_v4().to_string())).unwrap()
    }

    /// A world with a player, a Warden and two places, and the id of each place.
    async fn world() -> (WorldSnapshot, Hierarchy, EntityId, EntityId) {
        let fixture = Fixture::new().await;
        let (timelines, _stopped) = fixture.open(ScriptedPort::new(vec![]));
        let host = timelines.host(&fixture.id).await.unwrap();
        let world = host.world.snapshot().await.unwrap();
        let hierarchy = host.world.hierarchy().await.unwrap();
        let place = |label: &str| world.places.iter().find(|place| place.label == label).unwrap().id;
        let (commons, gate) = (place("The Commons"), place("Gatehouse"));
        (world, hierarchy, commons, gate)
    }

    /// The same world with `count` more places declared, and every place's id.
    async fn crowded_world(count: usize) -> (WorldSnapshot, Vec<EntityId>) {
        let fixture = Fixture::new().await;
        let (timelines, _stopped) = fixture.open(ScriptedPort::new(vec![]));
        let host = timelines.host(&fixture.id).await.unwrap();
        let declared: Vec<String> = (0..count)
            .map(|number| json!({"handle": format!("p{number}"), "label": format!("Place {number}"), "container": null}).to_string())
            .collect();
        let calls: Vec<(&str, &str)> = declared.iter().map(|call| ("declare_place", call.as_str())).collect();
        let decoded = ghostlight::decode_authoring_calls(&calls).unwrap();
        ghostlight::PlayPort::new(host.world.clone())
            .submit_patch(ghostlight::CommandId::new(), decoded.patch)
            .await
            .unwrap();
        let world = host.world.snapshot().await.unwrap();
        let places = world.places.iter().map(|place| place.id).collect();
        (world, places)
    }

    fn refusal(current: &DmKnobs, world: &WorldSnapshot, arguments: serde_json::Value) -> String {
        tune(current, &arguments.to_string(), world, 0).expect_err("the call is refused")
    }

    /// Spec test `bad values refused`: a value outside its bound is refused
    /// whole, quoting the value, and a refused call leaves the document as it was.
    #[tokio::test]
    async fn a_value_outside_its_bound_is_refused_quoting_it() {
        let (world, _, commons, _) = world().await;
        let current = DmKnobs::default();
        assert!(refusal(&current, &world, json!({"bands": [60, -5]})).contains("band -5"));
        assert!(refusal(&current, &world, json!({"bands": [0]})).contains("band 0"));
        assert!(refusal(&current, &world, json!({"bands": [525_601]})).contains("band 525601"));
        assert!(refusal(&current, &world, json!({"bands": []})).contains("0 periods"));
        assert!(refusal(&current, &world, json!({"bands": [1, 2, 3, 4, 5, 6, 7, 8, 9]})).contains("9 periods"));
        assert!(refusal(&current, &world, json!({"depth": 0})).contains("depth 0"));
        assert!(refusal(&current, &world, json!({"depth": 9})).contains("depth 9"));
        assert!(refusal(&current, &world, json!({"depth": "deep"})).contains("\"deep\""));
        assert!(refusal(&current, &world, json!({"depth": 2.5})).contains("2.5"));
        assert!(refusal(&current, &world, json!({"max_node_turns": 0})).contains("max_node_turns 0"));
        assert!(refusal(&current, &world, json!({"max_node_turns": 33})).contains("max_node_turns 33"));
        assert!(refusal(&current, &world, json!({"wave_allowance": -1})).contains("wave_allowance -1"));
        assert!(refusal(&current, &world, json!({"elaboration_allowance": 5_000_001})).contains("5000001"));
        assert!(refusal(&current, &world, json!({"focus_remove": [id_text(commons)]})).contains("not one of your focus entries"));
        let lease = |minutes: i64| json!({"focus_add": [{"target": id_text(commons), "lease_minutes": minutes}]});
        assert!(refusal(&current, &world, lease(0)).contains("lease_minutes 0"));
        assert!(refusal(&current, &world, lease(525_601)).contains("lease_minutes 525601"));
        assert!(refusal(&current, &world, json!({"focus_add": [{"target": id_text(commons)}]})).contains("lease_minutes"));
        assert!(refusal(&current, &world, json!({"focus_add": [{"target": "nowhere", "lease_minutes": 5}]})).contains("`nowhere`"));
        assert!(refusal(&current, &world, json!({"depth": 3, "colour": "red"})).contains("`colour`"), "an unknown field is refused");
        assert!(refusal(&current, &world, json!({})).contains("changed nothing"));
        assert!(tune(&current, "[1]", &world, 0).unwrap_err().contains("not a JSON object"));
        let person = id_text(world.subjects.iter().find(|subject| subject.label == "Player").unwrap().id);
        assert!(refusal(&current, &world, json!({"focus_add": [{"target": person, "lease_minutes": 5}]})).contains("not an institution"));
        // One good field beside a bad one changes nothing: the call is refused whole.
        assert!(tune(&current, r#"{"depth": 4, "bands": [-1]}"#, &world, 0).is_err());
        assert_eq!(current, DmKnobs::default());
    }

    /// The values inside their bounds are applied, a lease is anchored at the
    /// clock the call was made at, and a lease the DM re-adds replaces its own.
    #[tokio::test]
    async fn a_tune_inside_its_bounds_applies_every_field() {
        let (world, _, commons, gate) = world().await;
        let current = DmKnobs::default();
        let asked = json!({
            "bands": [5, 525_600],
            "depth": 8,
            "max_node_turns": 32,
            "wave_allowance": 0,
            "elaboration_allowance": 5_000_000,
            "focus_add": [{"target": id_text(gate), "lease_minutes": 30}],
        });
        let eight = json!({"bands": [1, 2, 3, 4, 5, 6, 7, 8]});
        assert_eq!(tune(&current, &eight.to_string(), &world, 0).unwrap().0.knobs.bands.len(), 8, "eight periods is the most");
        let (next, said) = tune(&current, &asked.to_string(), &world, 100).unwrap();
        assert_eq!(next.knobs.bands, vec![5, 525_600]);
        assert_eq!((next.knobs.depth, next.knobs.max_node_turns), (8, 32));
        assert_eq!(next.allowances, LaneTokens { wave: 0, elaboration: 5_000_000 });
        assert_eq!(next.focus, vec![Lease { target: Target::Place(gate), until: 130 }]);
        assert_eq!(next.knobs.cells, current.knobs.cells, "the cover is not the DM\'s to tune");
        assert!(said.contains("depth 8") && said.contains("next window"), "{said}");

        let again = json!({"focus_add": [{"target": id_text(gate), "lease_minutes": 10}]});
        let (renewed, _) = tune(&next, &again.to_string(), &world, 110).unwrap();
        assert_eq!(renewed.focus, vec![Lease { target: Target::Place(gate), until: 120 }]);
        let (swapped, _) = tune(&renewed, &json!({"focus_remove": [id_text(gate)]}).to_string(), &world, 111).unwrap();
        assert!(swapped.focus.is_empty());
        let (dropped, _) = tune(&next, &json!({"depth": 1}).to_string(), &world, 130).unwrap();
        assert!(dropped.focus.is_empty(), "a lapsed lease is dropped by the next tune");
        let two = json!({"focus_add": [{"target": id_text(commons), "lease_minutes": 5}, {"target": id_text(gate), "lease_minutes": 5}]});
        assert_eq!(tune(&current, &two.to_string(), &world, 0).unwrap().0.focus.len(), 2);
    }

    /// Eight focus entries are the most: the ninth is refused whole, and an
    /// entry the DM already holds is renewed, not added.
    #[tokio::test]
    async fn the_document_holds_eight_focus_entries_and_no_more() {
        let (world, places) = crowded_world(8).await;
        let asked = |place: EntityId| json!({"focus_add": [{"target": id_text(place), "lease_minutes": 30}]}).to_string();
        let mut doc = DmKnobs::default();
        for place in &places[..8] {
            doc = tune(&doc, &asked(*place), &world, 0).unwrap().0;
        }
        assert_eq!(doc.focus.len(), 8, "eight entries are admitted");
        assert!(tune(&doc, &asked(places[8]), &world, 0).unwrap_err().contains("9 focus entries"));
        assert_eq!(tune(&doc, &asked(places[0]), &world, 5).unwrap().0.focus.len(), 8, "renewing is not adding");
        assert_eq!(tune(&doc, &asked(places[8]), &world, 30).unwrap().0.focus.len(), 1, "lapsed entries make room");
        let named = |count: usize| {
            let ids: Vec<String> = places[..count].iter().map(|place| id_text(*place)).collect();
            run_world(&json!({"targets": ids}).to_string(), &world)
        };
        assert_eq!(named(8).unwrap().len(), 8);
        assert!(named(9).unwrap_err().contains("got 9"));
    }

    /// An institution is named like a place and is the DM's focus or ask; a
    /// person is not.
    #[tokio::test]
    async fn an_institution_is_named_by_its_id_and_labelled_by_its_name() {
        let (mut world, hierarchy, _, _) = world().await;
        let warden = world.subjects.iter().find(|subject| subject.label == "Warden").unwrap().id;
        let asked = json!({"focus_add": [{"target": id_text(warden), "lease_minutes": 30}]}).to_string();
        let (doc, _) = tune(&DmKnobs::default(), &asked, &world, 0).unwrap();
        assert_eq!(doc.focus, vec![Lease { target: Target::Institution(warden), until: 30 }]);
        assert_eq!(run_world(&json!({"targets": [id_text(warden)]}).to_string(), &world).unwrap(), vec![Target::Institution(warden)]);
        let mut retired = world.clone();
        retired.subjects.iter_mut().find(|subject| subject.id == warden).unwrap().retired = true;
        assert!(tune(&DmKnobs::default(), &asked, &retired, 0).unwrap_err().contains("not an institution"), "a retired institution is not named");
        world.now = ghostlight::FictionalMinutes(0);
        let view = gears_view(&doc, &world, &hierarchy, &[], &[(0, 0)]);
        assert!(view.contains(&format!("Your focus: Warden [{}], 30 more minutes.", id_text(warden))), "{view}");
    }

    #[tokio::test]
    async fn run_world_names_places_and_institutions_the_view_prints() {
        let (world, _, commons, gate) = world().await;
        let named = |ids: Vec<String>| run_world(&json!({"targets": ids}).to_string(), &world);
        assert_eq!(
            named(vec![id_text(gate), id_text(commons), id_text(gate)]).unwrap(),
            vec![Target::Place(gate), Target::Place(commons)],
            "each target once, in the order named"
        );
        assert!(named(vec![]).unwrap_err().contains("1 to 8 targets"));
        assert!(named(vec!["nowhere".into()]).unwrap_err().contains("`nowhere`"));
        assert!(run_world("{}", &world).unwrap_err().contains("needs `targets`"));
        assert!(run_world(r#"{"targets":"all"}"#, &world).unwrap_err().contains("must be a list"));
        assert!(run_world(r#"{"targets":[3]}"#, &world).unwrap_err().contains("not an id"));
    }

    /// A target is the node that governs it: a place's governing node, an
    /// institution's own, none for an institution the world no longer holds.
    #[tokio::test]
    async fn a_target_is_the_node_that_governs_it() {
        let (world, hierarchy, commons, gate) = world().await;
        let anchor = |target: Target| hierarchy.nodes[&target.node(&hierarchy).unwrap()].anchor;
        assert_eq!(anchor(Target::Place(commons)), NodeAnchor::Place(commons));
        assert_eq!(anchor(Target::Place(gate)), NodeAnchor::Place(gate));
        let warden = world.subjects.iter().find(|subject| subject.label == "Warden").unwrap().id;
        assert_eq!(anchor(Target::Institution(warden)), NodeAnchor::Institution(warden));
        assert_eq!(Target::Institution(opaque::<SubjectId>()).node(&hierarchy), None);
    }

    #[test]
    fn a_stored_document_is_the_one_a_reopen_reads() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gestalt-knobs.cc");
        let mut kept = DmKnobs::default();
        {
            let mut store = KnobStore::open(&path).unwrap();
            assert_eq!(store.current(), DmKnobs::default(), "a Begin\'s knobs, written at first open");
            kept.knobs.depth = 5;
            kept.focus.push(Lease { target: Target::Place(opaque::<EntityId>()), until: 9 });
            kept.forced.push(Target::Institution(opaque::<SubjectId>()));
            store.replace(kept.clone()).unwrap();
        }
        assert_eq!(KnobStore::open(&path).unwrap().current(), kept);
    }

    #[test]
    fn a_document_the_planner_would_refuse_is_not_opened() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gestalt-knobs.cc");
        {
            let mut store = KnobStore::open(&path).unwrap();
            let mut broken = DmKnobs::default();
            broken.knobs.bands.clear();
            store.replace(broken).unwrap();
        }
        assert!(KnobStore::open(&path).is_err());
    }

    /// What a band costs on average is read from the node turns the closed waves
    /// report: a distance past the last band is the last band.
    #[test]
    fn a_bands_cost_is_the_average_of_its_node_turns() {
        let turns = [(0u8, 100u64), (0, 300), (1, 50), (9, 10), (3, 30)];
        assert_eq!(band_costs(turns.into_iter(), 3), vec![(200, 2), (50, 1), (20, 2)]);
        assert_eq!(band_costs(std::iter::empty(), 2), vec![(0, 0), (0, 0)]);
    }

    #[tokio::test]
    async fn the_view_prints_the_gears_where_attention_is_and_what_is_asked() {
        let (mut world, hierarchy, commons, gate) = world().await;
        world.now = ghostlight::FictionalMinutes(10);
        let mut knobs = DmKnobs::default();
        knobs.focus = vec![
            Lease { target: Target::Place(gate), until: 70 },
            Lease { target: Target::Place(commons), until: 10 },
        ];
        knobs.forced = vec![Target::Place(gate)];
        let view = gears_view(&knobs, &world, &hierarchy, &[commons], &[(200, 2), (0, 0), (0, 0), (0, 0)]);
        assert!(view.contains("60, 360, 1440, 10080. Depth 2"), "{view}");
        assert!(view.contains("wave 200000 tokens, elaboration 200000 tokens"));
        assert!(view.contains("The player\'s focus runs The Commons > world."));
        assert!(view.contains(&format!("Your focus: Gatehouse [{}], 60 more minutes.", id_text(gate))));
        assert!(!view.contains("Your focus: The Commons"), "a lapsed lease is not shown");
        assert!(view.contains("Asked to run in this turn\'s wave: Gatehouse."));
        assert!(view.contains("band 0: 200 tokens over 2 node turns; band 1: no node turn yet"));
    }
}
