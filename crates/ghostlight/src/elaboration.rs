//! The world's authoring loop, inside the world.
//!
//! One jurisdiction's elaborator selects a derived answer, retrieves evidence
//! for the referents that answer names, drives a tool conversation over the
//! reducer's own vocabulary, accumulates a draft patch, submits it, and repairs
//! the same draft from the complete mismatch set the kernel returns.
//!
//! It owns no world truth. It holds no authority beyond the capability the
//! mailbox mints for it, it clears no boundary — boundaries are derived, and a
//! commit that makes the predicate stop holding is the only thing that ends one
//! — and it writes nothing but `AdmitPatch`.

use super::controllers::{
    ControllerError, ControllerNeed, ControllerWork, ControllerWorkLookup, ControllerWorkStore,
    ControllerWorkWrite, InferenceEvent, InferenceOutput, InferencePort, InferencePurpose,
    InferenceRequest, PreparedInference, RequestShape, ToolResultOracle, canonical_model,
    prepared_matches_request, tool_decode_need, tool_request,
};
#[cfg(test)]
use super::patch::RECORD_GAP_PATCH_TOOL;
#[cfg(test)]
use super::patch::FactStandingRef;
use super::lens::{self, Lens};
use super::patch::{self};
use super::patch::{
    PATCH_TOOLS, PatchToolShape, SUBMIT_PATCH_TOOL, patch_tool_signatures, patch_tools,
};
#[cfg(test)]
use super::Declaration;
use super::{
    BoundaryDigest, CausalBoundary, CommandId, ElaborationPort, EntityId, EvidenceRef,
    JurisdictionKey, KernelError, MailboxError, Mismatch, PatchAnswer, ScaleDeficitRow, SeedPort,
    SubjectId, SubjectKind, WorldId, WorldPatch, WorldPhase, WorldSnapshot,
};
use super::wave::Focus;
use async_trait::async_trait;
use model_connector::InputItem;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
#[cfg(test)]
use uuid::Uuid;

/// The elaborator wants many tool calls inside one round and several rounds for
/// repair, where the operational agent wants one terminal choice.
/// `TOOL_STEP_BUDGET` is left alone for the lane it belongs to.
///
/// A round budget is per attempt: the rounds since the last refusal, or since
/// the start. A refusal opens a fresh attempt with the whole budget, so a repair
/// is never starved by the rounds the refused draft spent.
pub(super) const ELABORATION_ROUND_BUDGET: usize = 6;
/// How many times the kernel may refuse one session's patch and the session
/// still be repaired. The refusal after these is terminal: the session ends
/// without a patch and says why, instead of being re-chosen forever.
pub(super) const MAX_REFUSALS: usize = 2;
/// A seed session authors a whole shortfall, not one answer: several subjects,
/// each with a grant, a goal, and an obligation, then a submit. Measured on
/// the road at one declaration per response, six rounds discarded everything.
pub(super) const SEED_ROUND_BUDGET: usize = 24;

const ELABORATION_NAMESPACE: &str = "ghostlight.command.elaboration.v1";

/// The answer a session is bound to, plus the ancestry it was built against,
/// the lens it drew, and the instruction text it was built with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElaboratorSession {
    pub(super) world_id: WorldId,
    pub(super) jurisdiction: JurisdictionKey,
    pub(super) answer: PatchAnswer,
    /// The boundary's own digest, or for a deficit the digest of
    /// `(world_id, jurisdiction, "deficit", ancestry)`.
    pub(super) answer_digest: BoundaryDigest,
    /// The commit digest the draft is built against.
    pub(super) ancestry: String,
    /// Drawn once when the session is first built from its command id, recorded
    /// here, and never redrawn; a resumed session reads it back.
    pub(super) lens: Lens,
    /// The instruction text this session was built with, persisted as
    /// `agent_prompt` is; integrity binds the stored invocation to this text,
    /// not to the code constant.
    pub(super) instructions: String,
}

impl ElaboratorSession {
    /// Whether two sessions answer the same thing: world, jurisdiction and
    /// answer. The answer's digest is not compared, because the command id both
    /// sessions were found under is derived from it. Ancestry, lens and
    /// instructions are not identity; they are what a recorded session carries.
    fn same_answer(&self, other: &ElaboratorSession) -> bool {
        self.world_id == other.world_id
            && self.jurisdiction == other.jurisdiction
            && self.answer == other.answer
    }
}

/// The stages one authoring session moves through. The draft is **not** a
/// field: it is re-derived from `completed` by `evaluate_elaboration_loop`,
/// exactly as an operational capture is, so a resumed session cannot submit a
/// draft the conversation does not produce. `refusals` is stored, because it
/// is the one input that cannot be re-derived from `completed` — it came from
/// the kernel, not the model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum ElaborationCheckpoint {
    ElaboratorInFlight {
        command_id: CommandId,
        session: ElaboratorSession,
        agent_prompt: String,
        refusals: Vec<Refusal>,
        completed: Vec<InferenceOutput>,
        invocation: PreparedInference,
    },
    ReadyToSubmit {
        command_id: CommandId,
        session: ElaboratorSession,
        agent_prompt: String,
        refusals: Vec<Refusal>,
        completed: Vec<InferenceOutput>,
    },
    /// The round budget ran out, or the model finished without a submit. The
    /// boundary stays derived and visible; nothing is repaired by waiting.
    NoPatch {
        command_id: CommandId,
        session: ElaboratorSession,
        agent_prompt: String,
        refusals: Vec<Refusal>,
        completed: Vec<InferenceOutput>,
        gaps: Vec<ControllerNeed>,
    },
}

/// A kernel refusal inside one authoring session. The rounds before it
/// authored a draft the kernel would not take; the rounds after it repair that
/// draft in the same conversation, with the model's own calls still in view,
/// so a mismatch site names something the model can see. `after_round` is the
/// number of completed rounds when the refusal arrived: the fold restarts the
/// draft there, and the refusal is the user turn that follows that round.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    pub(super) after_round: usize,
    pub(super) mismatches: Vec<Mismatch>,
}

impl ElaborationCheckpoint {
    pub(super) fn command_id(&self) -> CommandId {
        match self {
            Self::ElaboratorInFlight { command_id, .. }
            | Self::ReadyToSubmit { command_id, .. }
            | Self::NoPatch { command_id, .. } => *command_id,
        }
    }

    pub(super) fn session(&self) -> &ElaboratorSession {
        match self {
            Self::ElaboratorInFlight { session, .. }
            | Self::ReadyToSubmit { session, .. }
            | Self::NoPatch { session, .. } => session,
        }
    }

    pub(super) fn integrity_is_valid(&self) -> bool {
        match self {
            Self::ElaboratorInFlight {
                command_id,
                session,
                agent_prompt,
                refusals,
                completed,
                invocation,
            } => {
                !agent_prompt.is_empty()
                    && canonical_model(&invocation.invocation.request.model)
                    && match evaluate_elaboration_loop(
                        agent_prompt,
                        refusals,
                        completed,
                        ELABORATION_ROUND_BUDGET,
                    ) {
                        Ok(ElaborationLoopEvaluation::Continue { conversation }) => {
                            elaboration_request(
                                *command_id,
                                completed.len(),
                                &invocation.invocation.request.model,
                                &session.instructions,
                                conversation,
                            )
                            .is_ok_and(|expected| {
                                prepared_matches_request(
                                    invocation,
                                    &expected,
                                    *command_id,
                                    completed.len(),
                                )
                            })
                        }
                        Ok(ElaborationLoopEvaluation::Complete { .. }) | Err(_) => false,
                    }
            }
            Self::ReadyToSubmit {
                agent_prompt,
                refusals,
                completed,
                ..
            } => derive_elaboration_capture(
                agent_prompt,
                refusals,
                completed,
                ELABORATION_ROUND_BUDGET,
            )
            .is_ok_and(|capture| capture.submitted),
            Self::NoPatch {
                agent_prompt,
                refusals,
                completed,
                ..
            } => {
                derive_elaboration_capture(
                    agent_prompt,
                    refusals,
                    completed,
                    ELABORATION_ROUND_BUDGET,
                )
                .is_ok_and(|capture| !capture.submitted)
                    || ended_by_refusal(
                        agent_prompt,
                        refusals,
                        completed,
                        ELABORATION_ROUND_BUDGET,
                    )
            }
        }
    }
}

/// Whether the conversation ends in the refusal past `MAX_REFUSALS`: the last
/// refusal follows the last round, and the repair it would have opened was
/// never authored. A `NoPatch` row is either this or a conversation that
/// ended without a submit.
fn ended_by_refusal(
    agent_prompt: &str,
    refusals: &[Refusal],
    completed: &[InferenceOutput],
    budget: usize,
) -> bool {
    refusals.len() > MAX_REFUSALS
        && refusals
            .last()
            .is_some_and(|refusal| refusal.after_round == completed.len())
        && matches!(
            evaluate_elaboration_loop(agent_prompt, refusals, completed, budget),
            Ok(ElaborationLoopEvaluation::Continue { .. })
        )
}

/// A session may gather more evidence and may end, but it may never rewrite the
/// answer it bound to, the ancestry it was built against, the lens it drew, or
/// the text it was built with. This compares a row to the row that follows it,
/// so the whole session must be equal; the adoption rule in `step` compares a
/// fresh derivation to a row, and there only the answer's identity must be.
pub(super) fn valid_elaboration_progression(
    existing: &ElaborationCheckpoint,
    next: &ElaborationCheckpoint,
) -> bool {
    if existing.command_id() != next.command_id() || existing.session() != next.session() {
        return false;
    }
    match (existing, next) {
        (
            ElaborationCheckpoint::ElaboratorInFlight {
                completed: existing,
                refusals: existing_refusals,
                ..
            },
            ElaborationCheckpoint::ElaboratorInFlight {
                completed: next,
                refusals: next_refusals,
                ..
            }
            | ElaborationCheckpoint::ReadyToSubmit {
                completed: next,
                refusals: next_refusals,
                ..
            }
            | ElaborationCheckpoint::NoPatch {
                completed: next,
                refusals: next_refusals,
                ..
            },
        ) => next.starts_with(existing) && next_refusals.starts_with(existing_refusals),
        // A rejection reopens the same command id for repair in the same
        // conversation: the rounds stay, and one more refusal follows them.
        (
            ElaborationCheckpoint::ReadyToSubmit {
                completed: existing,
                refusals: existing_refusals,
                ..
            },
            ElaborationCheckpoint::ElaboratorInFlight {
                completed: next,
                refusals: next_refusals,
                ..
            },
        ) => refusal_reopens(existing, existing_refusals, next, next_refusals),
        // The refusal that ends the session: the same reopening, stored as the
        // end instead of another repair.
        (
            ElaborationCheckpoint::ReadyToSubmit {
                completed: existing,
                refusals: existing_refusals,
                ..
            },
            ElaborationCheckpoint::NoPatch {
                completed: next,
                refusals: next_refusals,
                ..
            },
        ) => refusal_reopens(existing, existing_refusals, next, next_refusals),
        _ => false,
    }
}

