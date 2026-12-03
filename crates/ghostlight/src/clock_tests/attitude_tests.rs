//! Attitude is kernel state: sourced modifiers, a derived opinion, prejudice
//! gated on what the holder knows. Every test here goes through the reducer's
//! own doors (a patch or an affordance) and reads the derived opinion back.

use super::*;
use crate::attitude::{self, AttitudeCause, AttitudeToward};
use crate::attitude::{AttitudeBasisRef, AttitudeTowardRef, TraitName};

const OUTLANDER: &str = "The farmer came over the pass from the outland.";

fn play_patch(
    kernel: &mut WorldKernel,
    patch: WorldPatch,
) -> Result<SubmitReceipt, KernelError> {
    submit_as(
        kernel,
        play_caller(),
        CommandBody::AdmitPatch {
            answers: None,
            patch,
        },
    )
}

fn fact_with(kernel: &WorldKernel, statement: &str) -> EntityId {
    *kernel
        .state
        .facts
        .iter()
        .find(|(_, record)| record.statement.as_str() == statement)
        .expect("the declared fact")
        .0
}

fn ruled_fact(handle: &str, statement: &str) -> Declaration {
    Declaration::Fact(FactDeclaration {
        handle: DraftHandle::new(handle),
        label: "A ruling".into(),
        statement: Statement::new(statement).unwrap(),
        standing: FactStandingRef::Ruled,
    })
}

fn learn(
    kernel: &mut WorldKernel,
    subject: SubjectId,
    fact: EntityId,
    confidence: Confidence,
) -> Result<SubmitReceipt, KernelError> {
    play_patch(
        kernel,
        WorldPatch {
            declarations: Vec::new(),
            operations: vec![ComponentOp::AcquireKnowledge {
                subject: Ref::Existing(subject),
                fact: Ref::Existing(fact),
                source: AuthoredSource::Witnessed,
                confidence,
            }],
            evidence: Vec::new(),
        },
    )
}

fn regard(kernel: &WorldKernel, holder: SubjectId, subject: SubjectId) -> attitude::Opinion {
    attitude::opinion(&kernel.state, holder, subject)
}

/// A reeve who is prejudiced against outlanders, and a farmer who is one.
fn outlander_world(path: &Path) -> (WorldKernel, Clockwork, EntityId) {
    let (mut kernel, clockwork, _) = clock_kernel(path, "Outlanders");
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: vec![ruled_fact("outland", OUTLANDER)],
            operations: vec![
                ComponentOp::DeclareTrait {
                    subject: Ref::Existing(clockwork.farmer),
                    name: TraitName("outlander".into()),
                    fact: Ref::Draft(DraftHandle::new("outland")),
                },
                ComponentOp::DeclareAttitude {
                    holder: Ref::Existing(clockwork.reeve),
                    toward: AttitudeTowardRef::Trait(TraitName("outlander".into())),
                    delta: -40,
                    basis: AttitudeBasisRef::Prejudice,
                    decay: None,
                },
            ],
            evidence: Vec::new(),
        },
    )
    .expect("the play authority declares the trait and the prejudice");
    let fact = fact_with(&kernel, OUTLANDER);
    (kernel, clockwork, fact)
}

/// A world-authored `insult`: the target comes to regard the actor 30 lower.
fn grant_insult(kernel: &mut WorldKernel, to: SubjectId, delta: i16, decay: Option<TickMinutes>) {
    play_patch(
        kernel,
        WorldPatch {
            declarations: vec![Declaration::Affordance(AffordanceDeclaration {
                handle: DraftHandle::new("insult"),
                kind: AffordanceKindName("insult".into()),
                roles: vec![RoleSpec {
                    role: Role("target".into()),
                    kind: RefKind::Subject(None),
                }],
                preconditions: Vec::new(),
                effect_slots: vec![EffectSlot {
                    op_kind: ComponentOpKind::AdjustAttitude { delta, decay },
                    roles: vec![Role("target".into())],
                    bounds: Bounds::None,
                }],
                outcome_bands: vec![OutcomeBand {
                    weight: 1,
                    effects: vec![0],
                }],
                carries_speech: false,
            })],
            operations: vec![ComponentOp::GrantAffordance {
                subject: Ref::Existing(to),
                affordance: Ref::Draft(DraftHandle::new("insult")),
            }],
            evidence: Vec::new(),
        },
    )
    .expect("the world authors and grants the verb");
}

