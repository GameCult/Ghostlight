//! The Dungeon's verbs: the affordance catalog every world Begin makes
//! declares, and the grant of it to every person.
//!
//! A fresh world knows only Speak. A deed the player may attempt but the world
//! cannot lower is a gap, so the Dungeon declares the deeds a table is made of:
//! attack, threaten and accuse. Each lowers to kernel effects the
//! kernel alone writes: regard in the target (`AdjustAttitude`), pressure
//! (`AdvancePressure`). The effects name no consequence
//! beyond the deed. Nothing here refuses a verb on grounds of niceness: a
//! sword is drawn when the preconditions hold (the target is in the room), and
//! what the world does about it is state the table reads, not a rule.
//!
//! A deed carries its witnesses through the kernel's own display lowering: the
//! table commits it with a `display` quote, which becomes a claim the whole room
//! holds as `Seen`. Who saw it is therefore kernel state, and the Open
//! grievances block of the table view is derived from it.
//!
//! What answers a deed is the table's judgement, not a rule here. The table
//! sees who was wronged, who saw it, which forums cover the doer and whether
//! anyone presses or has sworn a reckoning, and gives the office, the kin and
//! the witnesses their own turns, ruling pressure (`advance_pressure`) or a
//! sworn reckoning (`create_commitment`, an obligation with the doer as
//! counterparty: the kernel refuses a goal that has one) where it judges the
//! world would.
//!
//! Seams, recorded rather than patched:
//! - An institution that must react off-screen, with no person of it in the
//!   room, is the Gestalt hierarchy's turn (`cut-gestalt-*`, not built). No
//!   scheduler stands in for it here.
//! - Verbs are granted to the people a Begin holds. A person an Active
//!   elaborator authors later holds only what its author grants by id.
//! - Steal, give, trade, seduce, persuade, flee, hide and move are not
//!   declared: a seeded world holds no custody to transfer, and the others
//!   lower to speech or to nothing the table cannot already rule.

use ghostlight::{DecodedBatch, SubjectKind, WorldSnapshot, decode_authoring_calls};
use serde_json::{Value, json};

/// The deed kinds this catalog declares, in the order declared.
pub(crate) const VERBS: [&str; 3] = ["attack", "threaten", "accuse"];

fn subject_role() -> Value {
    json!({"namespace": "subject", "kind": null})
}

fn adjust(delta: i16) -> Value {
    json!({"op_kind": {"op": "adjust_attitude", "delta": delta, "decay": null}, "roles": ["target"], "bounds": {"bound": "none"}})
}

fn colocated_target() -> Value {
    json!({"precondition": "can_reach", "subject": "target", "via": "colocated"})
}

/// The declarations, as the authoring calls the Dungeon Master would make.
fn declarations() -> Vec<(&'static str, Value)> {
    vec![
        (
            "declare_affordance",
            // Three grades of harm, weighted so a blow usually lands. The
            // regard the target holds of the actor falls by the grade; what the
            // wound or death means is the table's ruling.
            json!({
                "handle": "attack",
                "kind": "attack",
                "roles": [{"role": "target", "kind": subject_role()}],
                "preconditions": [colocated_target()],
                "effect_slots": [adjust(-35), adjust(-70), adjust(-100)],
                "outcome_bands": [
                    {"weight": 3, "effects": [0]},
                    {"weight": 3, "effects": [1]},
                    {"weight": 2, "effects": [2]},
                ],
                "carries_speech": false,
            }),
        ),
        (
            "declare_affordance",
            json!({
                "handle": "threaten",
                "kind": "threaten",
                "roles": [{"role": "target", "kind": subject_role()}],
                "preconditions": [colocated_target()],
                "effect_slots": [
                    {"op_kind": {"op": "advance_pressure", "by": 20}, "roles": ["target"], "bounds": {"bound": "none"}},
                    adjust(-25),
                ],
                "outcome_bands": [{"weight": 1, "effects": [0, 1]}],
                "carries_speech": false,
            }),
        ),
        (
            "declare_affordance",
            // A grievance carried to someone who can lean on the accused:
            // pressure on the target from the accuser, who must hold the
            // charge as something believed. An office answers through its own
            // people using this same verb.
            json!({
                "handle": "accuse",
                "kind": "accuse",
                "roles": [
                    {"role": "target", "kind": subject_role()},
                    {"role": "charge", "kind": {"namespace": "entity", "kind": "fact"}},
                ],
                "preconditions": [{"precondition": "knows", "fact": "charge", "at_least": "believed"}],
                "effect_slots": [
                    {"op_kind": {"op": "advance_pressure", "by": 25}, "roles": ["target"], "bounds": {"bound": "none"}},
                ],
                "outcome_bands": [{"weight": 1, "effects": [0]}],
                "carries_speech": false,
            }),
        ),
    ]
}