/// The one shape a reopening takes: the same rounds, and exactly one new
/// refusal placed after the last of them.
fn refusal_reopens(
    existing: &[InferenceOutput],
    existing_refusals: &[Refusal],
    next: &[InferenceOutput],
    next_refusals: &[Refusal],
) -> bool {
    next == existing
        && next_refusals.len() == existing_refusals.len() + 1
        && next_refusals.starts_with(existing_refusals)
        && next_refusals
            .last()
            .is_some_and(|refusal| refusal.after_round == existing.len())
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[error("{detail}")]
pub struct EvidenceError {
    detail: String,
}

/// The referents the answer names, as world labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceQuery {
    pub referents: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceReceipt {
    /// The exact reference an admitted patch may carry.
    pub(crate) reference: EvidenceRef,
    /// What the elaborator is allowed to read. Prompt material, never state.
    pub(super) excerpt: String,
    pub(super) source: String,
}

/// The Vault seam. Provenance has an owner and it is the runner: a citation
/// outside the round's retrieved set never reaches the kernel. The reducer does
/// not and must not check that a Vault receipt exists; it checks that the
/// string is canonical and that an `Admit`'s reference is listed in the same
/// patch.
#[async_trait]
pub trait EvidenceSource: Send + Sync {
    async fn retrieve(&self, query: &EvidenceQuery) -> Result<Vec<EvidenceReceipt>, EvidenceError>;
}

/// What `runtime.rs` supplies until a retrieval organ lands. The bound is real
/// and stated rather than hidden: with no receipts an elaborator can declare
/// structure and operate on it, but cannot mint quantity, because `admit`
/// requires a listed reference and there are none. Creation of quantity without
/// provenance should be impossible, not merely discouraged.
pub struct NullEvidenceSource;

#[async_trait]
impl EvidenceSource for NullEvidenceSource {
    async fn retrieve(
        &self,
        _query: &EvidenceQuery,
    ) -> Result<Vec<EvidenceReceipt>, EvidenceError> {
        Ok(Vec::new())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ElaborationCapture {
    pub(super) draft: WorldPatch,
    pub(super) gaps: Vec<ControllerNeed>,
    pub(super) inference_receipts: Vec<String>,
    pub(super) submitted: bool,
}

pub(super) enum ElaborationLoopEvaluation {
    Continue { conversation: Vec<InputItem> },
    Complete { capture: ElaborationCapture },
}

/// What one sweep did: how much demand it saw, how many sessions it started,
/// what each ended as, and every session that failed outright. The caller logs
/// or surfaces it; the library has no sink of its own for the run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub claimed: usize,
    pub started: usize,
    pub committed: usize,
    pub rejected: usize,
    pub superseded: usize,
    pub no_patch: usize,
    /// Sessions the world refused past `MAX_REFUSALS`; each was logged at error
    /// with its last refusal and is no longer claimed.
    pub abandoned: usize,
    /// Sessions that ended in an error, with the error.
    pub failed: Vec<String>,
}

impl SweepReport {
    fn count(&mut self, outcome: ElaborationOutcome) {
        match outcome {
            ElaborationOutcome::Committed => self.committed += 1,
            ElaborationOutcome::Rejected => self.rejected += 1,
            ElaborationOutcome::Superseded => self.superseded += 1,
            ElaborationOutcome::NoPatch => self.no_patch += 1,
            ElaborationOutcome::Abandoned => self.abandoned += 1,
        }
    }
}

/// What one session's step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ElaborationOutcome {
    Committed,
    /// The kernel returned a complete mismatch set; the next round repairs it.
    Rejected,
    /// The world moved under the session. Re-select; this is not a retry loop.
    Superseded,
    /// The round budget was spent without a submit. The boundary stays derived.
    NoPatch,
    /// The world refused the session's patch past `MAX_REFUSALS`. The session
    /// is stored as `NoPatch`, with the last refusal in its gap, and no sweep
    /// claims it again.
    Abandoned,
}

/// The authoring lane's runner. Holds no state between sweeps; every field is a
/// port or an identity, so a clone is the same runner.
#[derive(Clone)]
pub struct ElaborationRunner {
    mailbox: ElaborationPort,
    inference: Arc<dyn InferencePort>,
    evidence: Arc<dyn EvidenceSource>,
    work: Arc<dyn ControllerWorkStore>,
    model: String,
}

impl ElaborationRunner {
    pub(super) fn new(
        mailbox: ElaborationPort,
        inference: Arc<dyn InferencePort>,
        evidence: Arc<dyn EvidenceSource>,
        work: Arc<dyn ControllerWorkStore>,
        model: String,
    ) -> Self {
        Self {
            mailbox,
            inference,
            evidence,
            work,
            model,
        }
    }

    /// One entry of a sweep's claim set, start to finish, under the sweep's
    /// snapshot. The entry is either a fresh session under its derived id or
    /// an in-flight row the sweep adopted, under that row's id. The store row
    /// found by that id still decides the session: a boundary that survives a
    /// repair keeps its digest and therefore its command id, and a boundary
    /// whose digest moved is a different answer with a different id.
    pub(super) async fn step_session(
        &self,
        command_id: CommandId,
        fresh: ElaboratorSession,
        snapshot: &WorldSnapshot,
    ) -> Result<ElaborationOutcome, ControllerError> {
        let receipts = self
            .evidence
            .retrieve(&EvidenceQuery {
                referents: answer_referents(snapshot, &fresh.answer),
            })
            .await
            .map_err(|error| ControllerError::WorkPersistence(error.to_string()))?;
        let allowed: BTreeSet<EvidenceRef> = receipts
            .iter()
            .map(|receipt| receipt.reference.clone())
            .collect();

        // The row is the recorded session. Identity decides whether it is this
        // answer's row; everything else about the session is read from it: the
        // ancestry, because the world moving is not the answer moving, and the
        // lens and its text, because a resume never redraws. The fresh session
        // is used only when no row exists.
        let (session, existing) = match self.work.lookup(command_id).await? {
            ControllerWorkLookup::Missing => (fresh, None),
            ControllerWorkLookup::Confirmed(ControllerWork::Elaboration(checkpoint))
            | ControllerWorkLookup::CustodyUncertain(ControllerWork::Elaboration(checkpoint)) => {
                if !checkpoint.session().same_answer(&fresh) {
                    return Ok(ElaborationOutcome::Superseded);
                }
                (checkpoint.session().clone(), Some(checkpoint))
            }
            ControllerWorkLookup::Confirmed(_) | ControllerWorkLookup::CustodyUncertain(_) => {
                return Err(ControllerError::CommandMismatch);
            }
        };

        let (agent_prompt, mut refusals, mut completed) = match existing {
            Some(ElaborationCheckpoint::NoPatch { .. }) => return Ok(ElaborationOutcome::NoPatch),
            Some(
                ElaborationCheckpoint::ElaboratorInFlight {
                    agent_prompt,
                    refusals,
                    completed,
                    ..
                }
                | ElaborationCheckpoint::ReadyToSubmit {
                    agent_prompt,
                    refusals,
                    completed,
                    ..
                },
            ) => (agent_prompt, refusals, completed),
            None => (
                build_prompt(snapshot, &session, &receipts),
                Vec::new(),
                Vec::new(),
            ),
        };

        loop {
            match evaluate_elaboration_loop(
                &agent_prompt,
                &refusals,
                &completed,
                ELABORATION_ROUND_BUDGET,
            )? {
                ElaborationLoopEvaluation::Continue { conversation } => {
                    let request = elaboration_request(
                        command_id,
                        completed.len(),
                        &self.model,
                        &session.instructions,
                        conversation,
                    )?;
                    let invocation = self.inference.prepare(request).map_err(|source| {
                        ControllerError::Inference {
                            purpose: InferencePurpose::Elaboration,
                            source,
                        }
                    })?;
                    self.persist(ElaborationCheckpoint::ElaboratorInFlight {
                        command_id,
                        session: session.clone(),
                        agent_prompt: agent_prompt.clone(),
                        refusals: refusals.clone(),
                        completed: completed.clone(),
                        invocation: invocation.clone(),
                    })
                    .await?;
                    self.inference.lend_tool_results(
                        &invocation,
                        Box::new(ElaborationOracle::new(&completed, &refusals, ELABORATION_ROUND_BUDGET)),
                    );
                    let output =
                        self.inference
                            .infer(invocation.clone())
                            .await
                            .map_err(|source| ControllerError::Inference {
                                purpose: InferencePurpose::Elaboration,
                                source,
                            })?;
                    completed.push(output);
                }
                ElaborationLoopEvaluation::Complete { capture } => {
                    if !capture.submitted {
                        self.persist(ElaborationCheckpoint::NoPatch {
                            command_id,
                            session,
                            agent_prompt,
                            refusals,
                            completed,
                            gaps: capture.gaps,
                        })
                        .await?;
                        return Ok(ElaborationOutcome::NoPatch);
                    }
                    self.persist(ElaborationCheckpoint::ReadyToSubmit {
                        command_id,
                        session: session.clone(),
                        agent_prompt: agent_prompt.clone(),
                        refusals: refusals.clone(),
                        completed: completed.clone(),
                    })
                    .await?;
                    let draft = filter_evidence(capture.draft, &allowed);
                    // `check_patch_caps` is the one enforcement site for the
                    // three item caps on a `WorldPatch` value; the consumer
                    // ingress reaches it through `decode_patch`, and this is
                    // the elaboration lane's own call into the same function,
                    // so `MAX_PATCH_EVIDENCE` (never checked per-tool-call
                    // above, unlike declarations and operations before this
                    // pass) is bound here too.
                    if let Err(error) = patch::check_patch_caps(&draft) {
                        return Err(ControllerError::Serialization(format!(
                            "elaboration draft exceeded a patch item cap: {error:?}"
                        )));
                    }
                    let submitted = self
                        .mailbox
                        .submit_elaboration(
                            command_id,
                            session.jurisdiction,
                            session.answer.clone(),
                            draft,
                        )
                        .await;
                    let mismatches = match submitted {
                        Ok(_) => return Ok(ElaborationOutcome::Committed),
                        Err(MailboxError::Kernel(KernelError::PatchRejected(mismatches))) => {
                            mismatches
                        }
                        // The patch resolved and the answer still stands: the
                        // kernel names no site, so the repair is told what the
                        // answer needs.
                        Err(MailboxError::Kernel(KernelError::AnswerNotSatisfied)) => {
                            vec![unsatisfied_answer(snapshot, &session.answer)]
                        }
                        Err(MailboxError::Kernel(KernelError::AnswerNotDerived)) => {
                            return Ok(ElaborationOutcome::Superseded);
                        }
                        Err(error) => return Err(snapshot_error(error)),
                    };
                    tracing::info!(
                        command_id = ?command_id,
                        refusal = refusals.len() + 1,
                        sites = %render_refusal_sites(&mismatches),
                        "elaboration patch refused"
                    );
                    // A rejected command mutates nothing, so reusing the
                    // id is correct and the idempotency probe never sees
                    // a conflicting commit.
                    refusals.push(Refusal {
                        after_round: completed.len(),
                        mismatches,
                    });
                    if refusals.len() > MAX_REFUSALS {
                        let last = refusals.last().map_or_else(String::new, |refusal| {
                            render_refusal_sites(&refusal.mismatches)
                        });
                        tracing::error!(
                            command_id = ?command_id,
                            refusals = refusals.len(),
                            last_refusal = %last,
                            "elaboration session abandoned: the world kept refusing its patch"
                        );
                        self.persist(ElaborationCheckpoint::NoPatch {
                            command_id,
                            session,
                            agent_prompt,
                            refusals,
                            completed,
                            gaps: vec![ControllerNeed {
                                detail: format!(
                                    "The world refused the patch {} times; last refusal: {last}",
                                    MAX_REFUSALS + 1
                                ),
                            }],
                        })
                        .await?;
                        return Ok(ElaborationOutcome::Abandoned);
                    }
                    self.persist_repair(command_id, &session, &agent_prompt, &refusals, &completed)
                        .await?;
                    return Ok(ElaborationOutcome::Rejected);
                }
            }
        }
    }

    async fn persist(&self, checkpoint: ElaborationCheckpoint) -> Result<(), ControllerError> {
        match self
            .work
            .persist(&ControllerWork::Elaboration(checkpoint))
            .await?
        {
            ControllerWorkWrite::Applied | ControllerWorkWrite::AlreadyPresent => Ok(()),
            ControllerWorkWrite::CustodyUncertain => Err(ControllerError::WorkPersistence(
                "controller work custody is uncertain".into(),
            )),
        }
    }

    /// The rejection the next round must repair, persisted against the same
    /// command id, the same session, and the same conversation: the refusal is
    /// the next user turn after the rounds that earned it.
    async fn persist_repair(
        &self,
        command_id: CommandId,
        session: &ElaboratorSession,
        agent_prompt: &str,
        refusals: &[Refusal],
        completed: &[InferenceOutput],
    ) -> Result<(), ControllerError> {
        let conversation = match evaluate_elaboration_loop(
            agent_prompt,
            refusals,
            completed,
            ELABORATION_ROUND_BUDGET,
        )? {
            ElaborationLoopEvaluation::Continue { conversation } => conversation,
            ElaborationLoopEvaluation::Complete { .. } => {
                return Err(ControllerError::Serialization(
                    "a refused session finalized instead of reopening".into(),
                ));
            }
        };
        let request = elaboration_request(
            command_id,
            completed.len(),
            &self.model,
            &session.instructions,
            conversation,
        )?;
        let invocation =
            self.inference
                .prepare(request)
                .map_err(|source| ControllerError::Inference {
                    purpose: InferencePurpose::Elaboration,
                    source,
                })?;
        self.persist(ElaborationCheckpoint::ElaboratorInFlight {
            command_id,
            session: session.clone(),
            agent_prompt: agent_prompt.to_owned(),
            refusals: refusals.to_vec(),
            completed: completed.to_vec(),
            invocation,
        })
        .await
    }

    /// One sweep: one snapshot, one read of the store's in-flight sessions, one
    /// claim set, and one session per entry. One permit per session for its
    /// whole step, from the ceiling the caller owns, and at most `max_sessions`
    /// sessions start, in claim order: the rest of the demand waits for the
    /// next sweep. The library holds no concurrency or spend number of its own.
    ///
    /// `focus` orders the claim set: demand at a focus place is claimed first,
    /// so a bounded sweep spends on what the player is looking at before the
    /// rest. The focus's nodes name no place and are not read here.
    ///
    /// The claim set is the only set of sessions alive only while one sweep
    /// runs at a time. The caller's loop awaits each sweep; nothing here guards
    /// against overlap.
    ///
    /// Every spawned session finishes before this returns. A quarantine-class
    /// error is returned after that, and no session starts after one has
    /// returned such an error. A session that panics is that same error: its
    /// siblings finish, nothing starts after it, and it is returned. Any other
    /// error ends only its own session.
    pub async fn sweep(
        &self,
        permits: Arc<Semaphore>,
        max_sessions: usize,
        focus: &Focus,
    ) -> Result<SweepReport, ControllerError> {
        let mut report = SweepReport::default();
        let snapshot = self.mailbox.snapshot().await.map_err(snapshot_error)?;
        if snapshot.phase != WorldPhase::Active {
            return Ok(report);
        }
        let in_flight = self.work.elaboration_in_flight().await?;
        let entries = demand_entries(
            &snapshot,
            &sweep_jurisdictions(&snapshot),
            &in_flight,
            focus,
        )?;
        let entries = self.fair_claims(entries, &in_flight, &snapshot, focus).await?;
        report.claimed = entries.len();
        let snapshot = Arc::new(snapshot);
        // Raised by a session before it releases its permit, so the sweep sees
        // it before it starts the session that permit admits.
        let stopped = Arc::new(AtomicBool::new(false));
        let mut running = JoinSet::new();
        for (command_id, session) in entries.into_iter().take(max_sessions) {
            if stopped.load(Ordering::SeqCst) {
                break;
            }
            let Ok(permit) = permits.clone().acquire_owned().await else {
                break;
            };
            if stopped.load(Ordering::SeqCst) {
                break;
            }
            report.started += 1;
            let runner = self.clone();
            let snapshot = snapshot.clone();
            let stopped = stopped.clone();
            running.spawn(async move {
                let mut held = SessionPermit {
                    _permit: permit,
                    stopped,
                    stop: true,
                };
                let outcome = runner.step_session(command_id, session, &snapshot).await;
                held.stop = outcome
                    .as_ref()
                    .is_err_and(ControllerError::requires_quarantine);
                drop(held);
                (command_id, outcome)
            });
        }
        let mut quarantine = None;
        while let Some(joined) = running.join_next().await {
            match joined {
                Ok((_, Ok(outcome))) => report.count(outcome),
                Ok((command_id, Err(error))) if error.requires_quarantine() => {
                    report.failed.push(format!("{command_id:?}: {error}"));
                    quarantine.get_or_insert(error);
                }
                Ok((command_id, Err(error))) => {
                    tracing::error!(command_id = ?command_id, %error, "elaboration session failed");
                    report.failed.push(format!("{command_id:?}: {error}"));
                }
                Err(error) => {
                    quarantine.get_or_insert(ControllerError::Serialization(format!(
                        "an elaboration session did not return: {error}"
                    )));
                }
            }
        }
        tracing::info!(
            claimed = report.claimed,
            started = report.started,
            committed = report.committed,
            rejected = report.rejected,
            superseded = report.superseded,
            no_patch = report.no_patch,
            abandoned = report.abandoned,
            failed = report.failed.len(),
            "elaboration sweep"
        );
        quarantine.map_or(Ok(report), Err)
    }

    /// The claim set in the order a bounded sweep should spend on it. Focus is
    /// the outer key: demand at a focus place goes before the rest, so a tried
    /// entry the player is looking at is not parked behind untried demand
    /// elsewhere. Inside each band an entry no session has touched goes before
    /// one a session already tried, so an entry the kernel refused is not
    /// retried ahead of untried demand; the tried ones follow least recently
    /// stored first, so they rotate. An entry whose stored session ended
    /// without a patch is a fixed point that runs no inference, and it takes no
    /// slot.
    async fn fair_claims(
        &self,
        entries: Vec<(CommandId, ElaboratorSession)>,
        in_flight: &[(CommandId, ElaboratorSession)],
        snapshot: &WorldSnapshot,
        focus: &Focus,
    ) -> Result<Vec<(CommandId, ElaboratorSession)>, ControllerError> {
        // Band 0 is the focus; each band holds its untried and its tried.
        type Tried = Vec<((CommandId, ElaboratorSession), usize)>;
        let mut bands: [(Vec<(CommandId, ElaboratorSession)>, Tried); 2] = Default::default();
        for entry in entries {
            let band = usize::from(!entry_in_focus(snapshot, focus, &entry.1));
            let (untried, tried) = &mut bands[band];
            if let Some(position) = in_flight.iter().position(|(id, _)| *id == entry.0) {
                tried.push((entry, position));
                continue;
            }
            match self.work.lookup(entry.0).await? {
                ControllerWorkLookup::Missing => untried.push(entry),
                ControllerWorkLookup::Confirmed(ControllerWork::Elaboration(
                    ElaborationCheckpoint::NoPatch { .. },
                ))
                | ControllerWorkLookup::CustodyUncertain(ControllerWork::Elaboration(
                    ElaborationCheckpoint::NoPatch { .. },
                )) => {}
                _ => tried.push((entry, usize::MAX)),
            }
        }
        let mut ordered = Vec::new();
        for (mut untried, mut tried) in bands {
            tried.sort_by_key(|(_, position)| *position);
            untried.extend(tried.into_iter().map(|(entry, _)| entry));
            ordered.append(&mut untried);
        }
        Ok(ordered)
    }

    /// The first entry of one jurisdiction's claim set, stepped: what a sweep
    /// does for that entry, without the pool. Tests read the outcome here.
    #[cfg(test)]
    pub(super) async fn step_in(
        &self,
        jurisdiction: JurisdictionKey,
    ) -> Result<Option<ElaborationOutcome>, ControllerError> {
        let snapshot = self.mailbox.snapshot().await.map_err(snapshot_error)?;
        if snapshot.phase != WorldPhase::Active {
            return Ok(None);
        }
        let in_flight = self.work.elaboration_in_flight().await?;
        let Some((command_id, session)) = demand_entries(&snapshot, &[jurisdiction], &in_flight, &Focus::default())?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        self.step_session(command_id, session, &snapshot)
            .await
            .map(Some)
    }
}

/// One session's permit. Raises the sweep's stop before the permit is released
/// on every exit but a clean return: a quarantine-class error, or a session that
/// never returned because it panicked. `drop` runs before the fields drop, so
/// the sweep waiting on this permit sees the stop when it wakes.
struct SessionPermit {
    _permit: tokio::sync::OwnedSemaphorePermit,
    stopped: Arc<AtomicBool>,
    stop: bool,
}

impl Drop for SessionPermit {
    fn drop(&mut self) {
        if self.stop {
            self.stopped.store(true, Ordering::SeqCst);
        }
    }
}

fn snapshot_error(error: MailboxError) -> ControllerError {
    ControllerError::Snapshot(error)
}

/// Every jurisdiction the world's scale deficit names, then the uncovered
/// residual.
fn sweep_jurisdictions(snapshot: &WorldSnapshot) -> Vec<JurisdictionKey> {
    let mut jurisdictions: Vec<JurisdictionKey> = snapshot
        .scale_deficit
        .iter()
        .map(|row| row.jurisdiction)
        .collect();
    jurisdictions.dedup();
    if !jurisdictions.contains(&JurisdictionKey::Uncovered) {
        jurisdictions.push(JurisdictionKey::Uncovered);
    }
    jurisdictions
}

/// The claim set: for each jurisdiction in order, every derived boundary it
/// covers in the kernel's derivation order, then its deficit when the row is
/// nonzero. Scheduling state, rebuilt each sweep and never persisted.
///
/// Rediscovery reads state. Before anything is drawn, each entry is matched
/// against the store's in-flight sessions by world, jurisdiction and answer;
/// ancestry, lens and text are not compared. A match is the entry: its session
/// and its command id are adopted and nothing is drawn. Only an unmatched
/// entry derives an id and draws a lens.
///
/// The jurisdiction order, then a stable partition: an entry whose place is in
/// focus (see `in_focus`) first, the rest after, each class in the order above.
/// An empty focus leaves the order untouched.
///
/// A boundary under nested roots is covered by each of them, so an answer
/// already claimed is not claimed again, and no command id is claimed twice.
/// The stop condition is "no open boundary and no deficit", plus the one other
/// fixed point: a `NoPatch` session, which the store returns by id and which
/// runs no inference.
fn demand_entries(
    snapshot: &WorldSnapshot,
    jurisdictions: &[JurisdictionKey],
    in_flight: &[(CommandId, ElaboratorSession)],
    focus: &Focus,
) -> Result<Vec<(CommandId, ElaboratorSession)>, ControllerError> {
    let ancestry = snapshot.last_commit_digest.clone().unwrap_or_default();
    let mut claimed_ids = BTreeSet::new();
    let mut entries: Vec<(CommandId, ElaboratorSession)> = Vec::new();
    for &jurisdiction in jurisdictions {
        for (answer, answer_digest) in answers_in(snapshot, jurisdiction, &ancestry)? {
            if entries.iter().any(|(_, claimed)| claimed.answer == answer) {
                continue;
            }
            let entry = match adopt(snapshot.world_id, jurisdiction, &answer, in_flight) {
                Some(row) => row,
                None => fresh_session(snapshot, jurisdiction, answer, answer_digest, &ancestry)?,
            };
            if claimed_ids.insert(entry.0) {
                entries.push(entry);
            }
        }
    }
    let (focused, rest): (Vec<_>, Vec<_>) =
        entries.into_iter().partition(|(_, session)| entry_in_focus(snapshot, focus, session));
    Ok(focused.into_iter().chain(rest).collect())
}

/// What a sweep over `snapshot` would claim, in claim order, before fair
/// claims reorders by what sessions already tried. Tests read the order here.
#[cfg(test)]
pub(super) fn claim_order(snapshot: &WorldSnapshot, focus: &Focus) -> Vec<PatchAnswer> {
    demand_entries(snapshot, &sweep_jurisdictions(snapshot), &[], focus)
        .expect("the claim set derives")
        .into_iter()
        .map(|(_, session)| session.answer)
        .collect()
}

/// The place an answer's demand sits at: a boundary's own place (a
/// destination's, or the position of the subject it names), a deficit's
/// jurisdiction root. Demand with no place, the uncovered residual, sits
/// nowhere and is never in focus.
fn answer_place(snapshot: &WorldSnapshot, answer: &PatchAnswer) -> Option<EntityId> {
    let subject_place = |subject: SubjectId| snapshot.place_of(subject);
    match answer {
        PatchAnswer::Deficit(JurisdictionKey::PlaceSubtree(root)) => Some(*root),
        PatchAnswer::Deficit(JurisdictionKey::Uncovered) => None,
        PatchAnswer::Boundary(CausalBoundary::UnelaboratedDestination { place, .. }) => Some(*place),
        PatchAnswer::Boundary(
            CausalBoundary::MissingStructure { subject, .. }
            | CausalBoundary::PolityInCausalRange { subject, .. }
            | CausalBoundary::IndividuationRequired { population: subject, .. },
        ) => subject_place(*subject),
    }
}

/// Whether the demand an entry answers sits at a focus place.
fn entry_in_focus(snapshot: &WorldSnapshot, focus: &Focus, session: &ElaboratorSession) -> bool {
    answer_place(snapshot, &session.answer).is_some_and(|place| in_focus(snapshot, focus, place))
}

/// A place is in focus when it is a focus place, inside one, or one open route
/// from one, the route read either way: the player's exits and the way back.
pub(super) fn in_focus(snapshot: &WorldSnapshot, focus: &Focus, place: EntityId) -> bool {
    focus.places.iter().any(|&root| {
        snapshot_covers_place(snapshot, root, place)
            || snapshot.routes.iter().any(|route| {
                route.open
                    && ((route.from == root && route.to == place)
                        || (route.to == root && route.from == place))
            })
    })
}

/// The in-flight row that answers this entry, if any. The listing is least
/// recently stored first, so the first match is the oldest; any other is an
/// orphan, left as it is and named.
fn adopt(
    world_id: WorldId,
    jurisdiction: JurisdictionKey,
    answer: &PatchAnswer,
    in_flight: &[(CommandId, ElaboratorSession)],
) -> Option<(CommandId, ElaboratorSession)> {
    let mut matches = in_flight.iter().filter(|(_, session)| {
        session.world_id == world_id
            && session.jurisdiction == jurisdiction
            && session.answer == *answer
    });
    let adopted = matches.next()?.clone();
    for (orphan, _) in matches {
        tracing::warn!(
            adopted = ?adopted.0,
            orphan = ?orphan,
            "an in-flight elaboration row answers an entry another row already answers"
        );
    }
    Some(adopted)
}

/// The answers one jurisdiction holds, in the kernel's derivation order, each
/// with its digest.
fn answers_in(
    snapshot: &WorldSnapshot,
    jurisdiction: JurisdictionKey,
    ancestry: &str,
) -> Result<Vec<(PatchAnswer, BoundaryDigest)>, ControllerError> {
    let mut answers: Vec<(PatchAnswer, BoundaryDigest)> = snapshot
        .boundaries
        .iter()
        .filter(|boundary| boundary_in(snapshot, jurisdiction, boundary))
        .map(|boundary| {
            (
                PatchAnswer::Boundary(boundary.clone()),
                boundary_digest(boundary),
            )
        })
        .collect();
    let deficit = snapshot
        .scale_deficit
        .iter()
        .any(|row| row.jurisdiction == jurisdiction && row.deficit > 0);
    if deficit {
        // A deficit mixes the ancestry, so each admitted commit opens a fresh
        // session and the loop advances instead of resubmitting one id forever.
        let digest = digest_of(&(snapshot.world_id, jurisdiction, "deficit", ancestry))?;
        answers.push((
            PatchAnswer::Deficit(jurisdiction),
            BoundaryDigest::from_digest(digest),
        ));
    }
    Ok(answers)
}

/// The session a new run would start, with its command id. The id is derived
/// from the answer alone; the lens is drawn from that id and the world's
/// current weights, and the lens's text is authored here. When the store
/// already holds a row under this id, `step_session` discards this session and
/// reads the recorded one.
fn fresh_session(
    snapshot: &WorldSnapshot,
    jurisdiction: JurisdictionKey,
    answer: PatchAnswer,
    answer_digest: BoundaryDigest,
    ancestry: &str,
) -> Result<(CommandId, ElaboratorSession), ControllerError> {
    let command_id = session_command_id(snapshot.world_id, jurisdiction, &answer_digest)?;
    let lens = lens::draw(&snapshot.lens_weights, snapshot.world_id, command_id)
        .map_err(|error| ControllerError::Serialization(error.to_string()))?;
    Ok((
        command_id,
        ElaboratorSession {
            world_id: snapshot.world_id,
            jurisdiction,
            answer,
            answer_digest,
            ancestry: ancestry.to_owned(),
            lens,
            instructions: lens.instructions(),
        },
    ))
}

/// Selection reads the same covering the kernel's authority check does: a
/// boundary in a nested child is inside its parent's jurisdiction.
fn boundary_in(
    snapshot: &WorldSnapshot,
    jurisdiction: JurisdictionKey,
    boundary: &CausalBoundary,
) -> bool {
    let subject_place = |subject: SubjectId| snapshot.place_of(subject);
    match jurisdiction {
        JurisdictionKey::Uncovered => match boundary {
            CausalBoundary::UnelaboratedDestination { .. } => false,
            CausalBoundary::MissingStructure { subject, .. }
            | CausalBoundary::PolityInCausalRange { subject, .. }
            | CausalBoundary::IndividuationRequired {
                population: subject,
                ..
            } => subject_place(*subject).is_none(),
        },
        JurisdictionKey::PlaceSubtree(root) => match boundary {
            CausalBoundary::UnelaboratedDestination { place, .. } => {
                snapshot_covers_place(snapshot, root, *place)
            }
            CausalBoundary::MissingStructure { subject, .. }
            | CausalBoundary::PolityInCausalRange { subject, .. }
            | CausalBoundary::IndividuationRequired {
                population: subject,
                ..
            } => subject_place(*subject)
                .is_some_and(|place| snapshot_covers_place(snapshot, root, place)),
        },
    }
}

pub(crate) fn snapshot_covers_place(snapshot: &WorldSnapshot, root: EntityId, place: EntityId) -> bool {
    let containers: BTreeMap<EntityId, Option<EntityId>> = snapshot
        .places
        .iter()
        .map(|entry| (entry.id, entry.container))
        .collect();
    let mut current = Some(place);
    for _ in 0..=containers.len() {
        match current {
            None => return false,
            Some(node) if node == root => return true,
            Some(node) => current = containers.get(&node).copied().flatten(),
        }
    }
    false
}

fn boundary_digest(boundary: &CausalBoundary) -> BoundaryDigest {
    match boundary {
        CausalBoundary::UnelaboratedDestination { scope, .. }
        | CausalBoundary::MissingStructure { scope, .. }
        | CausalBoundary::PolityInCausalRange { scope, .. }
        | CausalBoundary::IndividuationRequired { scope, .. } => scope.clone(),
    }
}

/// The world labels the answer names, which is what the Vault is asked for.
fn answer_referents(snapshot: &WorldSnapshot, answer: &PatchAnswer) -> Vec<String> {
    let place_label = |id: EntityId| {
        snapshot
            .places
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.label.clone())
    };
    let subject_label = |id: SubjectId| {
        snapshot
            .subjects
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.label.clone())
    };
    match answer {
        PatchAnswer::Boundary(CausalBoundary::UnelaboratedDestination { route, place, .. }) => {
            let mut referents: Vec<String> = place_label(*place).into_iter().collect();
            referents.extend(
                snapshot
                    .routes
                    .iter()
                    .find(|entry| entry.id == *route)
                    .map(|entry| entry.label.clone()),
            );
            referents
        }
        PatchAnswer::Boundary(
            CausalBoundary::MissingStructure { subject, .. }
            | CausalBoundary::PolityInCausalRange { subject, .. }
            | CausalBoundary::IndividuationRequired {
                population: subject,
                ..
            },
        ) => subject_label(*subject).into_iter().collect(),
        PatchAnswer::Deficit(JurisdictionKey::PlaceSubtree(root)) => {
            place_label(*root).into_iter().collect()
        }
        PatchAnswer::Deficit(JurisdictionKey::Uncovered) => Vec::new(),
    }
}