fn insult_id(kernel: &WorldKernel) -> AffordanceId {
    *kernel
        .state
        .affordance_catalog
        .iter()
        .find(|(_, entry)| entry.kind.0 == "insult")
        .expect("the insult entry")
        .0
}

#[test]
fn prejudice_needs_belief() {
    let directory = tempfile::tempdir().unwrap();
    let (mut kernel, clockwork, fact) = outlander_world(directory.path());

    // The holder has not heard the farmer is an outlander: no opinion at all.
    assert_eq!(regard(&kernel, clockwork.reeve, clockwork.farmer).total, 0);
    assert!(kernel.snapshot().unwrap().subjects.iter().all(|s| s.opinions.is_empty()));

    // Somebody else knowing it does not move the reeve.
    learn(&mut kernel, clockwork.treasury, fact, Confidence::Certain).unwrap();
    assert_eq!(regard(&kernel, clockwork.reeve, clockwork.farmer).total, 0);

    // A doubted telling does not either.
    learn(&mut kernel, clockwork.reeve, fact, Confidence::Doubted).unwrap();
    assert_eq!(regard(&kernel, clockwork.reeve, clockwork.farmer).total, 0);

    // Believed, it does, for the farmer and for nobody who is not one.
    learn(&mut kernel, clockwork.reeve, fact, Confidence::Believed).unwrap();
    let held = regard(&kernel, clockwork.reeve, clockwork.farmer);
    assert_eq!(held.total, -40);
    assert_eq!(held.causes[0].cause, AttitudeCause::Prejudice);
    assert_eq!(
        held.causes[0].toward,
        AttitudeToward::Trait(TraitName("outlander".into()))
    );
    assert_eq!(regard(&kernel, clockwork.reeve, clockwork.treasury).total, 0);
    assert_eq!(
        regard(&kernel, clockwork.farmer, clockwork.reeve).total,
        0,
        "regard does not run backward"
    );

    // Forgetting it lifts the prejudice: the opinion is derived, not stored.
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: Vec::new(),
            operations: vec![ComponentOp::Forget {
                subject: Ref::Existing(clockwork.reeve),
                fact: Ref::Existing(fact),
            }],
            evidence: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(regard(&kernel, clockwork.reeve, clockwork.farmer).total, 0);
}

#[test]
fn grievance_from_an_act() {
    let directory = tempfile::tempdir().unwrap();
    let (mut kernel, clockwork, _) = clock_kernel(directory.path(), "Grievance");
    grant_insult(&mut kernel, clockwork.farmer, -30, None);
    let insult = insult_id(&kernel);

    exercise(
        &mut kernel,
        clockwork.farmer,
        insult,
        vec![binding("target", Target::Subject(clockwork.reeve))],
    )
    .expect("the insult commits");
    let held = regard(&kernel, clockwork.reeve, clockwork.farmer);
    assert_eq!(held.total, -30);
    assert!(matches!(
        held.causes[0].cause,
        AttitudeCause::Grievance { .. }
    ));
    assert_eq!(
        regard(&kernel, clockwork.farmer, clockwork.reeve).total,
        0,
        "the insulter does not come to resent the insulted"
    );

    // A second insult is a second act with its own cause; they add.
    exercise(
        &mut kernel,
        clockwork.farmer,
        insult,
        vec![binding("target", Target::Subject(clockwork.reeve))],
    )
    .unwrap();
    let held = regard(&kernel, clockwork.reeve, clockwork.farmer);
    assert_eq!(held.total, -60);
    assert_eq!(held.causes.len(), 2);
    assert_ne!(held.causes[0].cause, held.causes[1].cause);

    // A favor is the same write with the other sign.
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: Vec::new(),
            operations: vec![ComponentOp::AdjustAttitude {
                holder: Ref::Existing(clockwork.reeve),
                toward: Ref::Existing(clockwork.farmer),
                delta: 20,
                decay: None,
            }],
            evidence: Vec::new(),
        },
    )
    .unwrap();
    let held = regard(&kernel, clockwork.reeve, clockwork.farmer);
    assert_eq!(held.total, -40);
    assert!(
        held.causes
            .iter()
            .any(|cause| matches!(cause.cause, AttitudeCause::Favor { .. }) && cause.delta == 20)
    );
}

