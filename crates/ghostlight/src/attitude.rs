//! Attitude: how one subject regards another, as typed kernel state.
//!
//! The kernel stores *modifiers*, never an opinion. Each is a sourced, bounded,
//! possibly fading term (the Crusader Kings shape); `opinion` derives the sum on
//! demand and nothing stores it. A modifier points at one subject, or at a
//! *trait* (species, faction, a look, a rumour about a person) and a trait
//! modifier is prejudice: it applies to a subject only while the holder knows,
//! at `Believed` or better, a fact the world declared as evidence that the
//! subject carries that trait. A prejudice against outlanders does nothing to a
//! stranger the holder has never learned is one.
//!
//! The reducer is the only writer: `ResolvedOp::AdjustAttitude` and
//! `ResolvedOp::DeclareTrait` land here, through patches and affordance
//! effects. Persona prose, the narrator, and host code write nothing.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::clock::{FictionalMinutes, TickMinutes};
use super::patch::{Confidence, Ref};
use super::{CommandId, EntityId, SubjectId, WorldState};

/// The bound on one stored modifier and on a derived opinion: a grudge or a
/// fondness saturates here, so no run of insults reaches an unrecoverable
/// number and the model-facing schema can say the range.
pub(crate) const MAX_ATTITUDE: i16 = 100;

/// How many of an opinion's causes a view names. The rest are summed in.
pub(crate) const OPINION_CAUSES_SHOWN: usize = 3;

/// World-declared canonical text, kernel-opaque, `[a-z][a-z0-9_]{0,47}`: the
/// same shape as an authority kind, because it is the same kind of word.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(transparent)]
pub(crate) struct TraitName(pub(crate) String);

/// What a modifier regards.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "toward", content = "of", rename_all = "snake_case")]
pub(crate) enum AttitudeToward {
    Subject(SubjectId),
    Trait(TraitName),
}

/// Why a modifier exists. `Grievance` and `Favor` name the command that did the
/// deed, so one act is one row and two acts are two. `Rumour` is a belief the
/// holder acted on, and holds only while the holder still knows its fact.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub(crate) enum AttitudeCause {
    Prejudice,
    Grievance { command: CommandId },
    Favor { command: CommandId },
    Rumour { fact: EntityId },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttitudeKey {
    pub(crate) toward: AttitudeToward,
    pub(crate) cause: AttitudeCause,
}

/// Nonzero and within `MAX_ATTITUDE` by construction of every writer. `since`
/// is the world clock at the last write; with `decay` it sets how the term
/// fades, and with none the term is permanent.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttitudeModifier {
    pub(crate) delta: i16,
    pub(crate) since: FictionalMinutes,
    pub(crate) decay: Option<TickMinutes>,
}

/// The proposal-time twin of [`AttitudeToward`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "toward", content = "of", rename_all = "snake_case")]
pub(crate) enum AttitudeTowardRef {
    Subject(Ref<SubjectId>),
    Trait(TraitName),
}

/// What an authored declaration rests on. A deed is not one of these: a deed
/// is `AdjustAttitude`, whose cause the kernel derives from the command.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "basis", rename_all = "snake_case")]
pub(crate) enum AttitudeBasisRef {
    Prejudice,
    Rumour { fact: Ref<EntityId> },
}

/// One cause of a derived opinion, with the delta it contributes right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpinionCause {
    pub(crate) toward: AttitudeToward,
    pub(crate) cause: AttitudeCause,
    pub(crate) delta: i32,
}

/// Holder's regard for one subject: the clamped sum and its causes, strongest
/// first. Derived, never stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Opinion {
    pub(crate) total: i32,
    pub(crate) causes: Vec<OpinionCause>,
}

/// A modifier's contribution at `now`: a decaying term fades linearly to zero
/// across its period, truncating toward zero.
fn effective(modifier: &AttitudeModifier, now: FictionalMinutes) -> i32 {
    let delta = i64::from(modifier.delta);
    match modifier.decay {
        None => delta as i32,
        Some(period) => {
            let span = i64::from(period.minutes());
            let elapsed = i64::try_from(now.since(modifier.since)).unwrap_or(i64::MAX);
            if elapsed >= span {
                0
            } else {
                (delta * (span - elapsed) / span) as i32
            }
        }
    }
}

/// Whether `holder` holds `fact` at `Believed` or better. A doubted rumour
/// moves nobody.
fn believes(state: &WorldState, holder: SubjectId, fact: EntityId) -> bool {
    state
        .knowledge
        .get(&holder)
        .and_then(|held| held.get(&fact))
        .is_some_and(|entry| entry.confidence >= Confidence::Believed)
}

/// Whether the modifier at `key` applies to `subject` for `holder` right now.
fn applies(state: &WorldState, holder: SubjectId, key: &AttitudeKey, subject: SubjectId) -> bool {
    let reaches = match &key.toward {
        AttitudeToward::Subject(target) => *target == subject,
        AttitudeToward::Trait(name) => state
            .traits
            .get(&subject)
            .and_then(|carried| carried.get(name))
            .is_some_and(|evidence| evidence.iter().any(|fact| believes(state, holder, *fact))),
    };
    reaches
        && match &key.cause {
            AttitudeCause::Rumour { fact } => believes(state, holder, *fact),
            _ => true,
        }
}