fn build_prompt(
    snapshot: &WorldSnapshot,
    session: &ElaboratorSession,
    receipts: &[EvidenceReceipt],
) -> String {
    let mut prompt = String::new();
    prompt.push_str("You are elaborating one jurisdiction of a world.\n\n");
    prompt.push_str(&format!("World: {}\n", snapshot.title));
    prompt.push_str(&render_brief(snapshot));
    prompt.push_str(&format!(
        "Jurisdiction: {}\n",
        render_jurisdiction(snapshot, session.jurisdiction)
    ));
    prompt.push_str(&format!(
        "Answer: {}\n",
        render_answer(snapshot, &session.answer)
    ));
    prompt.push_str(&render_promise(snapshot, &session.answer));
    prompt.push_str(&render_clock(snapshot));
    prompt.push_str(
        "\nEverything below already stands. Reference it by its bracketed id and declare only what is missing. An affordance kind that already stands, the kernel's own speak among them, cannot be declared again: grant it by id.\n\n",
    );
    prompt.push_str(&super::table::render_world_structure(snapshot));
    prompt.push('\n');
    prompt_body(&mut prompt, receipts);
    prompt
}

/// The half of an authoring prompt that is neither jurisdiction- nor
/// phase-specific: what may be cited, what must be repaired, and which tools
/// exist. One owner, so the two lanes cannot drift on what a citation rule says
/// or on which tools are offered.
fn prompt_body(prompt: &mut String, receipts: &[EvidenceReceipt]) {
    if receipts.is_empty() {
        prompt.push_str(
            "No evidence receipts were retrieved. You may declare structure and operate on it; you cannot admit quantity without a receipt.\n\n",
        );
    } else {
        prompt.push_str("Evidence you may cite, exactly as written:\n");
        for receipt in receipts {
            prompt.push_str(&format!(
                "- {} ({}): {}\n",
                receipt.reference.text(),
                receipt.source,
                receipt.excerpt
            ));
        }
        prompt.push('\n');
    }
    prompt.push_str(&format!("Tools: {}\n", patch_tool_signatures()));
}