#[test]
fn regard_saturates_at_the_bound_and_a_clamped_write_is_not_an_error() {
    let directory = tempfile::tempdir().unwrap();
    let (mut kernel, clockwork, _) = clock_kernel(directory.path(), "Saturation");
    let wrong = |delta| ComponentOp::AdjustAttitude {
        holder: Ref::Existing(clockwork.reeve),
        toward: Ref::Existing(clockwork.farmer),
        delta,
        decay: None,
    };
    // Three deeds in one command are one row of the same cause, clamped.
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: Vec::new(),
            operations: vec![wrong(-60), wrong(-60), wrong(-60)],
            evidence: Vec::new(),
        },
    )
    .expect("a saturated write still commits");
    let held = regard(&kernel, clockwork.reeve, clockwork.farmer);
    assert_eq!(held.total, -100);
    assert_eq!(held.causes.len(), 1);

    // Separate commands pile past one row, and the opinion still clamps.
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: Vec::new(),
            operations: vec![wrong(-60)],
            evidence: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(regard(&kernel, clockwork.reeve, clockwork.farmer).total, -100);
}

#[test]
fn a_decaying_term_fades_and_a_grudge_does_not() {
    let directory = tempfile::tempdir().unwrap();
    let (mut kernel, clockwork, _) = clock_kernel(directory.path(), "Decay");
    let write = |delta, decay| ComponentOp::AdjustAttitude {
        holder: Ref::Existing(clockwork.reeve),
        toward: Ref::Existing(clockwork.farmer),
        delta,
        decay,
    };
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: Vec::new(),
            operations: vec![write(-40, Some(minutes(100)))],
            evidence: Vec::new(),
        },
    )
    .unwrap();
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: Vec::new(),
            operations: vec![write(20, None)],
            evidence: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(regard(&kernel, clockwork.reeve, clockwork.farmer).total, -20);
    tick(&mut kernel, 50).unwrap();
    assert_eq!(regard(&kernel, clockwork.reeve, clockwork.farmer).total, 0);
    tick(&mut kernel, 50).unwrap();
    let held = regard(&kernel, clockwork.reeve, clockwork.farmer);
    assert_eq!(held.total, 20, "the faded grievance is gone, the favor stays");
    assert_eq!(held.causes.len(), 1);
}

#[test]
fn a_rumour_moves_only_a_holder_who_believes_it() {
    let directory = tempfile::tempdir().unwrap();
    let (mut kernel, clockwork, _) = clock_kernel(directory.path(), "Rumour");
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: vec![ruled_fact("tale", "They say the farmer poisoned a well.")],
            operations: vec![ComponentOp::DeclareAttitude {
                holder: Ref::Existing(clockwork.reeve),
                toward: AttitudeTowardRef::Subject(Ref::Existing(clockwork.farmer)),
                delta: -25,
                basis: AttitudeBasisRef::Rumour {
                    fact: Ref::Draft(DraftHandle::new("tale")),
                },
                decay: None,
            }],
            evidence: Vec::new(),
        },
    )
    .unwrap();
    let tale = fact_with(&kernel, "They say the farmer poisoned a well.");
    assert_eq!(regard(&kernel, clockwork.reeve, clockwork.farmer).total, 0);
    learn(&mut kernel, clockwork.reeve, tale, Confidence::Believed).unwrap();
    let held = regard(&kernel, clockwork.reeve, clockwork.farmer);
    assert_eq!(held.total, -25);
    assert_eq!(held.causes[0].cause, AttitudeCause::Rumour { fact: tale });
}