/// The one patch that declares the catalog and grants it to every person the
/// world holds. A world that already carries a verb is a replay of this step
/// and is not asked again by the caller.
pub(crate) fn install(world: &WorldSnapshot) -> Result<DecodedBatch, String> {
    let mut calls: Vec<(String, String)> = declarations()
        .into_iter()
        .map(|(name, arguments)| (name.to_owned(), arguments.to_string()))
        .collect();
    for subject in world
        .subjects
        .iter()
        .filter(|subject| subject.kind == SubjectKind::Person && !subject.retired)
    {
        for verb in VERBS {
            calls.push((
                "grant_affordance".to_owned(),
                json!({
                    "subject": {"ref": "existing", "value": subject.id},
                    "affordance": {"ref": "draft", "value": verb},
                })
                .to_string(),
            ));
        }
    }
    let borrowed: Vec<(&str, &str)> = calls.iter().map(|(name, arguments)| (name.as_str(), arguments.as_str())).collect();
    decode_authoring_calls(&borrowed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostlight::{
        CommandBody, CommandId, CreateWorldIntent, Lens, LensWeights, PlayPort, PrincipalCommandIntent,
        SubjectId, VerifiedPrincipalEvidence, WorldMailbox, decode_actor_call, table_view,
    };
    use std::collections::BTreeMap;

    struct Scenario {
        _directory: tempfile::TempDir,
        world: WorldMailbox,
        principal: VerifiedPrincipalEvidence,
    }

    fn text(id: SubjectId) -> String {
        serde_json::to_value(id).unwrap().as_str().unwrap().to_owned()
    }

    fn existing(id: impl serde::Serialize) -> Value {
        json!({"ref": "existing", "value": id})
    }

    async fn snapshot(scene: &Scenario) -> ghostlight::WorldSnapshot {
        scene.world.snapshot().await.unwrap()
    }

    fn who(snapshot: &ghostlight::WorldSnapshot, label: &str) -> SubjectId {
        snapshot.subjects.iter().find(|subject| subject.label == label).expect("a subject by that label").id
    }

    async fn submit(scene: &Scenario, body: CommandBody) {
        let snapshot = snapshot(scene).await;
        scene
            .world
            .submit_principal(
                PrincipalCommandIntent {
                    id: CommandId::new(),
                    world_id: snapshot.world_id,
                    expected_revision: snapshot.revision,
                    body,
                },
                &scene.principal,
            )
            .await
            .unwrap();
    }

    fn batch(calls: &[(&str, Value)]) -> ghostlight::WorldPatch {
        let owned: Vec<(&str, String)> = calls.iter().map(|(name, arguments)| (*name, arguments.to_string())).collect();
        let borrowed: Vec<(&str, &str)> = owned.iter().map(|(name, arguments)| (*name, arguments.as_str())).collect();
        decode_authoring_calls(&borrowed).expect("the calls decode").patch
    }

    /// The table's own ruling, through the one door the Dungeon Master holds.
    async fn rule(scene: &Scenario, calls: &[(&str, Value)]) {
        PlayPort::new(scene.world.clone()).submit_patch(CommandId::new(), batch(calls)).await.unwrap();
    }

    /// A tavern with Dorra, her kin Brannoch and a witness, Grix; the Hold's
    /// watch stands at the gate with Hilda. The player, Korr, is in the tavern.
    /// Dorra counts Korr a friend, so nothing about the room is hostile.
    async fn consequence_world() -> Scenario {
        let directory = tempfile::tempdir().unwrap();
        let (world, _owner) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let principal = VerifiedPrincipalEvidence::new("consequence-scenario", chrono::Utc::now() + chrono::Duration::hours(4));
        let receipt = world
            .create(
                CreateWorldIntent {
                    id: CommandId::new(),
                    title: "Consequence Scenario".into(),
                    brief: "A tavern, a gate and a watch.".into(),
                    human_subject_label: "Korr".into(),
                    narrative_persona_label: None,
                    operational_agent_label: None,
                    targets: BTreeMap::new(),
                    jurisdictions: Vec::new(),
                    lens_weights: LensWeights::new(BTreeMap::from([(Lens::Hearth, 1)])),
                    era: None,
                    detail_profile: None,
                },
                &principal,
            )
            .await
            .unwrap();
        let scene = Scenario { _directory: directory, world, principal };
        let start = snapshot(&scene).await;
        let commons = start.places.iter().find(|place| place.label == "The Commons").unwrap().id;
        let speak = start.affordances.iter().find(|entry| entry.entry.kind.0 == "speak").unwrap().id;
        let subject = |handle: &str, label: &str, kind: &str, position: Value| {
            (
                "declare_subject",
                json!({
                    "handle": handle,
                    "label": label,
                    "kind": kind,
                    "controller": {"type": "narrative_persona"},
                    "affordances": [existing(speak)],
                    "position": position,
                }),
            )
        };
        let patch = batch(&[
            ("declare_place", json!({"handle": "gate", "label": "The Gate", "container": null})),
            (
                "declare_route",
                json!({"handle": "road", "label": "The Road", "from": existing(commons), "to": {"ref": "draft", "value": "gate"}, "access": {"access": "public"}, "cost": 1}),
            ),
            subject("dorra", "Dorra Ironkettle", "person", existing(commons)),
            subject("brann", "Brannoch Deepvein", "person", existing(commons)),
            subject("grix", "Grix Sparkfinger", "person", existing(commons)),
            subject("hilda", "Hilda Gatewright", "person", json!({"ref": "draft", "value": "gate"})),
            subject("watch", "The Deepgate Watch", "institution", json!({"ref": "draft", "value": "gate"})),
        ]);
        submit(&scene, CommandBody::AdmitPatch { answers: None, patch }).await;
        let drafted = snapshot(&scene).await;
        let (dorra, korr) = (who(&drafted, "Dorra Ironkettle"), who(&drafted, "Korr"));
        submit(
            &scene,
            CommandBody::AdmitPatch {
                answers: None,
                patch: batch(&[(
                    "declare_attitude",
                    json!({"holder": existing(dorra), "toward": {"toward": "subject", "of": existing(korr)}, "delta": 80, "basis": {"basis": "prejudice"}, "decay": null}),
                )]),
            },
        )
        .await;
        let drafted = snapshot(&scene).await;
        submit(&scene, CommandBody::AdmitPatch { answers: None, patch: install(&drafted).unwrap().patch }).await;
        submit(&scene, CommandBody::ApproveDraft).await;
        submit(&scene, CommandBody::ActivateWorld).await;
        let _ = receipt;
        scene
    }

    async fn attack(scene: &Scenario, victim: &str, display: &str) -> Result<(), ghostlight::MailboxError> {
        let now = snapshot(scene).await;
        let (korr, victim) = (who(&now, "Korr"), who(&now, victim));
        let arguments = json!({"target": text(victim), "display": display}).to_string();
        let (opportunity, invocation) = decode_actor_call(&now, korr, "", "attack", &arguments).expect("the player may attack");
        scene
            .world
            .submit_principal(
                PrincipalCommandIntent {
                    id: CommandId::new(),
                    world_id: now.world_id,
                    expected_revision: now.revision,
                    body: CommandBody::ExerciseDecision { opportunity, invocation },
                },
                &scene.principal,
            )
            .await
            .map(|_| ())
    }

    const DEED: &str = "Korr buries his axe in Dorra.";

    fn open_grievances(view: &str) -> String {
        view.split("Open grievances").nth(1).unwrap().split("\n  Persona material").next().unwrap().to_owned()
    }

    fn between<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
        let start = text.find(from).unwrap_or_else(|| panic!("`{from}` not in view")) + from.len();
        let end = start + text[start..].find(to).unwrap_or(text.len() - start);
        &text[start..end]
    }

    #[tokio::test]
    async fn nothing_forbids_the_sword_and_the_room_sees_it() {
        let scene = consequence_world().await;
        // Dorra is the player's friend, and the attack is admitted all the same.
        attack(&scene, "Dorra Ironkettle", DEED).await.expect("an attack on a friend is admitted");
        let view = table_view(&snapshot(&scene).await);
        let grievances = open_grievances(&view);
        let seen = between(&grievances, "acts seen by:", "forums covering");
        for witness in ["Grix Sparkfinger", "Brannoch Deepvein", "Dorra Ironkettle"] {
            assert!(seen.contains(witness), "{witness} stands in the room and saw it: {seen}");
        }
        assert!(!seen.contains("Hilda"), "the gate is out of earshot and out of sight: {seen}");
        assert!(grievances.contains("Korr"), "{grievances}");
        assert!(grievances.contains("nothing has answered it yet"), "{grievances}");
        let subjects = between(&view, "Subjects:", "
  Affordances");
        let watch = between(subjects, "The Deepgate Watch [", "holdings");
        assert!(watch.contains("institution") && !watch.contains("attack"), "an institution is granted no sword: {watch}");
        let player = between(subjects, "Korr [", "holdings");
        for verb in VERBS {
            assert!(player.contains(verb), "the player holds {verb}: {player}");
        }
    }

    #[tokio::test]
    async fn an_unseen_world_has_no_open_grievance() {
        let scene = consequence_world().await;
        assert!(open_grievances(&table_view(&snapshot(&scene).await)).trim().ends_with("none"));
    }

    #[tokio::test]
    async fn word_spreads_law_presses_and_kin_swear() {
        let scene = consequence_world().await;
        attack(&scene, "Dorra Ironkettle", DEED).await.unwrap();
        let now = snapshot(&scene).await;
        let view = table_view(&now);
        let (korr, grix, hilda, brann) =
            (who(&now, "Korr"), who(&now, "Grix Sparkfinger"), who(&now, "Hilda Gatewright"), who(&now, "Brannoch Deepvein"));
        let quoted = format!("\"{DEED}\" [");
        let deed = between(&view, &quoted, "]").to_owned();
        let road = between(&view, "The Road [", "]").to_owned();
        assert!(!between(&view, &format!("\"{DEED}\" [{deed}]: "), "\n").contains("Hilda"), "the guard has not heard");

        // The witness walks to the gate and tells the guard.
        rule(&scene, &[("relocate", json!({"subject": existing(grix), "via": existing(road)}))]).await;
        rule(&scene, &[("communicate", json!({"speaker": existing(grix), "fact": existing(&deed), "to": "colocated"}))]).await;
        let view = table_view(&snapshot(&scene).await);
        assert!(between(&view, &format!("\"{DEED}\" [{deed}]: "), "\n").contains("Hilda"), "the guard was told");

        // Believing it, the guard regards the killer worse than a stranger.
        rule(
            &scene,
            &[(
                "declare_attitude",
                json!({"holder": existing(hilda), "toward": {"toward": "subject", "of": existing(korr)}, "delta": -60, "basis": {"basis": "rumour", "fact": existing(&deed)}, "decay": null}),
            )],
        )
        .await;
        let view = table_view(&snapshot(&scene).await);
        assert!(between(&view, "Regard (", "Persona material").contains("Hilda Gatewright ["), "{view}");

        // The law leans on the player, and the grievance is no longer unanswered.
        assert!(open_grievances(&view).contains("nothing has answered it yet"));
        rule(&scene, &[("advance_pressure", json!({"source": {"from": "subject", "of": existing(hilda)}, "target": existing(korr), "by": 30}))]).await;
        let pressed = open_grievances(&table_view(&snapshot(&scene).await));
        assert!(between(&pressed, "pressed by:", "reckonings").contains("Hilda Gatewright"), "{pressed}");
        assert!(!pressed.contains("nothing has answered it yet"), "{pressed}");

        // The victim's kin swear a reckoning with the player as counterparty.
        rule(
            &scene,
            &[(
                "create_commitment",
                json!({"subject": existing(brann), "counterparty": existing(korr), "kind": "obligation", "due": 600, "period": null, "checks": [], "statement": "Make Korr answer for Dorra."}),
            )],
        )
        .await;
        let sworn = open_grievances(&table_view(&snapshot(&scene).await));
        assert!(between(&sworn, "reckonings sworn against them:", "answered").contains("Brannoch Deepvein"), "{sworn}");
    }

    #[test]
    fn no_verb_text_refuses_violence() {
        let lower = serde_json::to_string(&declarations()).unwrap().to_lowercase();
        assert!(!lower.contains("not allowed to attack"));
        assert!(lower.find("refuse").is_none_or(|at| !lower[at..].contains("violence")));
        assert_eq!(declarations().len(), VERBS.len());
    }
}