/// The user turn a refusal becomes. The model's earlier calls stay in the
/// conversation above it, so every site below names something it can see; the
/// draft they built is discarded, and the calls after this turn are the patch.
fn render_refusal(mismatches: &[Mismatch]) -> String {
    let mut text = String::from(
        "The world refused the patch you submitted; every site below failed a structural check. \
         The draft is discarded. Author the complete patch again with tool calls, repairing every site, then submit again:\n",
    );
    text.push_str(&render_refusal_sites(mismatches));
    text
}

/// The refusal's sites, one per line, as the model reads them and as the logs
/// record them.
fn render_refusal_sites(mismatches: &[Mismatch]) -> String {
    mismatches
        .iter()
        .map(|mismatch| format!("- {}\n", render_mismatch(mismatch)))
        .collect()
}

/// The world's own guidance, when it has any: its era and its premise. The
/// seed session's optional sentence rides beside it; the two are not the same
/// thing.
fn render_brief(snapshot: &WorldSnapshot) -> String {
    let guidance = snapshot.guidance();
    if guidance.is_empty() {
        String::new()
    } else {
        format!("World guidance:\n{guidance}\n")
    }
}

/// The clock reading every `due` is measured against. On the first SDK road
/// run the model wrote twelve commitments due at or before a clock it was
/// never shown, and the kernel refused all twelve.
fn render_clock(snapshot: &WorldSnapshot) -> String {
    format!(
        "Clock: the world reads {} fictional minutes. A commitment's due is a clock reading and must be later than that.\n",
        snapshot.now.0
    )
}

pub(super) fn render_jurisdiction(snapshot: &WorldSnapshot, jurisdiction: JurisdictionKey) -> String {
    match jurisdiction {
        JurisdictionKey::PlaceSubtree(root) => snapshot
            .places
            .iter()
            .find(|entry| entry.id == root)
            .map_or_else(
                || "an unnamed place subtree".to_owned(),
                |entry| entry.label.clone(),
            ),
        JurisdictionKey::Uncovered => "everything no declared root covers".to_owned(),
    }
}

/// What answers a promise whose counterparty can neither command nor litigate it.
const MISSING_STRUCTURE_NEEDS: &str = "the promise's counterparty must be able to command the promisor (grant_authority to the counterparty, over the promisor or a ground that covers it) or a forum must stand over the counterparty (open_forum with standing over the counterparty); declaring more subjects or facts does not answer it";

/// The promise a missing-structure boundary is about, with who holds it and who
/// it is owed to, by id, and what answers it. Empty for every other answer.
fn render_promise(snapshot: &WorldSnapshot, answer: &PatchAnswer) -> String {
    let PatchAnswer::Boundary(CausalBoundary::MissingStructure { subject, key, .. }) = answer
    else {
        return String::new();
    };
    let named = |id: SubjectId| {
        snapshot.subjects.iter().find(|entry| entry.id == id).map_or_else(
            || format!("[{}]", super::table::id_text(id)),
            |entry| format!("{} [{}]", entry.label, super::table::id_text(entry.id)),
        )
    };
    let Some(commitment) = snapshot
        .subjects
        .iter()
        .find(|entry| entry.id == *subject)
        .and_then(|entry| entry.commitments.iter().find(|held| held.key == *key))
    else {
        return String::new();
    };
    let owed = commitment
        .counterparty
        .map_or_else(|| "no one".to_owned(), named);
    format!(
        "Promise: {} promised \"{}\" to {}. It is answered when {MISSING_STRUCTURE_NEEDS}.
",
        named(*subject),
        commitment.statement.as_str(),
        owed
    )
}

/// What the world still lacks when a clean patch did not answer. The wording
/// follows each boundary's own predicate: the repair is a patch that makes the
/// predicate stop holding.
fn unsatisfied_answer(snapshot: &WorldSnapshot, answer: &PatchAnswer) -> Mismatch {
    let needs = match answer {
        PatchAnswer::Boundary(CausalBoundary::MissingStructure { .. }) => MISSING_STRUCTURE_NEEDS,
        PatchAnswer::Boundary(CausalBoundary::UnelaboratedDestination { .. }) => {
            "the place must stop being a dead end: put something in it, or give it a second route"
        }
        PatchAnswer::Boundary(_) => "the boundary's own structure must change",
        PatchAnswer::Deficit(_) => {
            "more subjects must qualify in this jurisdiction: each needs a controller, an affordance grant, a position inside it and a held goal"
        }
    };
    Mismatch::AnswerNotSatisfied {
        answered: render_answer(snapshot, answer),
        needs: needs.to_owned(),
    }
}

fn render_answer(snapshot: &WorldSnapshot, answer: &PatchAnswer) -> String {
    let referents = answer_referents(snapshot, answer).join(", ");
    match answer {
        PatchAnswer::Boundary(CausalBoundary::UnelaboratedDestination { .. }) => {
            format!("a route leads to a place with nothing in it: {referents}")
        }
        PatchAnswer::Boundary(CausalBoundary::MissingStructure { .. }) => format!(
            "a promise has a counterparty who can neither command nor litigate it: {referents}"
        ),
        PatchAnswer::Boundary(CausalBoundary::PolityInCausalRange { .. }) => {
            format!("a polity stands in causal range and is not modelled: {referents}")
        }
        PatchAnswer::Boundary(CausalBoundary::IndividuationRequired { .. }) => {
            format!("a population must be individuated: {referents}")
        }
        PatchAnswer::Deficit(_) => {
            "this jurisdiction holds fewer qualified subjects than the world means it to".to_owned()
        }
    }
}

fn render_mismatch(mismatch: &Mismatch) -> String {
    serde_json::to_string(mismatch)
        .unwrap_or_else(|_| "a structural check failed and could not be rendered".to_owned())
}

/// The same shape as the operational evaluator with three substitutions and no
/// fourth: a draft accumulates where the utterance did, many non-terminal calls
/// precede one terminal `submit`, and `record_gap` is a free detail string.
/// Serde is the only decoder; a decode failure becomes a gap, never a kernel
/// round trip.
pub(super) fn evaluate_elaboration_loop(
    prompt: &str,
    refusals: &[Refusal],
    completed: &[InferenceOutput],
    budget: usize,
) -> Result<ElaborationLoopEvaluation, ControllerError> {
    check_refusals(refusals, completed.len())?;
    let mut conversation = vec![InputItem::UserText {
        text: prompt.to_owned(),
    }];
    let mut fold = DraftFold::default();
    let mut receipts = Vec::new();
    // The first round of the current attempt; a refusal moves it.
    let mut attempt_start = 0;

    for (round, output) in completed.iter().enumerate() {
        if output.receipt_digest.is_empty() || output.receipt_digest.trim() != output.receipt_digest
        {
            return Err(ControllerError::ProviderContract {
                purpose: InferencePurpose::Elaboration,
                detail: "provider output has no canonical receipt digest".into(),
            });
        }
        receipts.push(output.receipt_digest.clone());
        let mut called_tool = false;
        for event in &output.events {
            match event {
                InferenceEvent::Text(text) => {
                    if !text.is_empty() {
                        conversation.push(InputItem::AssistantText { text: text.clone() });
                    }
                }
                InferenceEvent::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    called_tool = true;
                    conversation.push(InputItem::ToolCall {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    });
                    let result = fold.apply(name, arguments);
                    conversation.push(InputItem::ToolResult {
                        call_id: call_id.clone(),
                        output: result,
                    });
                }
            }
        }

        // A refusal after this round reopens the session instead of ending
        // it: the kernel's mismatch set is the next user turn, and the draft
        // starts again from the calls that follow it.
        if let Some(refusal) = refusal_after(refusals, round + 1) {
            if !fold.submitted {
                return Err(ControllerError::Serialization(
                    "a refusal follows a round that submitted nothing".into(),
                ));
            }
            conversation.push(InputItem::UserText {
                text: render_refusal(&refusal.mismatches),
            });
            fold = DraftFold::default();
            attempt_start = round + 1;
            continue;
        }

        let is_complete =
            fold.submitted || !called_tool || round + 1 - attempt_start == budget;
        if is_complete {
            if round + 1 != completed.len() {
                return Err(ControllerError::Serialization(
                    "elaboration evidence continued after total finalization".into(),
                ));
            }
            if !fold.submitted && called_tool && round + 1 - attempt_start == budget {
                // What was authored is still a patch; the resolver decides it,
                // not the round counter. An empty draft has nothing to submit.
                if fold.draft.declarations.is_empty() && fold.draft.operations.is_empty() {
                    fold.gaps.push(ControllerNeed {
                        detail: "The elaboration round budget ended before a submit.".into(),
                    });
                } else {
                    fold.submitted = true;
                    fold.gaps.push(ControllerNeed {
                        detail: "The round budget ended before a submit; the draft as authored was submitted.".into(),
                    });
                }
            }
            fold.draft.evidence.sort();
            fold.draft.evidence.dedup();
            return Ok(ElaborationLoopEvaluation::Complete {
                capture: ElaborationCapture {
                    draft: fold.draft,
                    gaps: fold.gaps,
                    inference_receipts: receipts,
                    submitted: fold.submitted,
                },
            });
        }
    }

    if completed.len() - attempt_start >= budget {
        return Err(ControllerError::Serialization(
            "elaboration evidence exceeded its round budget".into(),
        ));
    }
    Ok(ElaborationLoopEvaluation::Continue { conversation })
}

/// Refusals are placed by the runner, never by the model, so a malformed
/// placement is a corrupt checkpoint rather than a gap: each must follow at
/// least one completed round, none may sit past the rounds that exist, and they
/// must be strictly ordered.
fn check_refusals(refusals: &[Refusal], rounds: usize) -> Result<(), ControllerError> {
    let mut last = 0usize;
    for refusal in refusals {
        if refusal.after_round == 0
            || refusal.after_round > rounds
            || refusal.after_round <= last
            || refusal.mismatches.is_empty()
        {
            return Err(ControllerError::Serialization(
                "a refusal is placed outside the rounds it follows".into(),
            ));
        }
        last = refusal.after_round;
    }
    Ok(())
}

fn refusal_after(refusals: &[Refusal], rounds: usize) -> Option<&Refusal> {
    refusals
        .iter()
        .find(|refusal| refusal.after_round == rounds)
}

/// The draft as the calls build it. One owner for the evaluator and the oracle,
/// so a refusal restarts both folds at the same place.
#[derive(Default)]
struct DraftFold {
    draft: WorldPatch,
    gaps: Vec<ControllerNeed>,
    submitted: bool,
}

impl DraftFold {
    fn apply(&mut self, name: &str, arguments: &str) -> String {
        apply_tool_call(
            name,
            arguments,
            &mut self.draft,
            &mut self.gaps,
            &mut self.submitted,
        )
    }
}

/// The authoring lanes' replay-then-answer oracle. The budget is an argument
/// because elaboration and seed share one `InferencePurpose` and differ only in
/// how many rounds they may spend, which is why the cap rides here and not on
/// the purpose.
pub(super) struct ElaborationOracle {
    fold: DraftFold,
    remaining: u32,
}

impl ElaborationOracle {
    pub(super) fn new(completed: &[InferenceOutput], refusals: &[Refusal], budget: usize) -> Self {
        let mut fold = DraftFold::default();
        let mut attempt_start = 0;
        for (round, output) in completed.iter().enumerate() {
            for event in &output.events {
                if let InferenceEvent::ToolCall {
                    name, arguments, ..
                } = event
                {
                    let _ = fold.apply(name, arguments);
                }
            }
            if refusal_after(refusals, round + 1).is_some() {
                fold = DraftFold::default();
                attempt_start = round + 1;
            }
        }
        Self {
            fold,
            remaining: budget.saturating_sub(completed.len() - attempt_start) as u32,
        }
    }
}

impl ToolResultOracle for ElaborationOracle {
    fn remaining_rounds(&self) -> u32 {
        self.remaining
    }