#[test]
fn attitude_writes_with_no_meaning_are_refused_whole() {
    let directory = tempfile::tempdir().unwrap();
    let (mut kernel, clockwork, fact) = outlander_world(directory.path());
    let before = kernel.state.clone();
    let adjust = |delta, holder, toward| ComponentOp::AdjustAttitude {
        holder: Ref::Existing(holder),
        toward: Ref::Existing(toward),
        delta,
        decay: None,
    };
    let refused: Vec<(&str, ComponentOp)> = vec![
        ("zero delta", adjust(0, clockwork.reeve, clockwork.farmer)),
        ("past the bound", adjust(101, clockwork.reeve, clockwork.farmer)),
        ("regarding oneself", adjust(-5, clockwork.reeve, clockwork.reeve)),
        (
            "a zero decay",
            ComponentOp::AdjustAttitude {
                holder: Ref::Existing(clockwork.reeve),
                toward: Ref::Existing(clockwork.farmer),
                delta: -5,
                decay: serde_json::from_value(serde_json::json!(0)).unwrap(),
            },
        ),
        (
            "a rumour of a trait",
            ComponentOp::DeclareAttitude {
                holder: Ref::Existing(clockwork.reeve),
                toward: AttitudeTowardRef::Trait(TraitName("outlander".into())),
                delta: -5,
                basis: AttitudeBasisRef::Rumour {
                    fact: Ref::Existing(fact),
                },
                decay: None,
            },
        ),
        (
            "a trait that is not a name",
            ComponentOp::DeclareAttitude {
                holder: Ref::Existing(clockwork.reeve),
                toward: AttitudeTowardRef::Trait(TraitName("Not A Name".into())),
                delta: -5,
                basis: AttitudeBasisRef::Prejudice,
                decay: None,
            },
        ),
        (
            "a trait declared with a bad name",
            ComponentOp::DeclareTrait {
                subject: Ref::Existing(clockwork.farmer),
                name: TraitName("".into()),
                fact: Ref::Existing(fact),
            },
        ),
    ];
    for (name, operation) in refused {
        let error = play_patch(
            &mut kernel,
            WorldPatch {
                declarations: Vec::new(),
                operations: vec![operation],
                evidence: Vec::new(),
            },
        )
        .expect_err(name);
        assert!(
            format!("{error:?}").contains("InvalidAttitude"),
            "{name}: {error:?}"
        );
    }
    // An affordance whose delta is nothing is refused at declaration.
    let error = play_patch(
        &mut kernel,
        WorldPatch {
            declarations: vec![Declaration::Affordance(AffordanceDeclaration {
                handle: DraftHandle::new("nothing"),
                kind: AffordanceKindName("nothing".into()),
                roles: vec![RoleSpec {
                    role: Role("target".into()),
                    kind: RefKind::Subject(None),
                }],
                preconditions: Vec::new(),
                effect_slots: vec![EffectSlot {
                    op_kind: ComponentOpKind::AdjustAttitude {
                        delta: 0,
                        decay: None,
                    },
                    roles: vec![Role("target".into())],
                    bounds: Bounds::None,
                }],
                outcome_bands: vec![OutcomeBand {
                    weight: 1,
                    effects: vec![0],
                }],
                carries_speech: false,
            })],
            operations: Vec::new(),
            evidence: Vec::new(),
        },
    )
    .expect_err("an entry that changes no regard");
    assert!(format!("{error:?}").contains("InvalidAttitude"), "{error:?}");
    assert_eq!(kernel.state, before, "a refused write leaves no trace");
}