/// `holder`'s opinion of `subject`: every applicable modifier, summed and
/// clamped. Causes with no remaining weight are dropped; ordered by strength,
/// then by key, so the answer is deterministic.
pub(crate) fn opinion(state: &WorldState, holder: SubjectId, subject: SubjectId) -> Opinion {
    let mut causes: Vec<(&AttitudeKey, OpinionCause)> = state
        .attitudes
        .get(&holder)
        .into_iter()
        .flatten()
        .filter(|(key, _)| applies(state, holder, key, subject))
        .map(|(key, modifier)| {
            (
                key,
                OpinionCause {
                    toward: key.toward.clone(),
                    cause: key.cause.clone(),
                    delta: effective(modifier, state.now),
                },
            )
        })
        .filter(|(_, cause)| cause.delta != 0)
        .collect();
    causes.sort_by(|(left_key, left), (right_key, right)| {
        right
            .delta
            .abs()
            .cmp(&left.delta.abs())
            .then_with(|| left_key.cmp(right_key))
    });
    let total = causes
        .iter()
        .map(|(_, cause)| cause.delta)
        .sum::<i32>()
        .clamp(-i32::from(MAX_ATTITUDE), i32::from(MAX_ATTITUDE));
    Opinion {
        total,
        causes: causes.into_iter().map(|(_, cause)| cause).collect(),
    }
}

/// Every subject `holder` has a nonzero opinion of, in subject order. The
/// candidates come from the holder's own rows, so the cost follows what the
/// holder feels, never the size of the world.
pub(crate) fn opinions_held(state: &WorldState, holder: SubjectId) -> BTreeMap<SubjectId, Opinion> {
    let Some(rows) = state.attitudes.get(&holder) else {
        return BTreeMap::new();
    };
    let mut candidates: BTreeSet<SubjectId> = BTreeSet::new();
    for key in rows.keys() {
        match &key.toward {
            AttitudeToward::Subject(target) => {
                candidates.insert(*target);
            }
            AttitudeToward::Trait(name) => candidates.extend(
                state
                    .traits
                    .iter()
                    .filter(|(_, carried)| carried.contains_key(name))
                    .map(|(subject, _)| *subject),
            ),
        }
    }
    candidates
        .into_iter()
        .map(|subject| (subject, opinion(state, holder, subject)))
        .filter(|(_, held)| !held.causes.is_empty())
        .collect()
}

/// The write: add `delta` to the modifier at `key`, saturating at
/// `MAX_ATTITUDE`, and restamp it. A modifier summed to zero is removed, so
/// absence is the only zero. Saturation at the bound is a legal write that
/// renews the term, which is what a grudge piling on a grudge is.
pub(crate) fn adjust(
    state: &mut WorldState,
    holder: SubjectId,
    key: AttitudeKey,
    delta: i16,
    decay: Option<TickMinutes>,
) {
    let held = state.attitudes.entry(holder).or_default();
    let current = held.get(&key).map_or(0, |modifier| i32::from(modifier.delta));
    let next = (current + i32::from(delta))
        .clamp(-i32::from(MAX_ATTITUDE), i32::from(MAX_ATTITUDE)) as i16;
    if next == 0 {
        held.remove(&key);
        if held.is_empty() {
            state.attitudes.remove(&holder);
        }
    } else {
        held.insert(
            key,
            AttitudeModifier {
                delta: next,
                since: state.now,
                decay,
            },
        );
    }
}

/// The deed's cause: a fall in regard is a grievance and a rise is a favor,
/// both named for the command that did it.
pub(crate) fn deed_cause(delta: i16, command: CommandId) -> AttitudeCause {
    if delta < 0 {
        AttitudeCause::Grievance { command }
    } else {
        AttitudeCause::Favor { command }
    }
}

/// A delta an author or a world may write: nonzero, within the bound.
pub(crate) fn is_valid_delta(delta: i16) -> bool {
    delta != 0 && delta.unsigned_abs() <= MAX_ATTITUDE.unsigned_abs()
}

/// A fade the clock can carry: one minute to a year, the span bound every
/// other period in the kernel obeys. `TickMinutes` is transparent in serde, so
/// a decoded zero is possible and refused here.
pub(crate) fn is_valid_decay(decay: Option<TickMinutes>) -> bool {
    decay.is_none_or(|span| TickMinutes::new(span.minutes()).is_some())
}

/// The one wording of a derived opinion's size, so the Dungeon Master's table,
/// a Persona's own view, and the narrator name the same feeling for the same
/// number. Reads after "regards them with".
pub(crate) fn regard_word(total: i32) -> &'static str {
    match total {
        ..=-70 => "hatred",
        -69..=-35 => "hostility",
        -34..=-10 => "resentment",
        -9..=9 => "indifference",
        10..=34 => "liking",
        35..=69 => "warmth",
        _ => "devotion",
    }
}

/// One cause as a clause a reader can act on. The statement of a rumour is the
/// fact the holder believes, resolved by the caller from its own view.
pub(crate) fn describe_cause(
    cause: &OpinionCause,
    fact_statement: impl Fn(EntityId) -> Option<String>,
) -> String {
    let weight = format!("{:+}", cause.delta);
    match (&cause.cause, &cause.toward) {
        (AttitudeCause::Prejudice, AttitudeToward::Trait(name)) => {
            format!("prejudice toward the {} ({weight})", name.0)
        }
        (AttitudeCause::Prejudice, AttitudeToward::Subject(_)) => {
            format!("a feeling it cannot account for ({weight})")
        }
        (AttitudeCause::Grievance { .. }, _) => format!("a grievance ({weight})"),
        (AttitudeCause::Favor { .. }, _) => format!("a favor owed ({weight})"),
        (AttitudeCause::Rumour { fact }, _) => match fact_statement(*fact) {
            Some(statement) => format!("a rumour it believes, \"{statement}\" ({weight})"),
            None => format!("a rumour it believes ({weight})"),
        },
    }
}