    fn answer(&mut self, name: &str, arguments: &str) -> Result<String, ControllerError> {
        Ok(self.fold.apply(name, arguments))
    }
}

pub(super) fn apply_tool_call(
    name: &str,
    arguments: &str,
    draft: &mut WorldPatch,
    gaps: &mut Vec<ControllerNeed>,
    submitted: &mut bool,
) -> String {
    let Some(entry) = PATCH_TOOLS.iter().find(|entry| entry.name == name) else {
        gaps.push(tool_decode_need(
            name,
            arguments,
            "tool is not in the patch catalog",
        ));
        return format!("`{name}` is not a tool of this patch; recorded as a gap, nothing captured");
    };
    // The one place both transports' raw arguments pass through; a refused
    // patch is diagnosed from what the model actually sent, not from the
    // mismatch set alone.
    tracing::debug!(tool = name, arguments, "patch tool call captured");
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(arguments) else {
        gaps.push(tool_decode_need(
            name,
            arguments,
            "arguments are not a JSON object",
        ));
        return "arguments are not a JSON object; recorded as a gap, nothing captured".into();
    };
    match entry.shape {
        PatchToolShape::Session if name == SUBMIT_PATCH_TOOL => {
            if *submitted {
                gaps.push(ControllerNeed {
                    detail: "The elaborator submitted twice for one answer.".into(),
                });
                return "a submit is already captured".into();
            }
            *submitted = true;
            "patch submitted".into()
        }
        PatchToolShape::Session => match fields.get("detail").and_then(Value::as_str) {
            Some(detail) => {
                gaps.push(ControllerNeed {
                    detail: detail.to_owned(),
                });
                "gap recorded".into()
            }
            None => {
                gaps.push(tool_decode_need(name, arguments, "no detail was given"));
                "no detail was given; recorded as a gap, nothing captured".into()
            }
        },
        // `decode_authoring_call` is this arm's own decode, factored into the
        // table module so it has one owner: the same call is what
        // `table::decode_authoring_call` hands any consumer-neutral caller.
        // The reason a failure goes back to the model: a bare "recorded as a
        // gap" taught it nothing, and on the road it re-sent an empty
        // controller six times and submitted.
        PatchToolShape::Declare { .. } => match super::table::decode_authoring_call(name, arguments) {
            Ok(one_item) => {
                draft.declarations.extend(one_item.declarations);
                draft.evidence.extend(one_item.evidence);
                "declaration captured".into()
            }
            Err(error) => {
                gaps.push(tool_decode_need(name, arguments, &error));
                format!("arguments did not decode ({error}); recorded as a gap, nothing captured")
            }
        },
        PatchToolShape::Operate { .. } => match super::table::decode_authoring_call(name, arguments) {
            Ok(one_item) => {
                draft.operations.extend(one_item.operations);
                draft.evidence.extend(one_item.evidence);
                "operation captured".into()
            }
            Err(error) => {
                gaps.push(tool_decode_need(name, arguments, &error));
                format!("arguments did not decode ({error}); recorded as a gap, nothing captured")
            }
        },
    }
}

/// A citation outside the round's retrieved set never reaches the kernel as
/// provenance: the draft carries no such reference, so an `admit` that cited it
/// is refused on `AdmitWithoutEvidence` rather than minting quantity.
fn filter_evidence(mut draft: WorldPatch, allowed: &BTreeSet<EvidenceRef>) -> WorldPatch {
    draft
        .evidence
        .retain(|reference| allowed.contains(reference));
    draft
}

pub(super) fn derive_elaboration_capture(
    prompt: &str,
    refusals: &[Refusal],
    completed: &[InferenceOutput],
    budget: usize,
) -> Result<ElaborationCapture, ControllerError> {
    match evaluate_elaboration_loop(prompt, refusals, completed, budget)? {
        ElaborationLoopEvaluation::Complete { capture } => Ok(capture),
        ElaborationLoopEvaluation::Continue { .. } => Err(ControllerError::Serialization(
            "elaboration evidence did not finalize".into(),
        )),
    }
}

/// `instructions` is the session's recorded text, never a code constant: the
/// first round, every later round, a repair, and the integrity check all build
/// the request from what the session carries.
pub(super) fn elaboration_request(
    command_id: CommandId,
    round: usize,
    model: &str,
    instructions: &str,
    input: Vec<InputItem>,
) -> Result<InferenceRequest, ControllerError> {
    tool_request(
        command_id,
        round,
        InferencePurpose::Elaboration,
        model,
        instructions,
        input,
        patch_tools(),
        RequestShape {
            // A patch turn emits many tool calls where a decision turn emits
            // one, so the budget belongs to the caller.
            max_output_tokens: 4_000,
            parallel_tool_calls: false,
        },
    )
}

/// A session's identity is derived from the world, the jurisdiction, and the
/// answer's digest, and from nothing else a session carries: not its ancestry,
/// not its lens, not its text. It takes those three fields rather than a
/// session because the lens is drawn from this id, so the id exists before the
/// session does. A crashed loop resumes the same store row and the
/// mailbox's idempotency probe sees the same command. The derivation itself is
/// `CommandId::derived`, which is the one recipe every derived command key
/// uses.
///
/// Pass 10 moved this derivation onto `CommandId::derived`, which hashes a
/// different byte stream than the pass-9 spelling did (see
/// `soul_the_session_command_id_derivation_moved_under_the_refactor`). There is
/// no migration for command ids computed under the old spelling: a session
/// checkpointed before this pass would resume under an id the mailbox has
/// never seen, which is exactly the silent-resume failure a bumped schema is
/// for. The `controller_work` row and schema constants carry v9 for the same
/// reason the `consumer.v1` bump exists — a pre-refactor checkpoint refuses to
/// open rather than resuming under a mismatched id.
fn session_command_id(
    world_id: WorldId,
    jurisdiction: JurisdictionKey,
    answer_digest: &BoundaryDigest,
) -> Result<CommandId, ControllerError> {
    let scope = digest_of(&(world_id, jurisdiction))?;
    Ok(CommandId::derived(
        ELABORATION_NAMESPACE,
        &[&scope, answer_digest.text()],
    ))
}

fn digest_of<T: Serialize>(value: &T) -> Result<String, ControllerError> {
    let bytes = rmp_serde::to_vec_named(value)
        .map_err(|error| ControllerError::Serialization(error.to_string()))?;
    Ok(format!("sha256:{:x}", Sha256::digest(bytes)))
}

// ---- The seed lane -------------------------------------------------------
//
// Draft's authoring session, beside Active's. It shares this file's round loop,
// tool application, evidence filter, cap check, repair prompt, and checkpoint
// discipline; it differs in three places and no fourth — the phase it runs in,
// the row it selects, and the port it submits through.

const SEED_NAMESPACE: &str = "ghostlight.command.seed.v1";

/// A goal commitment carries no counterparty and can never derive a
/// `MissingStructure` boundary — a promise to oneself needs no forum. A world
/// seeded out of goals alone therefore activates with nothing for the Active
/// elaborator to answer, so this instruction requires an obligation, not a
/// goal alone, from every subject it authors.
const SEED_INSTRUCTIONS: &str = "Use only the supplied tools to author living structure inside your jurisdiction. A subject counts only when it has a controller, at least one affordance grant, and holds a goal commitment. A goal alone is not enough structure: every person and institution you author must also hold at least one obligation commitment with a counterparty, because a goal carries no counterparty and derives no boundary for the world's Active elaborator to answer. Author the shortfall you were given in as few responses as you can, making several tool calls per response, and finish with submit_patch as your last call; a session that ends without it keeps only what was authored. Recording a gap changes nothing. Every promise carries a statement of what is promised; both parties will read it. Give every person material with set_persona_material: how they speak, what they hold to, what they remember, and how they read each subject they are bound to. A person with no material has no rendered inner life and will say nothing. People hold regards of their own: where a person or an institution distrusts a kind of person (a species, a faction, a look, a rumoured sin), declare the trait on those who carry it with declare_trait, evidenced by a fact, and the prejudice with declare_attitude; it reaches only those who come to know the trait.";

/// The row a session answers, plus the ancestry it was built against. There is
/// no `PatchAnswer` here: a seed answers nothing, and giving this session an
/// answer field it must never submit would be a field that lies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedSession {
    pub(super) world_id: WorldId,
    pub(super) jurisdiction: JurisdictionKey,
    pub(super) kind: SubjectKind,
    pub(super) target: u32,
    pub(super) qualified: u32,
    /// The commit digest the draft is built against, so each landed patch opens
    /// a fresh session and the sweep advances instead of resubmitting one id.
    pub(super) ancestry: String,
}

/// Derived from the world, the row, and the ancestry, so a crashed loop resumes
/// the same store row without a registry. `patch::derive_id` keeps exactly two
/// call sites: this is a command key, not a referent id.
fn seed_command_id(session: &SeedSession) -> Result<CommandId, ControllerError> {
    let scope = digest_of(&(session.world_id, session.jurisdiction, session.kind))?;
    Ok(CommandId::derived(
        SEED_NAMESPACE,
        &[&scope, &session.ancestry],
    ))
}

/// `ElaborationCheckpoint`'s stages with `SeedSession` substituted and nothing
/// added. The draft is not a field, for the same reason it is not one there: it
/// is re-derived from `completed`, so a resumed session cannot submit a draft
/// the conversation does not produce.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum SeedCheckpoint {
    SeedInFlight {
        command_id: CommandId,
        session: SeedSession,
        agent_prompt: String,
        refusals: Vec<Refusal>,
        completed: Vec<InferenceOutput>,
        invocation: PreparedInference,
    },
    ReadyToSubmit {
        command_id: CommandId,
        session: SeedSession,
        agent_prompt: String,
        refusals: Vec<Refusal>,
        completed: Vec<InferenceOutput>,
    },
    /// The round budget ran out, or the model finished without a submit. The
    /// shortfall stays derived; nothing is repaired by waiting.
    NoPatch {
        command_id: CommandId,
        session: SeedSession,
        agent_prompt: String,
        refusals: Vec<Refusal>,
        completed: Vec<InferenceOutput>,
        gaps: Vec<ControllerNeed>,
    },
}

impl SeedCheckpoint {
    pub(super) fn command_id(&self) -> CommandId {
        match self {
            Self::SeedInFlight { command_id, .. }
            | Self::ReadyToSubmit { command_id, .. }
            | Self::NoPatch { command_id, .. } => *command_id,
        }
    }

    fn session(&self) -> &SeedSession {
        match self {
            Self::SeedInFlight { session, .. }
            | Self::ReadyToSubmit { session, .. }
            | Self::NoPatch { session, .. } => session,
        }
    }

    pub(super) fn is_initial(&self) -> bool {
        matches!(
            self,
            Self::SeedInFlight {
                completed,
                refusals,
                ..
            } if completed.is_empty() && refusals.is_empty()
        )
    }

    pub(super) fn integrity_is_valid(&self) -> bool {
        match self {
            Self::SeedInFlight {
                command_id,
                agent_prompt,
                refusals,
                completed,
                invocation,
                ..
            } => {
                !agent_prompt.is_empty()
                    && canonical_model(&invocation.invocation.request.model)
                    && match evaluate_elaboration_loop(
                        agent_prompt,
                        refusals,
                        completed,
                        SEED_ROUND_BUDGET,
                    ) {
                        Ok(ElaborationLoopEvaluation::Continue { conversation }) => seed_request(
                            *command_id,
                            completed.len(),
                            &invocation.invocation.request.model,
                            conversation,
                        )
                        .is_ok_and(|expected| {
                            prepared_matches_request(
                                invocation,
                                &expected,
                                *command_id,
                                completed.len(),
                            )
                        }),
                        Ok(ElaborationLoopEvaluation::Complete { .. }) | Err(_) => false,
                    }
            }
            Self::ReadyToSubmit {
                agent_prompt,
                refusals,
                completed,
                ..
            } => derive_elaboration_capture(agent_prompt, refusals, completed, SEED_ROUND_BUDGET)
                .is_ok_and(|capture| capture.submitted),
            Self::NoPatch {
                agent_prompt,
                refusals,
                completed,
                ..
            } => {
                derive_elaboration_capture(agent_prompt, refusals, completed, SEED_ROUND_BUDGET)
                    .is_ok_and(|capture| !capture.submitted)
                    || ended_by_refusal(agent_prompt, refusals, completed, SEED_ROUND_BUDGET)
            }
        }
    }
}

/// A session may gather more evidence and may end, but it may never rewrite the
/// row it bound to.
pub(super) fn valid_seed_progression(existing: &SeedCheckpoint, next: &SeedCheckpoint) -> bool {
    if existing.command_id() != next.command_id() || existing.session() != next.session() {
        return false;
    }
    match (existing, next) {
        (
            SeedCheckpoint::SeedInFlight {
                completed: existing,
                refusals: existing_refusals,
                ..
            },
            SeedCheckpoint::SeedInFlight {
                completed: next,
                refusals: next_refusals,
                ..
            }
            | SeedCheckpoint::ReadyToSubmit {
                completed: next,
                refusals: next_refusals,
                ..
            }
            | SeedCheckpoint::NoPatch {
                completed: next,
                refusals: next_refusals,
                ..
            },
        ) => next.starts_with(existing) && next_refusals.starts_with(existing_refusals),
        // A rejection reopens the same command id for repair in the same
        // conversation: the rounds stay, and one more refusal follows them.
        (
            SeedCheckpoint::ReadyToSubmit {
                completed: existing,
                refusals: existing_refusals,
                ..
            },
            SeedCheckpoint::SeedInFlight {
                completed: next,
                refusals: next_refusals,
                ..
            },
        ) => refusal_reopens(existing, existing_refusals, next, next_refusals),
        (
            SeedCheckpoint::ReadyToSubmit {
                completed: existing,
                refusals: existing_refusals,
                ..
            },
            SeedCheckpoint::NoPatch {
                completed: next,
                refusals: next_refusals,
                ..
            },
        ) => refusal_reopens(existing, existing_refusals, next, next_refusals),
        _ => false,
    }
}

/// What one seed `step` did, for the transport that asked for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedOutcome {
    /// Every row's deficit is zero: the terminating condition.
    Clean,
    /// The world is not Draft. Seeding is Draft's lane exactly as elaboration
    /// is Active's.
    NotDraft,
    Committed,
    /// The patch committed and the row's deficit did not strictly fall. A fixed
    /// point, not a retry.
    NoProgress,
    /// The kernel returned a complete mismatch set; the next round repairs it.
    Rejected,
    /// The world moved under the session. Re-select; this is not a retry loop.
    Superseded,
    /// The round budget was spent without a submit.
    NoPatch,
}