#[test]
fn the_derived_opinion_and_its_causes_reach_the_tables_view() {
    let directory = tempfile::tempdir().unwrap();
    let (mut kernel, clockwork, fact) = outlander_world(directory.path());
    grant_insult(&mut kernel, clockwork.farmer, -30, None);
    let insult = insult_id(&kernel);
    learn(&mut kernel, clockwork.reeve, fact, Confidence::Believed).unwrap();
    exercise(
        &mut kernel,
        clockwork.farmer,
        insult,
        vec![binding("target", Target::Subject(clockwork.reeve))],
    )
    .unwrap();

    let snapshot = kernel.snapshot().unwrap();
    let reeve = snapshot
        .subjects
        .iter()
        .find(|subject| subject.id == clockwork.reeve)
        .unwrap();
    assert_eq!(reeve.opinions.len(), 1);
    assert_eq!(reeve.opinions[0].toward, clockwork.farmer);
    assert_eq!(reeve.opinions[0].total, -70);
    assert_eq!(reeve.opinions[0].causes.len(), 2);

    let view = crate::table_view(&snapshot);
    let line = view
        .split("Regard")
        .nth(1)
        .and_then(|rest| rest.split("Persona material").next())
        .expect("the table has a regard section");
    assert!(line.contains("The Yard Reeve"), "{line}");
    assert!(line.contains("regards The Yard Farmer"), "{line}");
    assert!(line.contains("with hatred (-70)"), "{line}");
    assert!(line.contains("(-70)"), "{line}");
    assert!(line.contains("a grievance (-30)"), "{line}");
    assert!(line.contains("prejudice toward the outlander (-40)"), "{line}");
}

/// An act the room saw: the same invocation as `exercise`, with the actor's own
/// words for what everyone present watched.
fn exercise_displaying(
    kernel: &mut WorldKernel,
    actor: SubjectId,
    affordance: AffordanceId,
    bindings: Vec<RoleBinding>,
    display: &str,
) -> Result<SubmitReceipt, KernelError> {
    let snapshot = kernel.snapshot().unwrap();
    let opportunity = opportunity_for(&snapshot, actor);
    let caller = CallerId::Controller(opportunity.controller_id);
    kernel.submit(
        command(
            &snapshot,
            CommandId::new(),
            caller.clone(),
            CommandBody::ExerciseDecision {
                opportunity,
                invocation: DecisionInvocation {
                    affordance,
                    bindings,
                    proposed: vec![ProposedEffect {
                        slot: 0,
                        magnitude: Magnitude::None,
                    }],
                    speech: None,
                    display: Some(Statement::new(display).unwrap()),
                },
            },
        ),
        &AuthenticatedCaller::fixture(caller),
    )
}

use crate::clock::FictionalMinutes;
use crate::patch::{CommitmentKind, PressureMagnitude};

const BLOW: &str = "The farmer strikes the reeve.";

/// The view's Open grievances block, alone.
fn open_grievances(kernel: &WorldKernel) -> String {
    let view = crate::table_view(&kernel.snapshot().unwrap());
    view.split("Open grievances")
        .nth(1)
        .expect("the view always carries the block")
        .split("\n  Persona material")
        .next()
        .unwrap()
        .to_owned()
}

fn segment<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
    let start = text.find(from).unwrap_or_else(|| panic!("`{from}` missing in {text}")) + from.len();
    let end = start + text[start..].find(to).unwrap_or(text.len() - start);
    &text[start..end]
}

fn strike(kernel: &mut WorldKernel, clockwork: &Clockwork, delta: i16) {
    grant_insult(kernel, clockwork.farmer, delta, None);
    let insult = insult_id(kernel);
    exercise_displaying(
        kernel,
        clockwork.farmer,
        insult,
        vec![binding("target", Target::Subject(clockwork.reeve))],
        BLOW,
    )
    .expect("the blow commits");
}