impl SeedOutcome {
    pub fn name(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::NotDraft => "not_draft",
            Self::Committed => "committed",
            Self::NoProgress => "no_progress",
            Self::Rejected => "rejected",
            Self::Superseded => "superseded",
            Self::NoPatch => "no_patch",
        }
    }
}

/// The Draft authoring loop. Holds no state between steps; every field is a
/// port, an identity, or the owner's own one-sentence brief.
pub struct SeedRunner {
    mailbox: SeedPort,
    inference: Arc<dyn InferencePort>,
    evidence: Arc<dyn EvidenceSource>,
    work: Arc<dyn ControllerWorkStore>,
    model: String,
    brief: Option<String>,
}

impl SeedRunner {
    pub(super) fn new(
        mailbox: SeedPort,
        inference: Arc<dyn InferencePort>,
        evidence: Arc<dyn EvidenceSource>,
        work: Arc<dyn ControllerWorkStore>,
        model: String,
        brief: Option<String>,
    ) -> Self {
        Self {
            mailbox,
            inference,
            evidence,
            work,
            model,
            brief,
        }
    }

    /// One shortfall row, start to finish.
    pub(crate) async fn step(&self) -> Result<SeedOutcome, ControllerError> {
        let snapshot = self.mailbox.snapshot().await.map_err(snapshot_error)?;
        if snapshot.phase != WorldPhase::Draft {
            return Ok(SeedOutcome::NotDraft);
        }
        let Some(row) = select_row(&snapshot) else {
            return Ok(SeedOutcome::Clean);
        };
        let session = SeedSession {
            world_id: snapshot.world_id,
            jurisdiction: row.jurisdiction,
            kind: row.kind,
            target: row.target,
            qualified: row.qualified,
            ancestry: snapshot.last_commit_digest.clone().unwrap_or_default(),
        };
        let command_id = seed_command_id(&session)?;

        let receipts = self
            .evidence
            .retrieve(&EvidenceQuery {
                referents: seed_referents(&snapshot, &session, self.brief.as_deref()),
            })
            .await
            .map_err(|error| ControllerError::WorkPersistence(error.to_string()))?;
        let allowed: BTreeSet<EvidenceRef> = receipts
            .iter()
            .map(|receipt| receipt.reference.clone())
            .collect();

        let existing = match self.work.lookup(command_id).await? {
            ControllerWorkLookup::Missing => None,
            ControllerWorkLookup::Confirmed(ControllerWork::Seed(checkpoint))
            | ControllerWorkLookup::CustodyUncertain(ControllerWork::Seed(checkpoint)) => {
                if checkpoint.session() != &session {
                    return Ok(SeedOutcome::Superseded);
                }
                Some(checkpoint)
            }
            ControllerWorkLookup::Confirmed(_) | ControllerWorkLookup::CustodyUncertain(_) => {
                return Err(ControllerError::CommandMismatch);
            }
        };

        let (agent_prompt, mut refusals, mut completed) = match existing {
            Some(SeedCheckpoint::NoPatch { .. }) => return Ok(SeedOutcome::NoPatch),
            Some(
                SeedCheckpoint::SeedInFlight {
                    agent_prompt,
                    refusals,
                    completed,
                    ..
                }
                | SeedCheckpoint::ReadyToSubmit {
                    agent_prompt,
                    refusals,
                    completed,
                    ..
                },
            ) => (agent_prompt, refusals, completed),
            None => (
                build_seed_prompt(&snapshot, &session, self.brief.as_deref(), &receipts),
                Vec::new(),
                Vec::new(),
            ),
        };

        loop {
            match evaluate_elaboration_loop(
                &agent_prompt,
                &refusals,
                &completed,
                SEED_ROUND_BUDGET,
            )? {
                ElaborationLoopEvaluation::Continue { conversation } => {
                    let request =
                        seed_request(command_id, completed.len(), &self.model, conversation)?;
                    let invocation = self.inference.prepare(request).map_err(|source| {
                        ControllerError::Inference {
                            purpose: InferencePurpose::Elaboration,
                            source,
                        }
                    })?;
                    self.persist(SeedCheckpoint::SeedInFlight {
                        command_id,
                        session: session.clone(),
                        agent_prompt: agent_prompt.clone(),
                        refusals: refusals.clone(),
                        completed: completed.clone(),
                        invocation: invocation.clone(),
                    })
                    .await?;
                    self.inference.lend_tool_results(
                        &invocation,
                        Box::new(ElaborationOracle::new(&completed, &refusals, SEED_ROUND_BUDGET)),
                    );
                    let output = self.inference.infer(invocation).await.map_err(|source| {
                        ControllerError::Inference {
                            purpose: InferencePurpose::Elaboration,
                            source,
                        }
                    })?;
                    completed.push(output);
                }
                ElaborationLoopEvaluation::Complete { capture } => {
                    if !capture.submitted {
                        let last = completed
                            .last()
                            .map(|output| format!("{output:?}"))
                            .unwrap_or_default();
                        tracing::info!(
                            rounds = completed.len(),
                            gaps = ?capture.gaps,
                            last_output = %last.chars().take(2000).collect::<String>(),
                            "seed session ended without a patch"
                        );
                        self.persist(SeedCheckpoint::NoPatch {
                            command_id,
                            session,
                            agent_prompt,
                            refusals,
                            completed,
                            gaps: capture.gaps,
                        })
                        .await?;
                        return Ok(SeedOutcome::NoPatch);
                    }
                    self.persist(SeedCheckpoint::ReadyToSubmit {
                        command_id,
                        session: session.clone(),
                        agent_prompt: agent_prompt.clone(),
                        refusals: refusals.clone(),
                        completed: completed.clone(),
                    })
                    .await?;
                    let draft = filter_evidence(capture.draft, &allowed);
                    if let Err(error) = patch::check_patch_caps(&draft) {
                        return Err(ControllerError::Serialization(format!(
                            "seed draft exceeded a patch item cap: {error:?}"
                        )));
                    }
                    let submitted = self
                        .mailbox
                        .submit_seed(command_id, snapshot.world_id, draft)
                        .await;
                    return match submitted {
                        // Termination is the deficit, not a counter the runner
                        // keeps: a commit that did not strictly lower this
                        // row's shortfall is a fixed point.
                        Ok(_) => {
                            let after = self.mailbox.snapshot().await.map_err(snapshot_error)?;
                            let remaining = row_deficit(&after, &session);
                            Ok(if remaining < row.deficit {
                                SeedOutcome::Committed
                            } else {
                                SeedOutcome::NoProgress
                            })
                        }
                        Err(MailboxError::Kernel(KernelError::PatchRejected(mismatches))) => {
                            tracing::info!(
                                mismatches = ?mismatches,
                                "seed patch rejected; a repair prompt is persisted for the next step"
                            );
                            refusals.push(Refusal {
                                after_round: completed.len(),
                                mismatches,
                            });
                            if refusals.len() > MAX_REFUSALS {
                                let last = refusals.last().map_or_else(String::new, |refusal| {
                                    render_refusal_sites(&refusal.mismatches)
                                });
                                tracing::error!(
                                    command_id = ?command_id,
                                    refusals = refusals.len(),
                                    last_refusal = %last,
                                    "seed session abandoned: the world kept refusing its patch"
                                );
                                self.persist(SeedCheckpoint::NoPatch {
                                    command_id,
                                    session,
                                    agent_prompt,
                                    refusals,
                                    completed,
                                    gaps: vec![ControllerNeed {
                                        detail: format!(
                                            "The world refused the patch {} times; last refusal: {last}",
                                            MAX_REFUSALS + 1
                                        ),
                                    }],
                                })
                                .await?;
                                return Ok(SeedOutcome::NoPatch);
                            }
                            self.persist_repair(command_id, &session, &agent_prompt, &refusals, &completed)
                                .await?;
                            Ok(SeedOutcome::Rejected)
                        }
                        Err(MailboxError::Kernel(KernelError::RevisionMismatch { .. })) => {
                            Ok(SeedOutcome::Superseded)
                        }
                        // The world left Draft while this round's inference was
                        // in flight; `submit_seed` caught it against its own
                        // fresh snapshot rather than the one this step began
                        // with.
                        Err(MailboxError::Kernel(KernelError::WrongPhase { .. })) => {
                            Ok(SeedOutcome::NotDraft)
                        }
                        Err(error) => Err(snapshot_error(error)),
                    };
                }
            }
        }
    }

    /// One bounded sweep. The budget is the caller's, because who may spend a
    /// paid endpoint is a transport question and how far a deficit has fallen
    /// is not. So is the ceiling: each session holds one permit of the
    /// caller's pool for its whole step, the same pool every other lane
    /// infers under, so a crowd of seeds cannot out-number the connector's
    /// per-caller quota.
    pub async fn sweep(
        &self,
        permits: Arc<Semaphore>,
        sessions: usize,
    ) -> Result<SeedOutcome, ControllerError> {
        let mut last = SeedOutcome::Clean;
        for _ in 0..sessions {
            let Ok(_permit) = permits.clone().acquire_owned().await else {
                break;
            };
            last = self.step().await?;
            if !matches!(last, SeedOutcome::Committed) {
                break;
            }
        }
        Ok(last)
    }

    async fn persist(&self, checkpoint: SeedCheckpoint) -> Result<(), ControllerError> {
        match self.work.persist(&ControllerWork::Seed(checkpoint)).await? {
            ControllerWorkWrite::Applied | ControllerWorkWrite::AlreadyPresent => Ok(()),
            ControllerWorkWrite::CustodyUncertain => Err(ControllerError::WorkPersistence(
                "controller work custody is uncertain".into(),
            )),
        }
    }

    async fn persist_repair(
        &self,
        command_id: CommandId,
        session: &SeedSession,
        agent_prompt: &str,
        refusals: &[Refusal],
        completed: &[InferenceOutput],
    ) -> Result<(), ControllerError> {
        let conversation =
            match evaluate_elaboration_loop(agent_prompt, refusals, completed, SEED_ROUND_BUDGET)? {
                ElaborationLoopEvaluation::Continue { conversation } => conversation,
                ElaborationLoopEvaluation::Complete { .. } => {
                    return Err(ControllerError::Serialization(
                        "a refused session finalized instead of reopening".into(),
                    ));
                }
            };
        let request = seed_request(command_id, completed.len(), &self.model, conversation)?;
        let invocation =
            self.inference
                .prepare(request)
                .map_err(|source| ControllerError::Inference {
                    purpose: InferencePurpose::Elaboration,
                    source,
                })?;
        self.persist(SeedCheckpoint::SeedInFlight {
            command_id,
            session: session.clone(),
            agent_prompt: agent_prompt.to_owned(),
            refusals: refusals.to_vec(),
            completed: completed.to_vec(),
            invocation,
        })
        .await
    }
}

/// The first shortfall the world reports, in the order the snapshot reports
/// them. The panel calls this too, so the card and the runner cannot disagree
/// about what happens next.
pub fn select_row(snapshot: &WorldSnapshot) -> Option<ScaleDeficitRow> {
    snapshot
        .scale_deficit
        .iter()
        .find(|row| row.deficit > 0)
        .copied()
}

fn row_deficit(snapshot: &WorldSnapshot, session: &SeedSession) -> u32 {
    snapshot
        .scale_deficit
        .iter()
        .find(|row| row.jurisdiction == session.jurisdiction && row.kind == session.kind)
        .map_or(0, |row| row.deficit)
}

fn seed_request(
    command_id: CommandId,
    round: usize,
    model: &str,
    input: Vec<InputItem>,
) -> Result<InferenceRequest, ControllerError> {
    tool_request(
        command_id,
        round,
        InferencePurpose::Elaboration,
        model,
        SEED_INSTRUCTIONS,
        input,
        patch_tools(),
        RequestShape {
            // A seed response carries many declarations and operations at
            // once; one call per response spent the whole budget on the road.
            max_output_tokens: 8_000,
            parallel_tool_calls: true,
        },
    )
}

/// What the Vault is asked about. Deliberately not `answer_referents`, which
/// returns nothing for the uncovered residual — the only jurisdiction a genesis
/// world has. A one-room world retrieves against its own title and the labels
/// of the places that already exist rather than against nothing.
fn seed_referents(
    snapshot: &WorldSnapshot,
    session: &SeedSession,
    brief: Option<&str>,
) -> Vec<String> {
    let mut referents = Vec::new();
    match session.jurisdiction {
        JurisdictionKey::PlaceSubtree(root) => referents.extend(
            snapshot
                .places
                .iter()
                .find(|entry| entry.id == root)
                .map(|entry| entry.label.clone()),
        ),
        JurisdictionKey::Uncovered => referents.push(snapshot.title.clone()),
    }
    if let Some(brief) = brief.map(str::trim).filter(|value| !value.is_empty()) {
        referents.push(brief.to_owned());
    }
    referents.extend(
        snapshot
            .places
            .iter()
            .take(8)
            .map(|entry| entry.label.clone()),
    );
    referents.dedup();
    referents
}

fn build_seed_prompt(
    snapshot: &WorldSnapshot,
    session: &SeedSession,
    brief: Option<&str>,
    receipts: &[EvidenceReceipt],
) -> String {
    let mut prompt = String::new();
    prompt.push_str("You are seeding a world before it opens. Nothing here is running yet.\n\n");
    prompt.push_str(&format!("World: {}\n", snapshot.title));
    prompt.push_str(&render_brief(snapshot));
    prompt.push_str(&format!(
        "Jurisdiction: {}\n",
        render_jurisdiction(snapshot, session.jurisdiction)
    ));
    prompt.push_str(&format!(
        "Shortfall: this jurisdiction is meant to hold {} {} who are alive in it; {} qualify today. Author the rest.\n",
        session.target,
        render_kind(session.kind),
        session.qualified
    ));
    // The row is a place subtree; a subject standing anywhere else fills a
    // row with no target and leaves this shortfall untouched. On the road the
    // first landed seed put all six people in the commons for want of this.
    prompt.push_str(&match session.jurisdiction {
        JurisdictionKey::PlaceSubtree(root) => format!(
            "Placement: every subject you author must stand at {} [{}] or at a place you declare inside it; a subject standing anywhere else does not count toward this shortfall.\n",
            render_jurisdiction(snapshot, session.jurisdiction),
            super::table::id_text(root)
        ),
        JurisdictionKey::Uncovered => {
            "Placement: every subject you author must stand at a place no declared root covers.\n".to_owned()
        }
    });
    if let Some(brief) = brief.map(str::trim).filter(|value| !value.is_empty()) {
        prompt.push_str(&format!("{brief}\n"));
    }
    prompt.push_str(&render_clock(snapshot));
    prompt.push_str(
        "\nA subject qualifies only when it has a controller, at least one affordance grant, and holds a goal commitment. Declare people, institutions, and populations who want something; give each a controller, grants, a position, and a goal. Give them the rest of a life: routines and obligations that recur, counterparties, channels they speak on and who controls them, authority and the offices that lend it, holdings and the dependencies those holdings serve, routes between the places they move through. A goal that nobody can hold the subject to is allowed and expected; the world's elaborator answers that gap later, so do not write it into a promise.\nEvery promise states what is promised, in the promisor's own words. Every person carries material (set_persona_material): a voice, two or three values, a few memories, and a read of each counterparty, all distinct from every other person's; without it the person has no inner life to speak from.\nPeople also carry regards no deed explains: a prejudice against a kind of person (declare_trait on those who carry it, evidenced by a fact; declare_attitude for the prejudice) reaches only those who come to know the trait.\nYou may not declare a human-controlled subject: only the world's first person is human, and that was genesis.\n\n",
    );
    prompt.push_str(&super::table::render_world_structure(snapshot));
    prompt.push('\n');
    prompt_body(&mut prompt, receipts);
    prompt
}