#[test]
fn a_deed_the_room_saw_is_an_open_grievance_until_something_answers_it() {
    let directory = tempfile::tempdir().unwrap();
    let (mut kernel, clockwork, _) = clock_kernel(directory.path(), "Open grievances");
    assert!(open_grievances(&kernel).trim().ends_with("none"));

    strike(&mut kernel, &clockwork, -30);
    let block = open_grievances(&kernel);
    assert_eq!(block.matches("; acts seen by:").count(), 1, "one doer, no other: {block}");
    assert!(block.contains("The Yard Farmer"), "{block}");
    assert!(segment(&block, "wronged", ";").contains("The Yard Reeve"), "{block}");
    let seen = segment(&block, "acts seen by:", "forums covering");
    assert!(seen.contains("The Yard Reeve") && seen.contains(BLOW), "{seen}");
    assert!(!seen.contains("The Yard Farmer"), "the doer is not their own witness: {seen}");
    assert!(segment(&block, "forums covering them:", ";").contains("none"), "{block}");
    assert!(segment(&block, "pressed by:", ";").contains("no one"), "{block}");
    assert!(segment(&block, "reckonings sworn against them:", ";").contains("none"), "{block}");
    assert!(block.contains("nothing has answered it yet"), "{block}");

    // Someone leans on the doer: answered, and the pressure is named with its weight.
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: Vec::new(),
            operations: vec![ComponentOp::AdvancePressure {
                source: PressureSourceRef::Subject(Ref::Existing(clockwork.reeve)),
                target: Ref::Existing(clockwork.farmer),
                by: PressureMagnitude(30),
            }],
            evidence: Vec::new(),
        },
    )
    .unwrap();
    let block = open_grievances(&kernel);
    let pressed = segment(&block, "pressed by:", ";");
    assert!(pressed.contains("The Yard Reeve") && pressed.contains("(30)"), "{pressed}");
    assert!(block.contains("answered so far") && !block.contains("nothing has answered"), "{block}");
}

#[test]
fn a_sworn_reckoning_answers_a_grievance_and_a_favour_opens_none() {
    let directory = tempfile::tempdir().unwrap();
    let (mut kernel, clockwork, _) = clock_kernel(directory.path(), "Reckoning");
    strike(&mut kernel, &clockwork, -30);
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: Vec::new(),
            operations: vec![ComponentOp::CreateCommitment {
                subject: Ref::Existing(clockwork.reeve),
                counterparty: Some(Ref::Existing(clockwork.farmer)),
                kind: CommitmentKind::Obligation,
                due: FictionalMinutes(600),
                period: None,
                checks: Vec::new(),
                statement: Statement::new("Make the farmer answer for the blow.").unwrap(),
            }],
            evidence: Vec::new(),
        },
    )
    .unwrap();
    let block = open_grievances(&kernel);
    let sworn = segment(&block, "reckonings sworn against them:", "answered");
    assert!(sworn.contains("The Yard Reeve") && sworn.contains("Make the farmer answer"), "{sworn}");
    assert!(segment(&block, "pressed by:", ";").contains("no one"), "{block}");
    assert!(block.contains("answered so far"), "{block}");

    let directory = tempfile::tempdir().unwrap();
    let (mut kindly, clockwork, _) = clock_kernel(directory.path(), "Favour");
    strike(&mut kindly, &clockwork, 20);
    assert!(open_grievances(&kindly).trim().ends_with("none"), "a favour is no grievance");
}

#[test]
fn a_dislike_nobody_earned_is_no_open_grievance() {
    let directory = tempfile::tempdir().unwrap();
    let (mut kernel, clockwork, _) = clock_kernel(directory.path(), "Prejudice");
    play_patch(
        &mut kernel,
        WorldPatch {
            declarations: Vec::new(),
            operations: vec![ComponentOp::DeclareAttitude {
                holder: Ref::Existing(clockwork.reeve),
                toward: AttitudeTowardRef::Subject(Ref::Existing(clockwork.farmer)),
                delta: -40,
                basis: AttitudeBasisRef::Prejudice,
                decay: None,
            }],
            evidence: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(regard(&kernel, clockwork.reeve, clockwork.farmer).total, -40);
    assert!(
        open_grievances(&kernel).trim().ends_with("none"),
        "a feeling no deed explains wrongs no one"
    );
}