pub(super) fn render_kind(kind: SubjectKind) -> &'static str {
    match kind {
        SubjectKind::Person => "persons",
        SubjectKind::Institution => "institutions",
        SubjectKind::Population => "populations",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(calls: Vec<(&str, Value)>) -> InferenceOutput {
        InferenceOutput {
            events: calls
                .into_iter()
                .enumerate()
                .map(|(index, (name, arguments))| InferenceEvent::ToolCall {
                    call_id: format!("call-{index}"),
                    name: name.to_owned(),
                    arguments: arguments.to_string(),
                })
                .collect(),
            receipt_digest: "sha256:receipt".into(),
            usage: None,
        }
    }

    fn place(handle: &str) -> Value {
        serde_json::json!({"handle": handle, "label": "A Shed", "container": null})
    }

    fn capture(completed: &[InferenceOutput]) -> ElaborationCapture {
        derive_elaboration_capture("prompt", &[], completed, ELABORATION_ROUND_BUDGET)
            .expect("the loop finalizes")
    }

    /// Soul, the authoring lanes. The oracle's answer for every call in an
    /// adversarial sequence — a decode failure, a duplicate terminal, a call
    /// after the terminal, an unknown tool name, and an oversized argument —
    /// equals the string the evaluator recomputes for the same transcript, and
    /// the budget the oracle reports is the budget the evaluator still allows.
    #[test]
    fn soul_the_elaboration_oracle_equals_its_evaluator_under_adversarial_calls() {
        let oversized = serde_json::json!({
            "detail": "\u{e9}bris ".repeat(4_096),
            "unexpected": true,
        });
        let calls: Vec<(&str, Value)> = vec![
            ("declare_place", place("shed")),
            (
                RECORD_GAP_PATCH_TOOL,
                serde_json::json!({"detail": "no route"}),
            ),
            // A `detail` that is not a string: a decode failure under the
            // lane's own rule.
            (RECORD_GAP_PATCH_TOOL, serde_json::json!({"detail": 5})),
            (RECORD_GAP_PATCH_TOOL, oversized),
            // A declaration whose arguments the kernel vocabulary refuses.
            ("declare_place", serde_json::json!({"handle": "shed"})),
            ("speek", serde_json::json!({})),
        ];
        let round_zero = output(calls.clone());

        let mut oracle = ElaborationOracle::new(&[], &[], SEED_ROUND_BUDGET);
        assert_eq!(oracle.remaining_rounds() as usize, SEED_ROUND_BUDGET);
        let answers: Vec<String> = calls
            .iter()
            .map(|(name, arguments)| oracle.answer(name, &arguments.to_string()).unwrap())
            .collect();
        let ElaborationLoopEvaluation::Continue { conversation } =
            evaluate_elaboration_loop("prompt", &[], &[round_zero.clone()], SEED_ROUND_BUDGET)
                .unwrap()
        else {
            panic!("a round with no submit finalized")
        };
        let recomputed: Vec<String> = conversation
            .iter()
            .filter_map(|item| match item {
                InputItem::ToolResult { output, .. } => Some(output.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(answers, recomputed);

        // The terminal, the duplicate terminal, and a call after it. The
        // evaluator finalizes that round, so its strings are compared against
        // the same fold run straight through both rounds.
        let terminal: Vec<(&str, Value)> = vec![
            (SUBMIT_PATCH_TOOL, serde_json::json!({})),
            (SUBMIT_PATCH_TOOL, serde_json::json!({})),
            (
                RECORD_GAP_PATCH_TOOL,
                serde_json::json!({"detail": "after"}),
            ),
        ];
        let mut seeded = ElaborationOracle::new(&[round_zero.clone()], &[], SEED_ROUND_BUDGET);
        assert_eq!(
            seeded.remaining_rounds() as usize,
            SEED_ROUND_BUDGET - 1,
            "the oracle offered a turn cap the evaluator would not allow"
        );
        let seeded_answers: Vec<String> = terminal
            .iter()
            .map(|(name, arguments)| seeded.answer(name, &arguments.to_string()).unwrap())
            .collect();
        assert_eq!(
            seeded_answers,
            vec![
                "patch submitted".to_string(),
                "a submit is already captured".to_string(),
                "gap recorded".to_string(),
            ]
        );
        let mut replayed = ElaborationOracle::new(&[], &[], SEED_ROUND_BUDGET);
        let straight: Vec<String> = calls
            .iter()
            .chain(terminal.iter())
            .map(|(name, arguments)| replayed.answer(name, &arguments.to_string()).unwrap())
            .collect();
        assert_eq!(straight[..calls.len()], answers[..]);
        assert_eq!(straight[calls.len()..], seeded_answers[..]);

        // The evaluator finalizes the terminal round, and what it captured is
        // what the oracle's own fold accumulated over the same calls.
        let mut draft = WorldPatch {
            declarations: Vec::new(),
            operations: Vec::new(),
            evidence: Vec::new(),
        };
        let mut gaps = Vec::new();
        let mut submitted = false;
        for (name, arguments) in calls.iter().chain(terminal.iter()) {
            apply_tool_call(
                name,
                &arguments.to_string(),
                &mut draft,
                &mut gaps,
                &mut submitted,
            );
        }
        let ElaborationLoopEvaluation::Complete { capture } = evaluate_elaboration_loop(
            "prompt",
            &[],
            &[round_zero, output(terminal)],
            SEED_ROUND_BUDGET,
        )
        .unwrap() else {
            panic!("a submitted round stayed open")
        };
        assert!(capture.submitted && submitted);
        assert_eq!(capture.draft.declarations, draft.declarations);
        assert_eq!(capture.gaps, gaps);
    }

    /// Soul: the elaboration lane and the seed lane share one
    /// `InferencePurpose`, so the only thing that distinguishes their turn caps
    /// is the budget the oracle was built with.
    #[test]
    fn soul_the_two_authoring_lanes_carry_different_budgets_on_the_oracle() {
        assert_ne!(ELABORATION_ROUND_BUDGET, SEED_ROUND_BUDGET);
        assert_eq!(
            ElaborationOracle::new(&[], &[], ELABORATION_ROUND_BUDGET).remaining_rounds() as usize,
            ELABORATION_ROUND_BUDGET
        );
        assert_eq!(
            ElaborationOracle::new(&[], &[], SEED_ROUND_BUDGET).remaining_rounds() as usize,
            SEED_ROUND_BUDGET
        );
        // A spent budget reports zero rather than wrapping. Zero is outside the
        // sidecar's accepted turn-cap range, so an exhausted lane that somehow
        // reached the port is refused rather than quietly granted a turn.
        let spent: Vec<InferenceOutput> = (0..ELABORATION_ROUND_BUDGET + 2)
            .map(|_| {
                output(vec![(
                    RECORD_GAP_PATCH_TOOL,
                    serde_json::json!({"detail": "x"}),
                )])
            })
            .collect();
        assert_eq!(
            ElaborationOracle::new(&spent, &[], ELABORATION_ROUND_BUDGET).remaining_rounds(),
            0
        );
    }

    /// Each declaration tool call appends a `Declaration`; each operation call
    /// appends a `ComponentOp`; `submit` is terminal.
    #[test]
    fn a_draft_accumulates_in_call_order_and_submit_is_terminal() {
        let completed = vec![output(vec![
            ("declare_place", place("north")),
            ("declare_place", place("south")),
            (
                "open_route",
                serde_json::json!({"route": {"ref": "draft", "value": "hatch"}}),
            ),
            (SUBMIT_PATCH_TOOL, serde_json::json!({})),
        ])];
        let capture = capture(&completed);
        assert!(capture.submitted);
        assert_eq!(capture.draft.declarations.len(), 2);
        assert_eq!(capture.draft.operations.len(), 1);
        assert!(capture.gaps.is_empty());
        // The model's sequencing is the patch's sequencing; nothing reorders.
        assert!(matches!(
            &capture.draft.declarations[0],
            Declaration::Entity(entity) if entity.label == "A Shed"
        ));
    }

    /// A malformed call, an unknown tool, and a second submit are gaps. None of
    /// them reaches the kernel.
    #[test]
    fn a_malformed_or_duplicate_call_becomes_a_gap() {
        let completed = vec![output(vec![
            ("declare_place", serde_json::json!({"handle": 7})),
            ("invent_a_god", serde_json::json!({})),
            ("declare_place", place("north")),
            (SUBMIT_PATCH_TOOL, serde_json::json!({})),
            (SUBMIT_PATCH_TOOL, serde_json::json!({})),
        ])];
        let capture = capture(&completed);
        assert!(capture.submitted);
        assert_eq!(capture.draft.declarations.len(), 1);
        assert_eq!(capture.gaps.len(), 3);
        assert!(capture.gaps[2].detail.contains("submitted twice"));
    }

    /// A refusal keeps the conversation and restarts the draft: the rounds
    /// before it stay in view as the model's own calls, the refusal is the next
    /// user turn, and only the calls after it are the patch. The oracle folds
    /// to the same place, so the sidecar's answers and the evaluator's capture
    /// cannot disagree across the boundary.
    #[test]
    fn a_refusal_restarts_the_draft_inside_the_same_conversation() {
        let first = output(vec![
            ("declare_place", place("north")),
            (SUBMIT_PATCH_TOOL, serde_json::json!({})),
        ]);
        let refusals = vec![Refusal {
            after_round: 1,
            mismatches: vec![Mismatch::NoCanonicalChange],
        }];

        // Reopened: the refusal is the last turn and nothing has finalized.
        let ElaborationLoopEvaluation::Continue { conversation } = evaluate_elaboration_loop(
            "prompt",
            &refusals,
            std::slice::from_ref(&first),
            ELABORATION_ROUND_BUDGET,
        )
        .unwrap() else {
            panic!("a refused round finalized instead of reopening");
        };
        let InputItem::UserText { text } = conversation.last().unwrap() else {
            panic!("the refusal is not the next user turn");
        };
        assert!(text.contains("The world refused the patch you submitted"));
        assert!(text.contains(&render_mismatch(&Mismatch::NoCanonicalChange)));
        assert!(
            matches!(&conversation[1], InputItem::ToolCall { name, .. } if name == "declare_place"),
            "the refused round's calls left the conversation"
        );
        assert_eq!(
            ElaborationOracle::new(&[first.clone()], &refusals, ELABORATION_ROUND_BUDGET)
                .fold
                .draft,
            WorldPatch::default(),
            "the oracle kept the refused draft"
        );

        // Repaired: the capture is exactly the calls after the refusal.
        let second = output(vec![
            ("declare_place", place("south")),
            (SUBMIT_PATCH_TOOL, serde_json::json!({})),
        ]);
        let capture = derive_elaboration_capture(
            "prompt",
            &refusals,
            &[first, second],
            ELABORATION_ROUND_BUDGET,
        )
        .unwrap();
        assert!(capture.submitted);
        assert_eq!(capture.draft.declarations.len(), 1);
        assert_eq!(capture.inference_receipts.len(), 2, "both rounds are receipts");
    }

    /// The runner places refusals, so a misplaced one is a corrupt checkpoint:
    /// before any round, past the rounds that exist, out of order, empty, or
    /// after a round that never submitted.
    #[test]
    fn a_misplaced_refusal_is_refused_as_evidence() {
        let submitted = output(vec![
            ("declare_place", place("north")),
            (SUBMIT_PATCH_TOOL, serde_json::json!({})),
        ]);
        let unsubmitted = output(vec![("declare_place", place("north"))]);
        let refusal = |after_round: usize| Refusal {
            after_round,
            mismatches: vec![Mismatch::NoCanonicalChange],
        };
        let evaluate = |refusals: &[Refusal], completed: &[InferenceOutput]| {
            evaluate_elaboration_loop("prompt", refusals, completed, ELABORATION_ROUND_BUDGET)
                .is_err()
        };
        assert!(evaluate(&[refusal(0)], std::slice::from_ref(&submitted)));
        assert!(evaluate(&[refusal(2)], std::slice::from_ref(&submitted)));
        assert!(evaluate(
            &[refusal(2), refusal(1)],
            &[submitted.clone(), submitted.clone()]
        ));
        assert!(evaluate(
            &[Refusal {
                after_round: 1,
                mismatches: Vec::new(),
            }],
            std::slice::from_ref(&submitted)
        ));
        assert!(evaluate(&[refusal(1)], std::slice::from_ref(&unsubmitted)));
        assert!(!evaluate(&[refusal(1)], std::slice::from_ref(&submitted)));
    }

    /// Soul, pass 10. `session_command_id` was rewritten onto
    /// `CommandId::derived`, and the two spellings hash different byte streams:
    /// the old one hashed one msgpack tuple of `(world, jurisdiction, digest)`,
    /// the new one hashes a length-prefixed pair of `(digest_of(world,
    /// jurisdiction), digest text)`. The derivation is still deterministic and
    /// still keyed on the same three inputs, but a session checkpointed before
    /// this pass resumes under a different command id. That is a silent id
    /// migration for in-flight elaboration rows, and this test pins the fact so
    /// it cannot move again unnoticed.
    /// The command id of a session's identity fields, for tests that hold a
    /// whole session.
    fn id_of(session: &ElaboratorSession) -> CommandId {
        session_command_id(
            session.world_id,
            session.jurisdiction,
            &session.answer_digest,
        )
        .unwrap()
    }

    #[test]
    fn soul_the_session_command_id_derivation_moved_under_the_refactor() {
        let session = ElaboratorSession {
            world_id: WorldId::nil_for_test(),
            jurisdiction: JurisdictionKey::Uncovered,
            answer: PatchAnswer::Deficit(JurisdictionKey::Uncovered),
            answer_digest: BoundaryDigest::from_digest("sha256:deadbeef".into()),
            ancestry: "sha256:ancestry".into(),
            lens: Lens::Patina,
            instructions: Lens::Patina.instructions(),
        };
        let live = id_of(&session);
        assert_eq!(live, id_of(&session));

        // The pass-9 spelling, reproduced exactly.
        let mut hasher = Sha256::new();
        hasher.update(ELABORATION_NAMESPACE.as_bytes());
        hasher.update(
            rmp_serde::to_vec_named(&(
                session.world_id,
                session.jurisdiction,
                &session.answer_digest,
            ))
            .unwrap(),
        );
        let bytes: [u8; 16] = hasher.finalize()[..16].try_into().unwrap();
        let previous = CommandId::parse_uuid(&Uuid::from_bytes(bytes).to_string()).unwrap();
        assert_ne!(
            live, previous,
            "the derivation is unchanged; delete this test and the migration note"
        );

        // And the new recipe still separates the inputs it is keyed on.
        let moved = ElaboratorSession {
            answer_digest: BoundaryDigest::from_digest("sha256:cafe".into()),
            ..session.clone()
        };
        assert_ne!(live, id_of(&moved));
    }

    /// The author owns the size of what it authors. The kernel gets no cap.
    #[test]
    fn a_draft_past_the_declaration_cap_is_refused_by_the_shared_cap_check() {
        // The elaboration lane no longer caps a declaration mid-round: one
        // enforcement site, `check_patch_caps`, catches an over-cap draft
        // before it reaches submission (see `step`), so at this layer the
        // draft grows past the cap uncapped.
        let mut calls: Vec<(&str, Value)> = (0..=patch::MAX_PATCH_DECLARATIONS)
            .map(|index| {
                (
                    "declare_place",
                    serde_json::json!({
                        "handle": format!("shed_{index}"),
                        "label": "A Shed",
                        "container": null,
                    }),
                )
            })
            .collect();
        calls.push((SUBMIT_PATCH_TOOL, serde_json::json!({})));
        let capture = capture(&vec![output(calls)]);
        assert_eq!(
            capture.draft.declarations.len(),
            patch::MAX_PATCH_DECLARATIONS + 1
        );
        assert_eq!(
            patch::check_patch_caps(&capture.draft),
            Err(patch::PatchDecodeError::TooManyDeclarations {
                count: patch::MAX_PATCH_DECLARATIONS + 1
            })
        );
    }

    /// `MAX_PATCH_EVIDENCE` has no pre-append check at all: every admitted
    /// citation is pushed to the draft unconditionally as it is captured.
    /// `check_patch_caps` is the one place that bites, and it bites at the same
    /// function every other cap goes through -- there is no separate,
    /// unenforced evidence path on the elaboration lane.
    #[test]
    fn an_over_evidence_draft_is_refused_by_the_shared_cap_check() {
        let mut calls: Vec<(&str, Value)> = (0..=patch::MAX_PATCH_EVIDENCE)
            .map(|index| {
                (
                    "admit",
                    serde_json::json!({
                        "holder": {"ref": "existing", "value": "00000000-0000-0000-0000-000000000001"},
                        "resource": {"ref": "existing", "value": "00000000-0000-0000-0000-000000000002"},
                        "qty": 1,
                        "evidence": format!("vault:harvest-{index}"),
                    }),
                )
            })
            .collect();
        calls.push((SUBMIT_PATCH_TOOL, serde_json::json!({})));
        let capture = capture(&vec![output(calls)]);
        assert_eq!(capture.draft.evidence.len(), patch::MAX_PATCH_EVIDENCE + 1);
        assert_eq!(
            patch::check_patch_caps(&capture.draft),
            Err(patch::PatchDecodeError::TooManyEvidence {
                count: patch::MAX_PATCH_EVIDENCE + 1
            })
        );
    }

    /// Provenance has an owner and it is the runner: a citation outside the
    /// round's retrieved set never reaches the kernel as evidence.
    #[test]
    fn a_cited_evidence_ref_outside_the_retrieved_set_is_dropped() {
        let completed = vec![output(vec![
            (
                "admit",
                serde_json::json!({
                    "holder": {"ref": "existing", "value": "00000000-0000-0000-0000-000000000001"},
                    "resource": {"ref": "existing", "value": "00000000-0000-0000-0000-000000000002"},
                    "qty": 3,
                    "evidence": "vault:forged",
                }),
            ),
            (SUBMIT_PATCH_TOOL, serde_json::json!({})),
        ])];
        let capture = capture(&completed);
        assert_eq!(
            capture.draft.evidence,
            vec![EvidenceRef::new("vault:forged")]
        );
        let allowed = BTreeSet::from([EvidenceRef::new("vault:harvest")]);
        let filtered = filter_evidence(capture.draft, &allowed);
        assert!(filtered.evidence.is_empty());
        // The operation survives and is refused by the resolver's own gate.
        assert_eq!(filtered.operations.len(), 1);
    }

    /// The round budget is a fixed point, not a retry: a model that never
    /// submits ends in `NoPatch` with its gaps, and the boundary stays derived.
    #[test]
    fn a_fruitless_session_ends_without_a_patch() {
        let completed: Vec<InferenceOutput> = (0..ELABORATION_ROUND_BUDGET)
            .map(|_| {
                output(vec![(
                    RECORD_GAP_PATCH_TOOL,
                    serde_json::json!({"detail": "no lore"}),
                )])
            })
            .collect();
        let capture = capture(&completed);
        assert!(!capture.submitted);
        assert!(capture.draft.declarations.is_empty());
        assert!(capture.gaps.last().unwrap().detail.contains("round budget"));
    }

    /// A boundary that survives a repair keeps its digest and therefore its
    /// command id, so a crashed loop resumes the same store row. A different
    /// answer is a different id.
    ///
    /// L1 recorded a lens and its text on the session and left the identity
    /// alone: the id is byte-equal to the one captured before L1 (Cut 0,
    /// `base-session-id.txt`), and a session that differs only in lens, text
    /// or ancestry has the same id. The derivation takes no session, so those
    /// fields cannot reach it; the pinned text is what catches a changed
    /// recipe.
    #[test]
    fn a_session_identity_is_derived_from_its_answer() {
        let session = |digest: &str| ElaboratorSession {
            world_id: WorldId::nil_for_test(),
            jurisdiction: JurisdictionKey::Uncovered,
            answer: PatchAnswer::Deficit(JurisdictionKey::Uncovered),
            answer_digest: BoundaryDigest::from_digest(digest.to_owned()),
            ancestry: "sha256:ancestry".into(),
            lens: Lens::Patina,
            instructions: Lens::Patina.instructions(),
        };
        let first = id_of(&session("sha256:one"));
        assert_eq!(
            first,
            CommandId::parse_uuid("56dbcdb2-9337-ac07-f322-37376b58cbcb").unwrap()
        );
        assert_eq!(first, id_of(&session("sha256:one")));
        assert_ne!(first, id_of(&session("sha256:two")));
        let recorded = ElaboratorSession {
            lens: Lens::Numen,
            instructions: "text a later build wrote".into(),
            ancestry: "sha256:later".into(),
            ..session("sha256:one")
        };
        assert_eq!(first, id_of(&recorded));
    }

    // ---- Soul --------------------------------------------------------

    /// The identity's preimage is (world, jurisdiction, answer digest) and all
    /// three separate. The ancestry is deliberately not in it for the boundary
    /// lane: a boundary that survives a repair keeps its id, so the resume
    /// finds its store row; `step`'s adoption rule then reads the row's session
    /// rather than demanding the fresh one equal it.
    #[test]
    fn soul_a_session_identity_separates_world_jurisdiction_and_answer() {
        let root = EntityId(Uuid::from_u128(1));
        let sibling = EntityId(Uuid::from_u128(2));
        let session =
            |world: WorldId, jurisdiction: JurisdictionKey, digest: &str, ancestry: &str| {
                ElaboratorSession {
                    world_id: world,
                    jurisdiction,
                    answer: PatchAnswer::Deficit(jurisdiction),
                    answer_digest: BoundaryDigest::from_digest(digest.to_owned()),
                    ancestry: ancestry.to_owned(),
                    lens: Lens::Patina,
                    instructions: Lens::Patina.instructions(),
                }
            };
        let base = session(
            WorldId::nil_for_test(),
            JurisdictionKey::PlaceSubtree(root),
            "sha256:one",
            "sha256:ancestry",
        );
        let id = id_of;

        assert_ne!(
            id(&base),
            id(&session(
                WorldId::nil_for_test(),
                JurisdictionKey::PlaceSubtree(sibling),
                "sha256:one",
                "sha256:ancestry",
            )),
            "two jurisdictions on one world share an identity"
        );
        assert_eq!(
            id(&base),
            id(&session(
                WorldId::nil_for_test(),
                JurisdictionKey::PlaceSubtree(root),
                "sha256:one",
                "sha256:later",
            )),
            "the boundary lane's identity moved when only the ancestry did"
        );
    }

    /// The pass ungates `EvidenceRef::new`, so the question is whether a
    /// model-authored patch can now mint a canonical fact on a receipt nobody
    /// retrieved. It cannot: the citation is carried into `patch.evidence` by
    /// the evaluator and then dropped by `filter_evidence`, and the resolver
    /// refuses a canonical fact whose reference the patch does not list.
    #[test]
    fn soul_a_canonical_fact_cannot_be_minted_on_an_unretrieved_receipt() {
        let completed = vec![output(vec![
            (
                "declare_fact",
                serde_json::json!({
                    "handle": "flood",
                    "label": "The Flooded Hinge",
                    "statement": "The lower hinge flooded.",
                    "standing": {"standing": "canonical", "evidence": "vault:forged"},
                }),
            ),
            (SUBMIT_PATCH_TOOL, serde_json::json!({})),
        ])];
        let capture = capture(&completed);
        assert_eq!(
            capture.draft.evidence,
            vec![EvidenceRef::new("vault:forged")],
            "the citation is carried, so the runner is the one that must drop it"
        );

        // Nothing was retrieved this round, which is what `NullEvidenceSource`
        // supplies in production today.
        let filtered = filter_evidence(capture.draft, &BTreeSet::new());
        assert!(filtered.evidence.is_empty());
        // The declaration survives with its reference intact, which is exactly
        // the shape `Mismatch::FactWithoutEvidence` refuses.
        assert_eq!(filtered.declarations.len(), 1);
        assert!(matches!(
            &filtered.declarations[0],
            Declaration::Fact(fact)
                if matches!(&fact.standing, FactStandingRef::Canonical { evidence }
                    if evidence == &EvidenceRef::new("vault:forged"))
        ));
    }
    /// The refusal that follows a round which spent the whole budget is still
    /// repairable: the repair attempt has the whole budget again, and the oracle
    /// reports it, rather than the session dying at "exceeded its round budget".
    #[test]
    fn a_refusal_opens_a_fresh_round_budget_for_the_repair() {
        let drafting = || output(vec![("declare_place", place("shed"))]);
        let submitting = || output(vec![("declare_place", place("shed")), ("submit", serde_json::json!({}))]);
        let mut completed: Vec<InferenceOutput> = (0..ELABORATION_ROUND_BUDGET - 1).map(|_| drafting()).collect();
        completed.push(submitting());
        let refusals = vec![Refusal {
            after_round: completed.len(),
            mismatches: vec![Mismatch::EmptyHandle { position: 0 }],
        }];
        // The refused draft used every round the budget allows.
        assert!(matches!(
            evaluate_elaboration_loop("p", &refusals, &completed, ELABORATION_ROUND_BUDGET),
            Ok(ElaborationLoopEvaluation::Continue { .. })
        ));
        assert_eq!(
            ElaborationOracle::new(&completed, &refusals, ELABORATION_ROUND_BUDGET).remaining_rounds()
                as usize,
            ELABORATION_ROUND_BUDGET
        );
        // The repair submits in one round and finalizes.
        completed.push(submitting());
        assert!(matches!(
            evaluate_elaboration_loop("p", &refusals, &completed, ELABORATION_ROUND_BUDGET),
            Ok(ElaborationLoopEvaluation::Complete { capture }) if capture.submitted
        ));
        // A repair that never submits ends at the budget, not before and not after.
        let mut idle: Vec<InferenceOutput> = completed[..completed.len() - 1].to_vec();
        idle.extend((0..ELABORATION_ROUND_BUDGET - 1).map(|_| drafting()));
        assert!(matches!(
            evaluate_elaboration_loop("p", &refusals, &idle, ELABORATION_ROUND_BUDGET),
            Ok(ElaborationLoopEvaluation::Continue { .. })
        ));
        idle.push(drafting());
        let Ok(ElaborationLoopEvaluation::Complete { capture }) =
            evaluate_elaboration_loop("p", &refusals, &idle, ELABORATION_ROUND_BUDGET)
        else {
            panic!("the repair's last round did not finalize");
        };
        // What the repair authored is submitted as authored, with the gap named.
        assert!(capture.submitted);
        assert!(capture.gaps.iter().any(|gap| gap.detail.contains("round budget ended")));
    }

    #[test]
    fn a_sweep_report_counts_each_outcome_once() {
        let mut report = SweepReport::default();
        for outcome in [
            ElaborationOutcome::Committed,
            ElaborationOutcome::Rejected,
            ElaborationOutcome::Rejected,
            ElaborationOutcome::Superseded,
            ElaborationOutcome::Superseded,
            ElaborationOutcome::Superseded,
            ElaborationOutcome::NoPatch,
            ElaborationOutcome::NoPatch,
            ElaborationOutcome::NoPatch,
            ElaborationOutcome::NoPatch,
            ElaborationOutcome::Abandoned,
        ] {
            report.count(outcome);
        }
        assert_eq!(
            (report.committed, report.rejected, report.superseded, report.no_patch, report.abandoned),
            (1, 2, 3, 4, 1)
        );
    }
}
