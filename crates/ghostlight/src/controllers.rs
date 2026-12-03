//! The two cognition modes behind one exact world opportunity.
//!
//! This organ may ask models to think. It cannot mint authority: it reads one
//! `WorldMailbox` snapshot, binds one controller-owned opportunity, and submits
//! one typed exercise or decline through that same mailbox. The model-facing
//! tools never carry caller, controller, world, opportunity, revision, or
//! affordance fields.

use super::elaboration::{
    ElaborationCheckpoint, ElaborationRunner, ElaboratorSession, EvidenceSource,
    NullEvidenceSource, SeedCheckpoint, SeedRunner, valid_elaboration_progression,
    valid_seed_progression,
};
use super::local_inference::{
    DEFAULT_LOCAL_MODEL_PREFIX, HostedBinding, LocalBinding, open_hosted_port, open_local_port,
};
use super::sdk_inference::{
    ChildProcessLink, DEFAULT_SDK_MODEL_PREFIX, RoutedInferencePort, SdkBinding, SdkInferencePort,
};
use super::tool_schema;
#[cfg(test)]
use crate::AffordanceId;
use crate::{
    AffordanceSnapshot, AuthorityGrant, Bounds, Cell, CellId, CommandId,
    CommitReceipt, Confidence, Constituent, ControllerMode, ControllerPort, Cost,
    DecisionInvocation, DecisionOpportunity, DependencyTarget, EdgeId, ElaborationPort, EntityId,
    EntityKind, FactStandingView, KernelError, KnowledgeSnapshot, KnowledgeSource, Magnitude,
    MailboxError, OfficeSnapshot, ProposedEffect, Quantity, RefKind, Resolution, RoleBinding,
    ScopeComponents, ScopeDigest, SeedPort, Statement, SubjectId, SubjectKind, SubjectSnapshot, SubmitReceipt,
    Target, TickIndex, WorldMailbox, WorldSnapshot, handle_for,
};
use async_trait::async_trait;
use chrono::Utc;
use model_connector::{
    CacheRetention, ConnectorClient, ConnectorClientError, FailureKind, InputItem, ProviderRequest, ReasoningEffort,
    Refusal,
    ToolChoice, ToolDefinition, TransportDisposition, TransportEventPayload, TransportInvocation,
    TransportResult,
    TransportOutcome, provider_request_sha256,
};
use cultcache_rs::{CacheBackingStore, CultCacheEnvelope, OwnedRedbMessagePackBackingStore};
use ghostlight_persona_projection::{
    CaptureToolFeedback, GroupedAgentPrompt, InterpretationAccumulator, InterpretationFinalization,
    InterpretationReport, InterpreterPrompt, LabeledView, OperationalAgentPrompt, PersonaPrompt,
    NarratorPrompt, PersonaTurn, PersonaTurnBinding, ProjectorPrompt, RecordGapToolCall, SourceSpan, TranslationGapKind,
    build_grouped_agent_prompt, build_interpreter_prompt, build_operational_agent_prompt,
    build_narrator_prompt, build_persona_prompt, build_projector_prompt, sha256,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use zeroize::Zeroizing;

const MAX_CONNECTOR_FRAME_BYTES: usize = 1_052_672;
/// How far ahead an invocation may claim to be valid. The connector refuses
/// an expiry beyond its own skew bound as `Expired`, so this is the daemon's
/// number, not ours; it is admission validity, not generation time.
pub(super) const REQUEST_EXPIRY: Duration = Duration::from_secs(300);
/// One provider round's whole lifetime as seen from this side of the socket:
/// the connector replies once at the end, so the read timeout bounds an
/// entire generation, and a seed patch at medium effort was measured past
/// five minutes.
pub(super) const RESPONSE_TIMEOUT: Duration = Duration::from_secs(900);
pub(super) const TOOL_STEP_BUDGET: usize = 4;
/// The grouped protocol asks for every call in one round, so this budget buys
/// exactly one repair round after decode gaps are reported back. It deliberately
/// does not scale with the cell: a cell that needs three rounds of repair is a
/// cell that should have been smaller.
pub(super) const CELL_TOOL_STEP_BUDGET: usize = 2;
/// Separates a constituent handle from the tool it names. Attribution is
/// carried by tool identity, never by a model-written argument.
const HANDLE_SEPARATOR: &str = "__";
const PERSONA_WORD_BUDGET: usize = 180;
/// The storyteller carries the replies of several people in their own voices
/// beside the scene, so it is given more room than a Persona turn.
const NARRATOR_WORD_BUDGET: usize = 320;
const CONTROLLER_WORK_ROW: &str = "controller_work.v19";
/// The `controller-work` state slot's schema. `pub` so a deploy recipe (or a
/// test pinning one) can check
/// itself against this constant instead of hand-copying the version number.
pub const CONTROLLER_WORK_SCHEMA: &str = "ghostlight.controller_work.v19";

/// The Interpreter's byte-span capture tool. It is not the generated `speak`
/// affordance tool: one captures an utterance out of preserved prose, the other
/// is a projection of a catalog entry.
const INTERPRETER_SPEAK_TOOL: &str = "speak";
const INTERPRETER_DISPLAY_TOOL: &str = "display";

/// The kind name the narrative lane looks for among its granted entries. The
/// kernel carries the name and branches on it nowhere; matching on it here is a
/// consumer reading data, which is where genre belongs.
const SPEAK_KIND: &str = "speak";
const INTERPRETER_RECORD_GAP_TOOL: &str = "record_gap";
const RECORD_NEED_TOOL: &str = "record_need";
const FINISH_INTERPRETATION_TOOL: &str = "finish_interpretation";
const FINISH_WITHOUT_PROPOSAL_TOOL: &str = "finish_without_proposal";
const PERSONA_PROVIDER_INSTRUCTIONS: &str =
    "Respond only in natural prose to the lived moment in the user message.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InferencePurpose {
    Projector,
    Persona,
    Interpreter,
    OperationalAgent,
    /// One inference over a cell's labeled constituent views. Distinct from
    /// `OperationalAgent` so a grouped request's derived ids can never collide
    /// with a detail turn's, and so the output budget and the parallel-call
    /// shape a cell needs do not leak into the singleton path.
    GroupedAgent,
    Elaboration,
    /// Dungeon's play agent: one model reading the whole world under `Play`
    /// authority. Distinct from every other purpose so its request identity
    /// can never collide with a controller lane's.
    Play,
}

/// One exact provider request. Keeping the native request visible at this seam
/// makes the prose-only Persona boundary structurally inspectable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceRequest {
    purpose: InferencePurpose,
    provider: ProviderRequest,
}

impl InferenceRequest {
    /// The model this request names, read before it is prepared. Routing is the
    /// one decision that has to be made on an unprepared request.
    pub(crate) fn provider_model(&self) -> &str {
        &self.provider.model
    }

    /// The provider request this will send, read for inspection.
    pub fn provider_request(&self) -> &ProviderRequest {
        &self.provider
    }

    /// This request without a cache breakpoint. For a call that is its own
    /// whole conversation: nothing will ever read what a breakpoint writes,
    /// and a write costs more than plain input.
    pub fn uncached(mut self) -> Self {
        self.provider.cache_retention = None;
        self
    }
}

/// The one owner of how long a lane's prompt prefix is kept by the provider.
///
/// The connector places one breakpoint, on the last block of the last message,
/// and the provider caches everything before it: tools, then instructions,
/// then the conversation so far. A later request reads that entry only if its
/// own prefix is byte-identical up to the entry's end, and every lane's
/// conversation is an append-only rebuild of its recorded opening prompt and
/// completed rounds, so the next round of the same loop is what reads it.
///
/// - `Play`, the table's loop: a turn can wait on the player (`ask_player`)
///   for minutes between two rounds, past the short lifetime, so the entry is
///   kept for the long one.
/// - The tool loops that run unattended (`Interpreter`, `OperationalAgent`,
///   `GroupedAgent`, `Elaboration`, which carries seed sessions too): rounds
///   follow each other in seconds, so the short lifetime covers them at the
///   cheaper write price.
/// - `Projector` and `Persona` are single-round prose: nothing reads a write.
fn lane_cache_retention(purpose: InferencePurpose) -> Option<CacheRetention> {
    match purpose {
        InferencePurpose::Play => Some(CacheRetention::Long),
        InferencePurpose::Interpreter
        | InferencePurpose::OperationalAgent
        | InferencePurpose::GroupedAgent
        | InferencePurpose::Elaboration => Some(CacheRetention::Short),
        InferencePurpose::Projector | InferencePurpose::Persona => None,
    }
}

/// The exact connector invocation, including expiry and native provenance.
/// Replaying this value may recover a completed connector response; rebuilding
/// it under the same request ID would be a replay conflict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedInference {
    pub purpose: InferencePurpose,
    pub(super) invocation: TransportInvocation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InferenceEvent {
    Text(String),
    ToolCall {
        call_id: String,
        name: String,
        arguments: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceOutput {
    pub(super) events: Vec<InferenceEvent>,
    pub(super) receipt_digest: String,
    /// What the provider reported spending on this reply. `None` is a reply
    /// that reported none (the connector lane's receipt carries no counts);
    /// it is never a zero.
    #[serde(default)]
    pub(super) usage: Option<TokenUsage>,
}

/// Tokens one reply cost, as the provider counted them. `prompt` is the
/// whole prompt, cache hits included; `cached_prompt` is the part the
/// provider served from its cache, `None` when it reported no cache figure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt: u64,
    pub completion: u64,
    pub cached_prompt: Option<u64>,
}

impl InferenceOutput {
    /// What a port returns from `infer`. The receipt digest is the provider's
    /// own, carried verbatim; this constructor does not mint one.
    pub fn new(events: Vec<InferenceEvent>, receipt_digest: impl Into<String>) -> Self {
        Self {
            events,
            receipt_digest: receipt_digest.into(),
            usage: None,
        }
    }

    /// The same output carrying the provider's reported token usage.
    pub fn with_usage(mut self, usage: TokenUsage) -> Self {
        self.usage = Some(usage);
        self
    }

    pub(super) fn prose_only(
        self,
        purpose: InferencePurpose,
    ) -> Result<(String, String), ControllerError> {
        let mut prose = String::new();
        for event in self.events {
            match event {
                InferenceEvent::Text(text) => prose.push_str(&text),
                InferenceEvent::ToolCall { .. } => {
                    return Err(ControllerError::ProviderContract {
                        purpose,
                        detail: "a prose-only request returned a tool call".into(),
                    });
                }
            }
        }
        if self.receipt_digest.is_empty() || self.receipt_digest.trim() != self.receipt_digest {
            return Err(ControllerError::ProviderContract {
                purpose,
                detail: "provider output has no receipt digest".into(),
            });
        }
        Ok((prose, self.receipt_digest))
    }
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[error("{detail}")]
pub struct InferenceFault {
    disposition: InferenceFaultDisposition,
    class: InferenceFaultClass,
    /// Fixed text chosen by the port that built the fault. A `&'static str`
    /// stops a constructor from being handed a `String` computed from a
    /// request, reply, endpoint or error `Display` by accident. It is not a
    /// seal: the constructors are `pub`, and `Box::leak` turns any `String`
    /// into a `&'static str`. What keeps input values out of a fault is each
    /// port's canary test, so a new port needs one.
    detail: &'static str,
}

/// What kind of trouble a fault is, as a typed value: the one place a reader
/// learns it without parsing `detail`. Disposition says what the owning flow
/// may do (retry, recover, quarantine); the class says what happened. A port
/// that can tell classifies at construction (`classed`), and every other
/// constructor leaves `Unclassified`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InferenceFaultClass {
    /// The connection to the endpoint could not be made.
    Connect,
    /// The connection was made but no HTTP status arrived: closed, reset or
    /// an empty reply.
    NoResponse,
    /// The request ran out of time.
    Timeout,
    /// The endpoint answered with this non-success status.
    Status(u16),
    /// The endpoint's reply was not the declared shape.
    BadReply,
    /// A recording port refused the call because it could pass the run's
    /// token cap. Nothing was sent; the run stops and does not retry.
    BudgetExhausted,
    /// The connector does not allow the requested model. Terminal: the lane's
    /// model name is wrong for this connector.
    ModelNotAllowed,
    /// The requested output allowance exceeds the connector's bound.
    OutputBound,
    /// The request is larger than the connector will carry.
    PayloadBound,
    /// The connector found another provider's reasoning state in the request.
    ForeignReasoningState,
    /// The provider is refusing requests until its own window resets.
    ProviderRejected,
    /// The provider answered that the request is too frequent.
    RateLimited,
    /// The provider could not be reached or answered with an outage.
    Unavailable,
    /// The provider judged the request itself invalid. Terminal.
    InvalidRequest,
    /// The provider rejected the connector's credential. Terminal.
    Authentication,
    /// The provider failed in a way it did not type, or its result could not
    /// be carried. Terminal.
    ProviderFailed,
    Unclassified,
}

/// The three-way disposition an `InferenceFault` carries, readable but not
/// independently constructible: `InferenceFault`'s own named constructors
/// (`retryable`, `integrity_violation`, `recovery_required`) remain the only
/// way to produce one, so this being `pub` widens what Dungeon can read, not
/// what it can author (PA.f60).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InferenceFaultDisposition {
    Retryable,
    RecoveryRequired,
    IntegrityViolation,
}

impl InferenceFault {
    pub(super) fn new(detail: &'static str) -> Self {
        Self {
            disposition: InferenceFaultDisposition::RecoveryRequired,
            class: InferenceFaultClass::Unclassified,
            detail: detail,
        }
    }

    /// Transport trouble the owning flow may retry.
    pub fn retryable(detail: &'static str) -> Self {
        Self {
            disposition: InferenceFaultDisposition::Retryable,
            class: InferenceFaultClass::Unclassified,
            detail: detail,
        }
    }

    /// The one disposition that makes `ControllerError::requires_quarantine`
    /// true for an `Inference` fault: the provider's answer cannot be trusted,
    /// so the tick driver stops rather than commits.
    pub fn integrity_violation(detail: &'static str) -> Self {
        Self {
            disposition: InferenceFaultDisposition::IntegrityViolation,
            class: InferenceFaultClass::Unclassified,
            detail: detail,
        }
    }

    /// The non-quarantining failure: this purpose cannot complete, but a
    /// sibling cell in the same tick is unaffected.
    pub fn recovery_required(detail: &'static str) -> Self {
        Self::new(detail)
    }

    /// The run's token cap would be passed by this call, so it was not made.
    /// An integrity violation is the one disposition that stops the owning
    /// flow without retrying, which is what a spent budget asks for.
    pub(crate) fn budget_exhausted() -> Self {
        Self::integrity_violation("the run's token cap would be passed by this call")
            .classed(InferenceFaultClass::BudgetExhausted)
    }

    /// Names what kind of trouble this fault is.
    pub(super) fn classed(mut self, class: InferenceFaultClass) -> Self {
        self.class = class;
        self
    }

    /// The fault's class, read-only.
    pub fn class(&self) -> InferenceFaultClass {
        self.class
    }

    /// What this fault says happened, in words fixed at its construction: no
    /// endpoint, key or provider text can reach it, so it is safe to show.
    pub fn detail(&self) -> &'static str {
        self.detail
    }

    pub(super) fn requires_recovery(&self) -> bool {
        self.disposition == InferenceFaultDisposition::RecoveryRequired
    }

    /// The fault's own disposition, read-only (PA.f60): Dungeon has no
    /// library-internal access to `requires_recovery`/`integrity_was_violated`
    /// (both `pub(super)`), so it had no way to read what kind of fault it
    /// was holding at all.
    pub fn disposition(&self) -> InferenceFaultDisposition {
        self.disposition
    }

    pub(super) fn integrity_was_violated(&self) -> bool {
        self.disposition == InferenceFaultDisposition::IntegrityViolation
    }
}

/// A call id the connector's own validators would refuse cannot be persisted:
/// the evaluator rebuilds these into `InputItem`s that `validate()` will
/// see again. Both the local and SDK ports police a provider reply against
/// this one rule, so there is one copy rather than two that can drift.
pub(super) fn call_id_is_valid(call_id: &str) -> bool {
    !call_id.is_empty() && call_id.len() <= 64 && call_id.is_ascii()
}

pub(super) fn tool_name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// One lane's own answer to "what does this tool call return", lent to the
/// inference port for exactly one query. A port that runs the tool loop needs a
/// real result before the model will take another turn, and the only correct
/// result is the one the lane's evaluator will recompute when it re-derives the
/// finished round from `completed`. So this is not a second implementation: it
/// is the same fold, over the calls made so far, into fresh state. A port that
/// computed its own answer would put a string in front of the model that no
/// durable evidence records and no check can catch.
pub trait ToolResultOracle: Send {
    /// The lane's remaining round budget, lowered to a transport's turn cap so
    /// one query cannot exceed what the evaluator would have allowed.
    fn remaining_rounds(&self) -> u32;

    /// The next call in this query. Errors are the lane's own hard contract
    /// errors; the port aborts the query rather than inventing a string.
    fn answer(&mut self, name: &str, arguments: &str) -> Result<String, ControllerError>;
}

#[async_trait]
pub trait InferencePort: Send + Sync {
    fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault>;

    async fn infer(&self, request: PreparedInference) -> Result<InferenceOutput, InferenceFault>;

    /// Lends a lane's tool-result owner to the port for one query, keyed by the
    /// prepared request's own id. The default ignores it: the connector returns
    /// tool calls inert and the evaluator computes every result at
    /// re-derivation, so only a port that runs the tool loop needs one.
    fn lend_tool_results(&self, _prepared: &PreparedInference, _oracle: Box<dyn ToolResultOracle>) {
    }
}

/// Wraps any `InferencePort` and appends every prepared request and its output
/// to one file, so a road run can show the whole membrane: what the Projector,
/// the Persona, and the Interpreter were each given and what each returned.
///
/// It decorates; it constructs nothing sealed. Whether a deployment ever builds
/// one is the consumer's rule, not this crate's: prose reaches durable state
/// only as receipt-bound evidence, and the logs redact it by design.
pub struct TracingInferencePort {
    inner: Arc<dyn InferencePort>,
    path: PathBuf,
}

impl TracingInferencePort {
    pub fn new(inner: Arc<dyn InferencePort>, path: PathBuf) -> Self {
        Self { inner, path }
    }

    fn render_request(prepared: &PreparedInference) -> String {
        let request = &prepared.invocation.request;
        let mut out = format!(
            "\n==== {:?} model={} request={}\n",
            prepared.purpose, request.model, request.request_id
        );
        if !request.instructions.is_empty() {
            out.push_str(&format!("-- instructions --\n{}\n", request.instructions));
        }
        out.push_str("-- input --\n");
        for item in &request.input {
            match item {
                InputItem::UserText { text } => out.push_str(&format!("[user]\n{text}\n")),
                InputItem::AssistantText { text } => {
                    out.push_str(&format!("[assistant]\n{text}\n"));
                }
                InputItem::ToolCall {
                    name, arguments, ..
                } => out.push_str(&format!("[tool call {name}]\n{arguments}\n")),
                InputItem::ToolResult { output, .. } => {
                    out.push_str(&format!("[tool result]\n{output}\n"));
                }
                InputItem::ReasoningState { .. } => out.push_str("[reasoning state]\n"),
            }
        }
        if !request.tools.is_empty() {
            out.push_str("-- tools --\n");
            for tool in &request.tools {
                out.push_str(&format!(
                    "{}: {}\n{}\n",
                    tool.name, tool.description, tool.parameters_json
                ));
            }
        }
        out
    }

    fn render_output(result: &Result<InferenceOutput, InferenceFault>) -> String {
        let mut out = String::from("-- output --\n");
        match result {
            Ok(output) => {
                for event in &output.events {
                    match event {
                        InferenceEvent::Text(text) => out.push_str(&format!("[text]\n{text}\n")),
                        InferenceEvent::ToolCall {
                            name, arguments, ..
                        } => out.push_str(&format!("[tool call {name}]\n{arguments}\n")),
                    }
                }
            }
            Err(fault) => out.push_str(&format!("[fault]\n{}\n", fault.detail)),
        }
        out
    }
}

#[async_trait]
impl InferencePort for TracingInferencePort {
    fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
        self.inner.prepare(request)
    }

    async fn infer(&self, request: PreparedInference) -> Result<InferenceOutput, InferenceFault> {
        let rendered = Self::render_request(&request);
        let result = self.inner.infer(request).await;
        let mut text = rendered;
        text.push_str(&Self::render_output(&result));
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            use std::io::Write as _;
            let _ = file.write_all(text.as_bytes());
        }
        result
    }

    fn lend_tool_results(&self, prepared: &PreparedInference, oracle: Box<dyn ToolResultOracle>) {
        self.inner.lend_tool_results(prepared, oracle);
    }
}

impl PreparedInference {
    /// The one place a `PreparedInference` is built. Every port calls it,
    /// including a port a consumer implements outside this crate, so a request
    /// prepared by one transport and a request prepared by another are the same
    /// value under the same digests, and every `integrity_is_valid` variant
    /// validates one identity scheme rather than two.
    pub fn prepare(
        caller_runtime_id: &str,
        expires_at_unix_ms: u64,
        request: InferenceRequest,
    ) -> Result<PreparedInference, InferenceFault> {
        let request_bytes =
            serde_json::to_vec(&request)
                .map_err(|_| InferenceFault::new("an inference request could not be serialized"))?;
        let purpose = request.purpose;
        let invocation = TransportInvocation::new(
            caller_runtime_id,
            expires_at_unix_ms,
            Sha256::digest(request_bytes).into(),
            request.provider,
        )
        .map_err(|_| InferenceFault::new("an inference invocation could not be built"))?;
        Ok(PreparedInference {
            purpose,
            invocation,
        })
    }
}

/// Production lowering to claude-connector over the model-connector v4
/// contract. The port is one shot: it makes no retry, fallback model or output
/// repair. Whether a fault may be tried again is the fault's own disposition,
/// derived here from the typed refusal or failure kind and never from a
/// transport string; the owning flow decides when, and a run's token cap bounds
/// it. This is the only code that reads the connector key or speaks to the
/// connector.
#[derive(Clone)]
struct ConnectorInferencePort {
    client: ConnectorClient,
    caller_runtime_id: String,
}

impl ConnectorInferencePort {
    fn new(
        endpoint: SocketAddr,
        connection_key: String,
        caller_runtime_id: impl Into<String>,
    ) -> Result<Self, InferenceFault> {
        let caller_runtime_id = caller_runtime_id.into();
        if caller_runtime_id.trim().is_empty() || caller_runtime_id.trim() != caller_runtime_id {
            return Err(InferenceFault::new(
                "the connector caller runtime must be one exact nonempty identity",
            ));
        }
        let client = ConnectorClient::new(
            endpoint,
            connection_key,
            MAX_CONNECTOR_FRAME_BYTES,
            Some(RESPONSE_TIMEOUT),
        )
        .map_err(|_| InferenceFault::new("the connector client could not be built"))?;
        Ok(Self {
            client,
            caller_runtime_id,
        })
    }

    fn from_secret_file(
        endpoint: SocketAddr,
        path: impl AsRef<Path>,
        caller_runtime_id: impl Into<String>,
    ) -> Result<Self, InferenceFault> {
        let bytes = Zeroizing::new(
            std::fs::read(path.as_ref())
                .map_err(|_| InferenceFault::new("the connector key file could not be read"))?,
        );
        let raw = std::str::from_utf8(bytes.as_slice())
            .map_err(|_| InferenceFault::new("the connector key file is not UTF-8"))?;
        let key = raw.trim_end_matches(['\r', '\n']);
        if key.is_empty() || key.len() != raw.trim().len() {
            return Err(InferenceFault::new(
                "the connector key file is empty or has surrounding whitespace",
            ));
        }
        Self::new(endpoint, key.to_owned(), caller_runtime_id)
    }

    fn execute(&self, request: PreparedInference) -> Result<InferenceOutput, InferenceFault> {
        if request.invocation.caller_runtime_id != self.caller_runtime_id {
            return Err(InferenceFault::integrity_violation(
                "persisted inference caller does not match the configured runtime identity",
            ));
        }
        let invocation = renewed_invocation(request.invocation, unix_ms()?)?;
        lift_result(self.client.execute(&invocation).map_err(client_fault)?)
    }
}

/// How close to its expiry an invocation is renewed rather than sent.
const RENEWAL_MARGIN: Duration = Duration::from_secs(30);

/// The invocation this port sends. A prepared invocation is valid for
/// `REQUEST_EXPIRY`, but a generation may take `RESPONSE_TIMEOUT` and a flow
/// resumes its persisted invocation whenever it is next ticked, so a retry
/// after a timeout would otherwise meet `Expired`, which is terminal. The
/// connector checks expiry before it looks a request up and binds a request id
/// to the exact invocation bytes, expiry included, so an expired invocation can
/// no longer reach its own replay record: renewing it is a new request under a
/// new id and a new expiry, and loses nothing. The persisted invocation is
/// never rewritten, so the owners' identity checks still hold, and an
/// invocation that is still live is sent as it is and replays by its own id.
fn renewed_invocation(
    invocation: TransportInvocation,
    now_unix_ms: u64,
) -> Result<TransportInvocation, InferenceFault> {
    let margin = RENEWAL_MARGIN.as_millis() as u64;
    if invocation.expires_at_unix_ms > now_unix_ms.saturating_add(margin) {
        return Ok(invocation);
    }
    let mut request = invocation.request;
    request.request_id = format!("{}-renewed-{now_unix_ms}", request.request_id);
    TransportInvocation::new(
        invocation.caller_runtime_id,
        now_unix_ms.saturating_add(REQUEST_EXPIRY.as_millis() as u64),
        invocation.native_request_sha256,
        request,
    )
    .map_err(|_| InferenceFault::new("an expired inference invocation could not be renewed"))
}

/// What a connector result becomes: events and reported usage, or the typed
/// fault its refusal or failure kind names.
fn lift_result(result: TransportResult) -> Result<InferenceOutput, InferenceFault> {
    let (events, receipt) = match result.disposition {
        TransportDisposition::Refused(reason) => return Err(refusal_fault(reason)),
        TransportDisposition::Transported { events, receipt } => (events, receipt),
    };
    let usage = match &receipt.outcome {
        TransportOutcome::Completed { usage, .. } => TokenUsage {
            // The whole prompt, cache traffic included, as `TokenUsage`
            // defines it; the provider counts cache reads and writes apart
            // from plain input.
            prompt: usage
                .input_tokens
                .saturating_add(usage.cache_read_tokens)
                .saturating_add(usage.cache_write_tokens),
            completion: usage.output_tokens,
            cached_prompt: Some(usage.cache_read_tokens),
        },
        TransportOutcome::Failed { kind, message, .. } => {
            // The provider's own words go to the operator log, never into
            // the fault: a fault's detail is fixed text.
            tracing::warn!(kind = ?kind, message = %message, "the connector reported a failed outcome");
            return Err(failure_fault(*kind));
        }
    };
    // A reasoning block is opaque and Ghostlight replays no provider
    // state, so only text and tool calls become events.
    let events = events
        .into_iter()
        .filter_map(|event| match event.payload {
            TransportEventPayload::TextDelta { text } => Some(InferenceEvent::Text(text)),
            TransportEventPayload::ToolCall {
                call_id,
                name,
                arguments,
            } => Some(InferenceEvent::ToolCall {
                call_id,
                name,
                arguments,
            }),
            TransportEventPayload::ReasoningState { .. } => None,
        })
        .collect();
    let receipt_bytes = rmp_serde::to_vec_named(&receipt)
        .map_err(|_| InferenceFault::new("the connector receipt could not be encoded"))?;
    Ok(InferenceOutput {
        events,
        receipt_digest: format!("sha256:{:x}", Sha256::digest(&receipt_bytes)),
        usage: Some(usage),
    })
}

/// A client-side failure. A connection that closed, reset, timed out or never
/// opened is retryable: a connector replays a completed request by its id, so
/// asking again cannot double-spend. Everything else means the exchange itself
/// is wrong.
fn client_fault(error: ConnectorClientError) -> InferenceFault {
    use std::io::ErrorKind;
    match error {
        ConnectorClientError::Connection(io) => match io.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => {
                InferenceFault::retryable("the connector did not answer in time")
                    .classed(InferenceFaultClass::Timeout)
            }
            ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe => {
                InferenceFault::retryable("the connector closed the connection before a reply")
                    .classed(InferenceFaultClass::NoResponse)
            }
            _ => InferenceFault::retryable("the connector connection failed")
                .classed(InferenceFaultClass::Connect),
        },
        ConnectorClientError::InvalidConfig
        | ConnectorClientError::FrameSize
        | ConnectorClientError::RequestIdTooLong
        | ConnectorClientError::Transport(_) => {
            InferenceFault::integrity_violation("the connector transport failed")
        }
    }
}

/// One fault class per refusal the connector can name. Capacity and in-flight
/// are the connector asking to be tried later. The identity, digest, replay
/// and framing refusals mean the exchange is not what it claims. A model, size
/// or provider refusal is final for this request and stays visible: it is
/// recoverable by an operator, never retried, and not an integrity breach.
fn refusal_fault(reason: Refusal) -> InferenceFault {
    match reason {
        Refusal::InFlight => InferenceFault::retryable("the connector refused the request: in flight"),
        Refusal::Capacity => InferenceFault::retryable("the connector refused the request: at capacity"),
        Refusal::Expired => InferenceFault::new("the connector refused the request: expired"),
        Refusal::Indeterminate => InferenceFault::new("the connector refused the request: indeterminate"),
        Refusal::IdentitySubstitution => InferenceFault::integrity_violation(
            "the connector refused the request: identity substitution",
        ),
        Refusal::ProviderDigestSubstitution => InferenceFault::integrity_violation(
            "the connector refused the request: provider digest substitution",
        ),
        Refusal::ReplayConflict => InferenceFault::integrity_violation(
            "the connector refused the request: replay conflict",
        ),
        Refusal::Malformed => {
            InferenceFault::integrity_violation("the connector refused the request: malformed")
        }
        Refusal::ForeignReasoningState => InferenceFault::integrity_violation(
            "the connector refused the request: foreign reasoning state",
        )
        .classed(InferenceFaultClass::ForeignReasoningState),
        Refusal::ModelNotAllowed => {
            InferenceFault::new("the connector does not allow the requested model")
                .classed(InferenceFaultClass::ModelNotAllowed)
        }
        Refusal::OutputBound => {
            InferenceFault::new("the requested output exceeds the connector's bound")
                .classed(InferenceFaultClass::OutputBound)
        }
        Refusal::PayloadBound => {
            InferenceFault::new("the request exceeds the connector's payload bound")
                .classed(InferenceFaultClass::PayloadBound)
        }
        Refusal::ProviderRejected => {
            InferenceFault::new("the provider is refusing requests right now")
                .classed(InferenceFaultClass::ProviderRejected)
        }
    }
}

/// A provider failure outcome by its typed kind. Rate limits, an unavailable
/// provider and a provider timeout clear with time and are retryable. An
/// invalid request, a failed credential or a provider fault will answer the
/// same way again, so they are terminal.
fn failure_fault(kind: FailureKind) -> InferenceFault {
    match kind {
        FailureKind::RateLimited => InferenceFault::retryable("the provider rate-limited the request")
            .classed(InferenceFaultClass::RateLimited),
        FailureKind::Unavailable => InferenceFault::retryable("the provider is unavailable")
            .classed(InferenceFaultClass::Unavailable),
        FailureKind::Timeout => InferenceFault::retryable("the provider timed out")
            .classed(InferenceFaultClass::Timeout),
        FailureKind::InvalidRequest => InferenceFault::new("the provider rejected the request as invalid")
            .classed(InferenceFaultClass::InvalidRequest),
        FailureKind::Authentication => InferenceFault::new("the provider rejected the connector's credential")
            .classed(InferenceFaultClass::Authentication),
        FailureKind::ResultSize | FailureKind::Provider => {
            InferenceFault::new("the provider reported a failed outcome")
                .classed(InferenceFaultClass::ProviderFailed)
        }
    }
}

#[async_trait]
impl InferencePort for ConnectorInferencePort {
    fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
        PreparedInference::prepare(
            &self.caller_runtime_id,
            unix_ms()?.saturating_add(REQUEST_EXPIRY.as_millis() as u64),
            request,
        )
    }

    async fn infer(&self, request: PreparedInference) -> Result<InferenceOutput, InferenceFault> {
        let port = self.clone();
        tokio::task::spawn_blocking(move || port.execute(request))
            .await
            .map_err(|_| InferenceFault::new("the connector worker task failed"))?
    }
}

pub(super) fn unix_ms() -> Result<u64, InferenceFault> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| InferenceFault::new("the system clock is before the Unix epoch"))?
        .as_millis();
    u64::try_from(millis).map_err(|_| InferenceFault::new("system time exceeds u64 milliseconds"))
}

/// One constituent of a grouped cell, frozen at selection. It carries its own
/// opportunity, so its controller, scope, and authority are exactly what the
/// detail path would have submitted: grouping changes representation, never
/// authority. There is no `controller_mode` beside the opportunity's, because a
/// second copy of a digest-bound value is a value that can disagree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConstituentWork {
    subject: SubjectId,
    opportunity: DecisionOpportunity,
    granted: Vec<AffordanceSnapshot>,
    /// Derived from `(world, cell, subject, tick)`, so a resumed cell re-submits
    /// the same id and the kernel answers from its idempotency ledger.
    command_id: CommandId,
}

/// One cell, one inference, one row. A third variant rather than a widened
/// pair: making the twelve singleton progression comparisons vector-wise for a
/// path that is always length one would buy nothing, and it would put the
/// batched prompt in the same type as the byte-identical singleton one.
///
/// There is no persisted per-constituent outcome. The submission loop is
/// idempotent by construction — every constituent's command id is derived, and
/// `submit_controller_world` probes the kernel's receipt before committing — so
/// a resumed `Submitting` re-runs the loop and the ledger answers with the
/// original receipts. A stored outcome would be a second, weaker record of what
/// the ledger already owns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum GroupedCheckpoint {
    AgentInFlight {
        command_id: CommandId,
        cell: CellId,
        tick: TickIndex,
        agent_prompt: String,
        constituents: Vec<ConstituentWork>,
        completed: Vec<InferenceOutput>,
        invocation: PreparedInference,
    },
    Submitting {
        command_id: CommandId,
        cell: CellId,
        tick: TickIndex,
        agent_prompt: String,
        constituents: Vec<ConstituentWork>,
        completed: Vec<InferenceOutput>,
    },
}

/// One command has one durable tagged cognition checkpoint. Every in-flight
/// variant owns the exact connector invocation before transport; terminal
/// variants retain completed provider outputs so their capture is derived,
/// never separately persisted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "checkpoint", rename_all = "snake_case")]
pub enum ControllerWork {
    Narrative(NarrativeCheckpoint),
    Operational(OperationalCheckpoint),
    /// One coarse cell's cognition. The only durable trace a cover leaves, and
    /// it lives in the controller-work store, whose custody is separate from
    /// world custody: representation is cognition evidence, not world truth.
    Grouped(GroupedCheckpoint),
    /// The authoring lane. One store, one custody probe, one progression check:
    /// forking them would buy nothing and split one authority in three.
    Elaboration(ElaborationCheckpoint),
    /// Draft's authoring lane. A separate variant rather than a reused
    /// `Elaboration` row, because an elaboration session carries a `PatchAnswer`
    /// and a seed answers nothing: sharing the row would mean either widening a
    /// kernel enum read by `require_answer` and `ground_covers`, or a session
    /// whose answer field is never submitted.
    Seed(SeedCheckpoint),
}

/// Which lane a stored checkpoint belongs to. Distinct from `ControllerMode`,
/// which says how a *subject* is controlled: the elaborator is not a subject
/// and has no mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkLane {
    Narrative,
    Operational,
    Grouped,
    Elaboration,
    Seed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum NarrativeCheckpoint {
    Projector {
        command_id: CommandId,
        identity: String,
        typed_view: String,
        /// The world's brief, carried so a resumed stage rebuilds the same
        /// prompt from the row alone.
        guidance: String,
        /// The acting subject's own components at turn time, frozen for the
        /// life of the row exactly as `opportunity` is. Not a cache of the
        /// digest: it is the only copy of a value the digest hashes and
        /// discards, and it is the "before" an interruption is measured
        /// against. Pre-turn variants carry it because progression demands
        /// equality and the value must reach `ReadyToSubmit`; nothing reads it
        /// before submit.
        components: ScopeComponents,
        persona_model: String,
        interpreter_model: String,
        opportunity: DecisionOpportunity,
        granted: Vec<AffordanceSnapshot>,
        invocation: PreparedInference,
    },
    Persona {
        command_id: CommandId,
        identity: String,
        typed_view: String,
        guidance: String,
        components: ScopeComponents,
        interpreter_model: String,
        opportunity: DecisionOpportunity,
        granted: Vec<AffordanceSnapshot>,
        projector_output: InferenceOutput,
        invocation: PreparedInference,
    },
    InterpreterInFlight {
        command_id: CommandId,
        turn: PersonaTurn,
        interpreter_prompt: String,
        components: ScopeComponents,
        /// `Some` exactly when this row's turn was re-lowered, and then equal to
        /// the turn's `interrupted_from`: the two records of the same fact may
        /// not disagree.
        interruption: Option<Interruption>,
        opportunity: DecisionOpportunity,
        granted: Vec<AffordanceSnapshot>,
        completed: Vec<InferenceOutput>,
        invocation: PreparedInference,
    },
    ReadyToSubmit {
        command_id: CommandId,
        turn: PersonaTurn,
        interpreter_prompt: String,
        components: ScopeComponents,
        interruption: Option<Interruption>,
        opportunity: DecisionOpportunity,
        granted: Vec<AffordanceSnapshot>,
        completed: Vec<InferenceOutput>,
    },
    NoProposal {
        command_id: CommandId,
        turn: PersonaTurn,
        interpreter_prompt: String,
        components: ScopeComponents,
        interruption: Option<Interruption>,
        opportunity: DecisionOpportunity,
        completed: Vec<InferenceOutput>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum OperationalCheckpoint {
    AgentInFlight {
        command_id: CommandId,
        agent_prompt: String,
        opportunity: DecisionOpportunity,
        granted: Vec<AffordanceSnapshot>,
        completed: Vec<InferenceOutput>,
        invocation: PreparedInference,
    },
    ReadyToSubmit {
        command_id: CommandId,
        agent_prompt: String,
        opportunity: DecisionOpportunity,
        granted: Vec<AffordanceSnapshot>,
        completed: Vec<InferenceOutput>,
    },
    NoProposal {
        command_id: CommandId,
        agent_prompt: String,
        opportunity: DecisionOpportunity,
        completed: Vec<InferenceOutput>,
    },
}

impl ControllerWork {
    pub(super) fn command_id(&self) -> CommandId {
        match self {
            Self::Narrative(checkpoint) => checkpoint.command_id(),
            Self::Operational(checkpoint) => checkpoint.command_id(),
            Self::Grouped(checkpoint) => checkpoint.command_id(),
            Self::Elaboration(checkpoint) => checkpoint.command_id(),
            Self::Seed(checkpoint) => checkpoint.command_id(),
        }
    }

    fn lane(&self) -> WorkLane {
        match self {
            Self::Narrative(_) => WorkLane::Narrative,
            Self::Operational(_) => WorkLane::Operational,
            Self::Grouped(_) => WorkLane::Grouped,
            Self::Elaboration(_) => WorkLane::Elaboration,
            Self::Seed(_) => WorkLane::Seed,
        }
    }

    /// How the subjects in this row were represented. Derived from the row's
    /// own shape rather than stored beside it: a persisted copy would be a
    /// second spelling of `constituents.len()` that could disagree with it.
    #[cfg_attr(not(test), expect(dead_code, reason = "read by the resolution test"))]
    fn resolution(&self) -> Resolution {
        match self {
            Self::Narrative(_) | Self::Operational(_) | Self::Elaboration(_) | Self::Seed(_) => {
                Resolution::Detail
            }
            Self::Grouped(checkpoint) => Resolution::Coarse {
                constituents: checkpoint.constituents().len(),
            },
        }
    }

    fn is_initial(&self) -> bool {
        match self {
            Self::Narrative(NarrativeCheckpoint::Projector { .. }) => true,
            Self::Operational(OperationalCheckpoint::AgentInFlight { completed, .. })
            | Self::Grouped(GroupedCheckpoint::AgentInFlight { completed, .. }) => {
                completed.is_empty()
            }
            Self::Elaboration(ElaborationCheckpoint::ElaboratorInFlight {
                completed,
                refusals,
                ..
            }) => completed.is_empty() && refusals.is_empty(),
            Self::Seed(checkpoint) => checkpoint.is_initial(),
            _ => false,
        }
    }

    fn integrity_is_valid(&self) -> bool {
        match self {
            Self::Narrative(checkpoint) => checkpoint.integrity_is_valid(),
            Self::Operational(checkpoint) => checkpoint.integrity_is_valid(),
            Self::Grouped(checkpoint) => checkpoint.integrity_is_valid(),
            Self::Elaboration(checkpoint) => checkpoint.integrity_is_valid(),
            Self::Seed(checkpoint) => checkpoint.integrity_is_valid(),
        }
    }
}

impl NarrativeCheckpoint {
    fn command_id(&self) -> CommandId {
        match self {
            Self::Projector { command_id, .. }
            | Self::Persona { command_id, .. }
            | Self::InterpreterInFlight { command_id, .. }
            | Self::ReadyToSubmit { command_id, .. }
            | Self::NoProposal { command_id, .. } => *command_id,
        }
    }

    fn opportunity(&self) -> &DecisionOpportunity {
        match self {
            Self::Projector { opportunity, .. }
            | Self::Persona { opportunity, .. }
            | Self::InterpreterInFlight { opportunity, .. }
            | Self::ReadyToSubmit { opportunity, .. }
            | Self::NoProposal { opportunity, .. } => opportunity,
        }
    }

    fn persona_prose(&self) -> Option<&str> {
        match self {
            Self::InterpreterInFlight { turn, .. }
            | Self::ReadyToSubmit { turn, .. }
            | Self::NoProposal { turn, .. } => Some(turn.source_prose()),
            Self::Projector { .. } | Self::Persona { .. } => None,
        }
    }

    fn integrity_is_valid(&self) -> bool {
        match self {
            Self::Projector {
                command_id,
                identity,
                typed_view,
                guidance: _,
                components: _,
                persona_model,
                interpreter_model,
                opportunity,
                granted,
                invocation,
            } => {
                base_checkpoint_is_valid(
                    identity,
                    typed_view,
                    opportunity,
                    granted,
                    ControllerMode::NarrativePersona,
                ) && canonical_model(persona_model)
                    && canonical_model(interpreter_model)
                    && exact_request_identity(
                        invocation,
                        *command_id,
                        InferencePurpose::Projector,
                        0,
                    )
                    && prose_request_shape_is_valid(invocation)
            }
            Self::Persona {
                command_id,
                identity,
                typed_view,
                guidance,
                components: _,
                interpreter_model,
                opportunity,
                granted,
                projector_output,
                invocation,
            } => {
                let Ok((lived_stream, _)) = projector_output
                    .clone()
                    .prose_only(InferencePurpose::Projector)
                else {
                    return false;
                };
                base_checkpoint_is_valid(
                    identity,
                    typed_view,
                    opportunity,
                    granted,
                    ControllerMode::NarrativePersona,
                ) && canonical_model(interpreter_model)
                    && canonical_model(&invocation.invocation.request.model)
                    // PA.f46: the same builder `build_persona_invocation`
                    // prepares a live request with, not a second copy of the
                    // prompt construction.
                    && persona_inference_request(
                        *command_id,
                        &invocation.invocation.request.model,
                        identity,
                        &lived_stream,
                        guidance,
                    )
                    .is_ok_and(|expected| {
                        prepared_matches_request(invocation, &expected, *command_id, 0)
                    })
                    && persona_request_shape_is_valid(invocation)
            }
            Self::InterpreterInFlight {
                command_id,
                turn,
                interpreter_prompt,
                interruption,
                opportunity,
                granted,
                completed,
                invocation,
                ..
            } => {
                let round = interpreter_round(interruption, completed);
                turn_matches_opportunity(turn, opportunity)
                    && interruption_matches_turn(interruption, turn)
                    && opportunity.controller_mode == ControllerMode::NarrativePersona
                    && granted_matches_opportunity(granted, opportunity)
                    && !interpreter_prompt.is_empty()
                    && canonical_model(&invocation.invocation.request.model)
                    && match evaluate_interpreter_loop(turn, interpreter_prompt, completed) {
                        Ok(InterpreterLoopEvaluation::Continue { conversation }) => {
                            interpreter_request(
                                *command_id,
                                round,
                                &invocation.invocation.request.model,
                                conversation,
                            )
                            .is_ok_and(|expected| {
                                prepared_matches_request(invocation, &expected, *command_id, round)
                            })
                        }
                        Ok(InterpreterLoopEvaluation::Complete { .. }) | Err(_) => false,
                    }
            }
            Self::ReadyToSubmit {
                turn,
                interpreter_prompt,
                interruption,
                opportunity,
                granted,
                completed,
                ..
            } => {
                turn_matches_opportunity(turn, opportunity)
                    && interruption_matches_turn(interruption, turn)
                    && opportunity.controller_mode == ControllerMode::NarrativePersona
                    && granted_matches_opportunity(granted, opportunity)
                    && derive_narrative_capture(turn, interpreter_prompt, completed)
                        .is_ok_and(|capture| capture.addresses())
            }
            Self::NoProposal {
                turn,
                interpreter_prompt,
                interruption,
                opportunity,
                completed,
                ..
            } => {
                turn_matches_opportunity(turn, opportunity)
                    && interruption_matches_turn(interruption, turn)
                    && opportunity.controller_mode == ControllerMode::NarrativePersona
                    && derive_narrative_capture(turn, interpreter_prompt, completed)
                        .is_ok_and(|capture| !capture.addresses())
            }
        }
    }
}

impl OperationalCheckpoint {
    fn command_id(&self) -> CommandId {
        match self {
            Self::AgentInFlight { command_id, .. }
            | Self::ReadyToSubmit { command_id, .. }
            | Self::NoProposal { command_id, .. } => *command_id,
        }
    }

    fn opportunity(&self) -> &DecisionOpportunity {
        match self {
            Self::AgentInFlight { opportunity, .. }
            | Self::ReadyToSubmit { opportunity, .. }
            | Self::NoProposal { opportunity, .. } => opportunity,
        }
    }

    fn integrity_is_valid(&self) -> bool {
        match self {
            Self::AgentInFlight {
                command_id,
                agent_prompt,
                opportunity,
                granted,
                completed,
                invocation,
            } => {
                opportunity.controller_mode == ControllerMode::OperationalAgent
                    && granted_matches_opportunity(granted, opportunity)
                    && !agent_prompt.is_empty()
                    && canonical_model(&invocation.invocation.request.model)
                    && match evaluate_operational_loop(agent_prompt, granted, completed) {
                        Ok(OperationalLoopEvaluation::Continue { conversation }) => {
                            operational_request(
                                *command_id,
                                completed.len(),
                                &invocation.invocation.request.model,
                                granted,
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
                        Ok(OperationalLoopEvaluation::Complete { .. }) | Err(_) => false,
                    }
            }
            Self::ReadyToSubmit {
                agent_prompt,
                opportunity,
                granted,
                completed,
                ..
            } => {
                opportunity.controller_mode == ControllerMode::OperationalAgent
                    && granted_matches_opportunity(granted, opportunity)
                    && derive_operational_capture(agent_prompt, granted, completed)
                        .is_ok_and(|capture| capture.proposal.is_some())
            }
            Self::NoProposal {
                agent_prompt,
                opportunity,
                completed,
                ..
            } => {
                opportunity.controller_mode == ControllerMode::OperationalAgent
                    && derive_operational_capture(agent_prompt, &[], completed)
                        .is_ok_and(|capture| capture.proposal.is_none())
            }
        }
    }
}

impl GroupedCheckpoint {
    fn command_id(&self) -> CommandId {
        match self {
            Self::AgentInFlight { command_id, .. } | Self::Submitting { command_id, .. } => {
                *command_id
            }
        }
    }

    fn cell(&self) -> CellId {
        match self {
            Self::AgentInFlight { cell, .. } | Self::Submitting { cell, .. } => *cell,
        }
    }

    fn constituents(&self) -> &[ConstituentWork] {
        match self {
            Self::AgentInFlight { constituents, .. } | Self::Submitting { constituents, .. } => {
                constituents
            }
        }
    }

    fn integrity_is_valid(&self) -> bool {
        let (agent_prompt, constituents, completed) = match self {
            Self::AgentInFlight {
                agent_prompt,
                constituents,
                completed,
                ..
            }
            | Self::Submitting {
                agent_prompt,
                constituents,
                completed,
                ..
            } => (agent_prompt, constituents, completed),
        };
        if !cell_constituents_are_valid(constituents) || agent_prompt.is_empty() {
            return false;
        }
        match self {
            Self::AgentInFlight {
                command_id,
                invocation,
                ..
            } => {
                canonical_model(&invocation.invocation.request.model)
                    && match evaluate_grouped_loop(agent_prompt, constituents, completed) {
                        Ok(GroupedLoopEvaluation::Continue { conversation }) => grouped_request(
                            *command_id,
                            completed.len(),
                            &invocation.invocation.request.model,
                            constituents,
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
                        Ok(GroupedLoopEvaluation::Complete { .. }) | Err(_) => false,
                    }
            }
            Self::Submitting { .. } => {
                derive_grouped_capture(agent_prompt, constituents, completed).is_ok()
            }
        }
    }
}

/// A cell's constituents are ascending, distinct, non-empty, each holding
/// exactly what its own opportunity grants, and each an inference rather than a
/// human turn. A duplicate subject would make one handle able to submit twice.
fn cell_constituents_are_valid(constituents: &[ConstituentWork]) -> bool {
    !constituents.is_empty()
        && constituents
            .windows(2)
            .all(|pair| pair[0].subject < pair[1].subject)
        && constituents.iter().all(|entry| {
            entry.subject == entry.opportunity.scope.subject_id
                && entry.opportunity.controller_mode != ControllerMode::Human
                && granted_matches_opportunity(&entry.granted, &entry.opportunity)
        })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NarrativeCapture {
    /// The spoken words as the verbatim spans that carry them, in prose
    /// order. An utterance split by narration ("So," I say, "does it open")
    /// is several spans and one statement.
    pub speech: Vec<SourceRange>,
    /// The visible acts, bound the same way, in prose order; one display.
    pub display: Vec<SourceRange>,
    pub gaps: Vec<TranslationGapSummary>,
    pub finalization: InterpretationFinalization,
    pub inference_receipts: Vec<String>,
}

impl NarrativeCapture {
    /// Whether the turn addressed the room at all: spoke, displayed, or both.
    pub(crate) fn addresses(&self) -> bool {
        !self.speech.is_empty() || !self.display.is_empty()
    }

    /// The statement one kind's spans make: each span read verbatim from the
    /// prose, joined by one space, in prose order. `None` when no span.
    fn joined(&self, prose: &str, spans: &[SourceRange]) -> Result<Option<String>, ControllerError> {
        if spans.is_empty() {
            return Ok(None);
        }
        spans
            .iter()
            .map(|span| {
                prose.get(span.start_byte..span.end_byte).ok_or_else(|| {
                    ControllerError::Serialization("Persona proposal span is not exact".into())
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|words| Some(words.join(" ")))
    }

    /// The utterance the spans make, if any.
    pub(crate) fn utterance(&self, prose: &str) -> Result<Option<String>, ControllerError> {
        self.joined(prose, &self.speech)
    }

    /// The visible act the spans make, if any.
    pub(crate) fn visible_act(&self, prose: &str) -> Result<Option<String>, ControllerError> {
        self.joined(prose, &self.display)
    }
}

/// One thing said or shown to this subject after its turn was formed. Speech
/// and display are the only interruptions a subject may perceive as having an
/// author, and only through a `Told { by }` or `Seen { by }` row for a fact
/// `fan_out` actually gave it. The label is resolved here because the snapshot
/// that resolves it is gone by the time the row is re-read, and it is resolved
/// by `perceived_from` and nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Overheard {
    pub(crate) from: Perceived,
    pub(crate) statement: Statement,
    pub(crate) confidence: Confidence,
}

/// How a subject came by one row of its own knowledge, as it perceives it:
/// told by a labelled speaker, seen done by a labelled actor, or simply held.
/// `Known` is a fact this subject holds without a telling or a showing; it
/// knows the thing, not the act.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Perceived {
    Said { by: String },
    Seen { by: String },
    Known,
}

/// What the runner showed the Interpreter when it re-lowered, and the
/// conversation it replaced. Persisted so a resumed row rebuilds the same
/// request byte for byte without a snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interruption {
    /// The subject's own components at re-lowering. The "after"; the
    /// checkpoint's `components` is the "before".
    pub(crate) components: ScopeComponents,
    /// Rows whose `minted_at` is later than the turn's bound revision, in the
    /// snapshot's order.
    pub(crate) overheard: Vec<Overheard>,
    /// The first lowering's evidence. Nothing is discarded merely because the
    /// world moved elsewhere; it also fixes the round index so the second
    /// conversation cannot collide with the first on `conversation_id`.
    pub(crate) discarded: Vec<InferenceOutput>,
}

/// The one owner of the interpreter round index. A re-lowering continues the
/// row's numbering rather than restarting it, so two conversations under one
/// command id can never share a `conversation_id`.
fn interpreter_round(interruption: &Option<Interruption>, completed: &[InferenceOutput]) -> usize {
    interruption
        .as_ref()
        .map_or(0, |interruption| interruption.discarded.len())
        + completed.len()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRange {
    pub start_byte: usize,
    pub end_byte: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranslationGapSummary {
    pub kind: TranslationGapKind,
    pub source: SourceRange,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationalCapture {
    pub proposal: Option<DecisionInvocation>,
    pub needs: Vec<ControllerNeed>,
    pub inference_receipts: Vec<String>,
}

/// The `InferencePort::prepare` call, wrapped once. `ControllerRunner` and
/// `PersonaLane` both open one `Arc<dyn InferencePort>` and both call this
/// rather than repeating the error mapping (PA.f46).
fn prepare_inference(
    inference: &Arc<dyn InferencePort>,
    request: InferenceRequest,
) -> Result<PreparedInference, ControllerError> {
    let purpose = request.purpose;
    inference
        .prepare(request)
        .map_err(|source| ControllerError::Inference { purpose, source })
}

/// The `InferencePort::infer` call, wrapped once. Same reason as
/// `prepare_inference` (PA.f46).
async fn run_inference(
    inference: &Arc<dyn InferencePort>,
    request: PreparedInference,
) -> Result<InferenceOutput, ControllerError> {
    let purpose = request.purpose;
    inference
        .infer(request)
        .await
        .map_err(|source| ControllerError::Inference { purpose, source })
}

/// The snapshot half of selection, shared by `ControllerRunner::select` and
/// `PersonaLane::select` (PA.f46). They part ways over what each does with
/// `exact_opportunity` against the snapshot returned: `ControllerRunner`
/// binds one run's own copy (`select_one`) so it can persist and resubmit it
/// unchanged; `PersonaLane` holds no persisted run to preserve and instead
/// refuses a caller's opportunity that does not match the kernel's own
/// exactly (PA.f41).
async fn snapshot_for_selection(
    mailbox: &ControllerPort,
) -> Result<WorldSnapshot, ControllerError> {
    mailbox.snapshot().await.map_err(ControllerError::Snapshot)
}

/// The one place a `PersonaTurn` is built from a bound opportunity and a pair
/// of inference receipts (PA.f46). `ControllerRunner::run_persona` and
/// `PersonaLane::turn` both call it: a freshly recorded turn always binds the
/// exact opportunity it ran under and carries no `interrupted_from` — only
/// `interrupted` renews a binding after a scope moves between the turn and
/// its commit, and that renewal builds its own `PersonaTurnBinding` because it
/// carries a real prior binding and a fresh opportunity, not this pair.
fn record_persona_turn(
    opportunity: &DecisionOpportunity,
    projector_receipt_digest: String,
    persona_inference_receipt_digest: String,
    prose: String,
) -> Result<PersonaTurn, ControllerError> {
    Ok(PersonaTurn::record(
        PersonaTurnBinding {
            world_id: encoded_id(&opportunity.world_id)?,
            controller_id: encoded_id(&opportunity.controller_id)?,
            opportunity_digest: opportunity.digest()?,
            world_revision: opportunity.revision,
            scope_digest: opportunity.scope_digest.as_str().to_owned(),
            projector_receipt_digest,
            persona_inference_receipt_digest,
            interrupted_from: None,
        },
        prose,
    ))
}

/// A narrative turn the world overtook, for a driver test that has no
/// narrative subject to run one: the same value `interrupted` builds, bound to
/// the opportunity it is given.
#[cfg(test)]
pub(crate) fn overtaken_narrative_run(opportunity: &DecisionOpportunity) -> NarrativeRun {
    let turn = record_persona_turn(
        opportunity,
        "projector".into(),
        "persona".into(),
        "Prose.".into(),
    )
    .expect("a fixture opportunity encodes");
    NarrativeRun::Interrupted(NarrativeInterruption {
        subject: opportunity.scope.subject_id,
        bound_scope_digest: opportunity.scope_digest.as_str().to_owned(),
        fresh_scope_digest: None,
        gap: TranslationGapSummary {
            kind: TranslationGapKind::Unresolved,
            source: SourceRange {
                start_byte: 0,
                end_byte: 6,
            },
            detail: OVERTAKEN_DETAIL.into(),
        },
        turn,
    })
}

/// One opportunity's selection against one snapshot.
///
/// The expected controller mode is read from the opportunity rather than
/// supplied by the caller. Representation and controller mode used to be the
/// same value here, which made a coarsely represented `NarrativePersona`
/// unrepresentable; the lane gate that still matters — whether this turn may
/// enter the Persona membrane — lives at the lane's own entry, where entering
/// the membrane is decided.
fn select_one(
    snapshot: &WorldSnapshot,
    exact_opportunity: &DecisionOpportunity,
) -> Result<SelectedDecision, ControllerError> {
    let selected = select_scope(snapshot, exact_opportunity, true)?;
    Ok(SelectedDecision {
        // The run's own bound value, not the fresh snapshot's: one run binds
        // one opportunity, persists it, and submits it unchanged.
        opportunity: exact_opportunity.clone(),
        ..selected
    })
}

/// What replaced the scope this run bound. Same subject, same controller, same
/// single-match requirement, same grant intersection — only the digest clause
/// differs, so an interruption can never be selected under looser rules than a
/// turn. The returned opportunity and granted set are the *fresh* ones.
fn select_fresh(
    snapshot: &WorldSnapshot,
    exact_opportunity: &DecisionOpportunity,
) -> Result<SelectedDecision, ControllerError> {
    select_scope(snapshot, exact_opportunity, false)
}

/// The shared matcher. `require_digest` is the only difference between binding a
/// run and finding what replaced it.
fn select_scope(
    snapshot: &WorldSnapshot,
    exact_opportunity: &DecisionOpportunity,
    require_digest: bool,
) -> Result<SelectedDecision, ControllerError> {
    let expected = exact_opportunity.controller_mode;
    let subject_id = exact_opportunity.scope.subject_id;
    let Some(subject) = snapshot
        .subjects
        .iter()
        .find(|subject| subject.id == subject_id)
        .cloned()
    else {
        return Err(ControllerError::NoOpportunity { expected });
    };
    // Fail closed on a subject with no controller: a mirror has neither a mode
    // nor a controller id, so neither comparison can accidentally hold.
    if subject.controller_mode != Some(expected) {
        return Err(ControllerError::NoOpportunity { expected });
    }
    if Some(exact_opportunity.controller_id) != subject.controller_id {
        return Err(ControllerError::OpportunityMismatch);
    }
    let matches = snapshot
        .opportunities
        .iter()
        .filter(|opportunity| {
            opportunity.scope == exact_opportunity.scope
                && (!require_digest || opportunity.scope_digest == exact_opportunity.scope_digest)
        })
        .cloned()
        .collect::<Vec<_>>();
    let [opportunity] = matches.as_slice() else {
        return if !matches.is_empty() {
            Err(ControllerError::AmbiguousOpportunity)
        } else if require_digest
            && snapshot
                .opportunities
                .iter()
                .filter(|opportunity| opportunity.scope == exact_opportunity.scope)
                .count()
                == 1
        {
            // The scope is still offered, at a digest the bound run did not see.
            Err(ControllerError::ScopeMoved)
        } else {
            Err(ControllerError::NoOpportunity { expected })
        };
    };
    let granted: Vec<AffordanceSnapshot> = snapshot
        .affordances
        .iter()
        .filter(|entry| {
            subject.affordances.contains(&entry.id)
                && opportunity.affordance_ids.contains(&entry.id)
        })
        .cloned()
        .collect();
    if granted.is_empty() {
        return Err(ControllerError::NoGrantedAffordance);
    }
    Ok(SelectedDecision {
        snapshot: snapshot.clone(),
        subject,
        opportunity: opportunity.clone(),
        granted,
    })
}

fn base_checkpoint_is_valid(
    identity: &str,
    typed_view: &str,
    opportunity: &DecisionOpportunity,
    granted: &[AffordanceSnapshot],
    mode: ControllerMode,
) -> bool {
    !identity.is_empty()
        && identity.trim() == identity
        && !typed_view.is_empty()
        && opportunity.controller_mode == mode
        && granted_matches_opportunity(granted, opportunity)
}

/// A resumed run rebuilds byte-identical tool schemas only if it still holds the
/// same entries the opportunity grants.
fn granted_matches_opportunity(
    granted: &[AffordanceSnapshot],
    opportunity: &DecisionOpportunity,
) -> bool {
    !granted.is_empty()
        && granted
            .iter()
            .all(|entry| opportunity.affordance_ids.contains(&entry.id))
}

/// The row and the turn are two records of one fact — that this prose was
/// lowered a second time — and they may not disagree.
fn interruption_matches_turn(interruption: &Option<Interruption>, turn: &PersonaTurn) -> bool {
    interruption.is_some() == turn.binding().interrupted_from.is_some()
}

fn turn_matches_opportunity(turn: &PersonaTurn, opportunity: &DecisionOpportunity) -> bool {
    turn.receipt_is_valid()
        && encoded_id(&opportunity.world_id)
            .is_ok_and(|world_id| world_id == turn.binding().world_id)
        && encoded_id(&opportunity.controller_id)
            .is_ok_and(|controller_id| controller_id == turn.binding().controller_id)
        && opportunity
            .digest()
            .is_ok_and(|digest| digest == turn.binding().opportunity_digest)
        && opportunity.revision == turn.binding().world_revision
        && opportunity.scope_digest.as_str() == turn.binding().scope_digest
}

/// Two opportunity values that name the same decision: the same world and the
/// same decision scope. This is the one owner of which decision a persisted
/// row answers, for both lanes. The caller's opportunity only names the
/// decision; it never decides staleness. The world does: the operational lane
/// checks `ensure_scope_unchanged` before each round, and the narrative lane
/// runs to the kernel's `ScopeChanged` at submit, where `interrupted`
/// re-lowers the same prose once.
fn same_decision(left: &DecisionOpportunity, right: &DecisionOpportunity) -> bool {
    left.world_id == right.world_id && left.scope == right.scope
}

fn derive_narrative_capture(
    turn: &PersonaTurn,
    interpreter_prompt: &str,
    completed: &[InferenceOutput],
) -> Result<NarrativeCapture, ControllerError> {
    match evaluate_interpreter_loop(turn, interpreter_prompt, completed)? {
        InterpreterLoopEvaluation::Complete { capture } => Ok(capture),
        InterpreterLoopEvaluation::Continue { .. } => Err(ControllerError::Serialization(
            "terminal Interpreter checkpoint has unfinished evidence".into(),
        )),
    }
}

fn derive_operational_capture(
    agent_prompt: &str,
    granted: &[AffordanceSnapshot],
    completed: &[InferenceOutput],
) -> Result<OperationalCapture, ControllerError> {
    match evaluate_operational_loop(agent_prompt, granted, completed)? {
        OperationalLoopEvaluation::Complete { capture } => Ok(capture),
        OperationalLoopEvaluation::Continue { .. } => Err(ControllerError::Serialization(
            "terminal operational checkpoint has unfinished evidence".into(),
        )),
    }
}

pub(super) fn canonical_model(model: &str) -> bool {
    !model.is_empty() && model.chars().all(|character| !character.is_whitespace())
}

fn exact_request_identity(
    request: &PreparedInference,
    command_id: CommandId,
    purpose: InferencePurpose,
    round: usize,
) -> bool {
    let provider = &request.invocation.request;
    let native = InferenceRequest {
        purpose: request.purpose,
        provider: provider.clone(),
    };
    request.purpose == purpose
        && provider.validate().is_ok()
        && !request.invocation.caller_runtime_id.is_empty()
        && request.invocation.caller_runtime_id.trim() == request.invocation.caller_runtime_id
        && request.invocation.expires_at_unix_ms > 0
        && serde_json::to_vec(&native)
            .ok()
            .map(|bytes| <[u8; 32]>::from(Sha256::digest(bytes)))
            .is_some_and(|digest| digest == request.invocation.native_request_sha256)
        && provider_request_sha256(provider)
            .is_ok_and(|digest| digest == request.invocation.provider_request_sha256)
        && provider_request_id(
            command_id,
            purpose,
            round,
            &provider.instructions,
            &provider.input,
        )
        .is_ok_and(|expected| provider.request_id == expected)
        && conversation_id(command_id, purpose, round)
            .is_ok_and(|expected| provider.conversation_id == expected)
}

pub(super) fn prepared_matches_request(
    prepared: &PreparedInference,
    expected: &InferenceRequest,
    command_id: CommandId,
    round: usize,
) -> bool {
    prepared.invocation.request == expected.provider
        && exact_request_identity(prepared, command_id, expected.purpose, round)
}

fn prose_request_shape_is_valid(request: &PreparedInference) -> bool {
    let provider = &request.invocation.request;
    provider.input.len() == 1
        && matches!(
            provider.input.first(),
            Some(InputItem::UserText { .. })
        )
        && provider.tools.is_empty()
        && provider.tool_choice == ToolChoice::Auto
        && !provider.parallel_tool_calls
        && provider.output_schema_json.is_none()
}

fn persona_request_shape_is_valid(request: &PreparedInference) -> bool {
    prose_request_shape_is_valid(request)
        && request.invocation.request.instructions == PERSONA_PROVIDER_INSTRUCTIONS
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ControllerWorkStoreError {
    #[error("command ID already belongs to the other controller mode")]
    CommandModeConflict,
    #[error("{detail}")]
    Fault { detail: String },
}

impl ControllerWorkStoreError {
    fn new(detail: impl Into<String>) -> Self {
        Self::Fault {
            detail: detail.into(),
        }
    }
}

#[async_trait]
pub trait ControllerWorkStore: Send + Sync {
    async fn lookup(
        &self,
        command_id: CommandId,
    ) -> Result<ControllerWorkLookup, ControllerWorkStoreError>;

    /// Owns the only legal checkpoint transition for any lane.
    async fn persist(
        &self,
        work: &ControllerWork,
    ) -> Result<ControllerWorkWrite, ControllerWorkStoreError>;

    /// Proves custody of the backing path without interpreting ordinary model
    /// or world pending states as store failure.
    async fn custody_probe(&self) -> Result<ControllerWorkCustody, ControllerWorkStoreError>;

    /// Every elaboration session still in flight, with its command id: rows in
    /// `ElaboratorInFlight`, least recently stored first. Never `NoPatch`, and
    /// never `ReadyToSubmit`, which is also the stage a committed session ends
    /// in: a finished deficit row adopted by what it answers would resubmit its
    /// commit forever. The elaboration sweep reads this once, before it draws
    /// anything, so work is rediscovered by what it answers rather than only by
    /// re-deriving its id. No default body: a store that cannot list its
    /// sessions says so at compile time.
    async fn elaboration_in_flight(
        &self,
    ) -> Result<Vec<(CommandId, ElaboratorSession)>, ControllerWorkStoreError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControllerWorkLookup {
    Missing,
    Confirmed(ControllerWork),
    CustodyUncertain(ControllerWork),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControllerWorkWrite {
    Applied,
    AlreadyPresent,
    CustodyUncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControllerWorkCustody {
    Owned {
        narrative_commands: usize,
        operational_commands: usize,
        elaboration_commands: usize,
        seed_commands: usize,
        // `Grouped` still has no count here. That asymmetry is the grouped
        // lane's debt, named rather than fixed: widening it in this pass would
        // be work with no consumer.
    },
    /// A compare-and-swap or post-write ownership check did not confirm. The
    /// process must reopen the journal before doing any other controller work.
    Uncertain {
        command_id: CommandId,
        lane: WorkLane,
    },
}

struct ControllerWorkJournal {
    store: OwnedRedbMessagePackBackingStore,
    rows: Vec<CultCacheEnvelope>,
    work: BTreeMap<CommandId, ControllerWork>,
    uncertain: Option<ControllerWork>,
}

/// The one controller-work journal. It owns durable cognition evidence and
/// exact handoff progress for both modes, but never owns a world decision.
struct CultCacheControllerWorkStore {
    journal: Mutex<ControllerWorkJournal>,
}

/// The production controller-work owner, opened for the caller that names its
/// path. The store type stays private; only the trait object leaves here.
pub fn open_controller_work(
    path: impl AsRef<Path>,
) -> Result<Arc<dyn ControllerWorkStore>, ControllerOpenError> {
    Ok(Arc::new(CultCacheControllerWorkStore::open(path)?))
}

impl CultCacheControllerWorkStore {
    fn open(path: impl AsRef<Path>) -> Result<Self, ControllerWorkStoreError> {
        let store = OwnedRedbMessagePackBackingStore::new(path.as_ref())
            .map_err(|error| ControllerWorkStoreError::new(error.to_string()))?;
        store
            .validate_path_identity()
            .map_err(|error| ControllerWorkStoreError::new(error.to_string()))?;
        let rows = store
            .pull_all()
            .map_err(|error| ControllerWorkStoreError::new(error.to_string()))?;
        let mut work_by_command = BTreeMap::new();
        for row in &rows {
            if row.r#type != CONTROLLER_WORK_ROW
                || row.schema_id.as_deref() != Some(CONTROLLER_WORK_SCHEMA)
            {
                return Err(ControllerWorkStoreError::new(format!(
                    "unexpected row {}/{} in controller work store",
                    row.r#type, row.key
                )));
            }
            let work = decode_controller_work(row)?;
            let command_id = work.command_id();
            let key = store_key(command_id)?;
            if !work.integrity_is_valid() || row.key != key {
                return Err(ControllerWorkStoreError::new(format!(
                    "controller work row {} failed its checkpoint binding",
                    row.key
                )));
            }
            if work_by_command.insert(command_id, work).is_some() {
                return Err(ControllerWorkStoreError::new(format!(
                    "duplicate controller command row {}",
                    row.key
                )));
            }
        }
        Ok(Self {
            journal: Mutex::new(ControllerWorkJournal {
                store,
                rows,
                work: work_by_command,
                uncertain: None,
            }),
        })
    }
}

fn decode_controller_work(
    row: &CultCacheEnvelope,
) -> Result<ControllerWork, ControllerWorkStoreError> {
    let value: ControllerWork = rmp_serde::from_slice(&row.payload)
        .map_err(|error| ControllerWorkStoreError::new(error.to_string()))?;
    let canonical = rmp_serde::to_vec_named(&value)
        .map_err(|error| ControllerWorkStoreError::new(error.to_string()))?;
    if canonical != row.payload {
        return Err(ControllerWorkStoreError::new(format!(
            "controller work row {} is not canonical",
            row.key
        )));
    }
    Ok(value)
}

#[async_trait]
impl ControllerWorkStore for CultCacheControllerWorkStore {
    async fn lookup(
        &self,
        command_id: CommandId,
    ) -> Result<ControllerWorkLookup, ControllerWorkStoreError> {
        let journal = self.journal.lock().map_err(|_| {
            ControllerWorkStoreError::new("controller work store lock was poisoned")
        })?;
        if let Some(uncertain) = &journal.uncertain {
            return if uncertain.command_id() == command_id {
                Ok(ControllerWorkLookup::CustodyUncertain(uncertain.clone()))
            } else {
                Err(ControllerWorkStoreError::new(
                    "controller work store ownership is uncertain; reopen before another command",
                ))
            };
        }
        verify_journal_custody(&journal)?;
        Ok(journal
            .work
            .get(&command_id)
            .cloned()
            .map(ControllerWorkLookup::Confirmed)
            .unwrap_or(ControllerWorkLookup::Missing))
    }

    async fn persist(
        &self,
        work: &ControllerWork,
    ) -> Result<ControllerWorkWrite, ControllerWorkStoreError> {
        if !work.integrity_is_valid() {
            return Err(ControllerWorkStoreError::new(
                "refused controller work with an invalid checkpoint",
            ));
        }
        let command_id = work.command_id();
        let key = store_key(command_id)?;
        let mut journal = self.journal.lock().map_err(|_| {
            ControllerWorkStoreError::new("controller work store lock was poisoned")
        })?;
        if let Some(uncertain) = &journal.uncertain {
            return if uncertain == work {
                Ok(ControllerWorkWrite::CustodyUncertain)
            } else {
                Err(ControllerWorkStoreError::new(
                    "controller work store ownership is uncertain; reopen before mutation",
                ))
            };
        }
        verify_journal_custody(&journal)?;
        if let Some(existing) = journal.work.get(&command_id) {
            if existing == work {
                return Ok(ControllerWorkWrite::AlreadyPresent);
            }
            if existing.lane() != work.lane() {
                return Err(ControllerWorkStoreError::CommandModeConflict);
            }
            if !valid_controller_work_progression(existing, work) {
                return Err(ControllerWorkStoreError::new(format!(
                    "controller command {key} attempted an illegal checkpoint transition"
                )));
            }
        } else if !work.is_initial() {
            return Err(ControllerWorkStoreError::new(format!(
                "controller command {key} did not begin before its provider boundary"
            )));
        }
        let row = CultCacheEnvelope {
            key: key.clone(),
            r#type: CONTROLLER_WORK_ROW.into(),
            payload: rmp_serde::to_vec_named(work)
                .map_err(|error| ControllerWorkStoreError::new(error.to_string()))?,
            stored_at: Utc::now().to_rfc3339(),
            schema_id: Some(CONTROLLER_WORK_SCHEMA.into()),
        };
        let mut next_rows = journal
            .rows
            .iter()
            .filter(|existing| !(existing.r#type == CONTROLLER_WORK_ROW && existing.key == key))
            .cloned()
            .collect::<Vec<_>>();
        next_rows.push(row);
        next_rows
            .sort_by(|left, right| (&left.r#type, &left.key).cmp(&(&right.r#type, &right.key)));
        if journal.store.validate_path_identity().is_err() {
            journal.uncertain = Some(work.clone());
            return Ok(ControllerWorkWrite::CustodyUncertain);
        }
        let written = journal
            .store
            .replace_and_append_if_snapshot_unchanged(&journal.rows, next_rows.clone());
        if !matches!(written, Ok(true)) || journal.store.validate_path_identity().is_err() {
            journal.uncertain = Some(work.clone());
            return Ok(ControllerWorkWrite::CustodyUncertain);
        }
        journal.rows = next_rows;
        journal.work.insert(command_id, work.clone());
        Ok(ControllerWorkWrite::Applied)
    }

    async fn custody_probe(&self) -> Result<ControllerWorkCustody, ControllerWorkStoreError> {
        let journal = self.journal.lock().map_err(|_| {
            ControllerWorkStoreError::new("controller work store lock was poisoned")
        })?;
        if let Some(uncertain) = &journal.uncertain {
            return Ok(ControllerWorkCustody::Uncertain {
                command_id: uncertain.command_id(),
                lane: uncertain.lane(),
            });
        }
        verify_journal_custody(&journal)?;
        let count = |lane: WorkLane| {
            journal
                .work
                .values()
                .filter(|work| work.lane() == lane)
                .count()
        };
        Ok(ControllerWorkCustody::Owned {
            narrative_commands: count(WorkLane::Narrative),
            operational_commands: count(WorkLane::Operational),
            elaboration_commands: count(WorkLane::Elaboration),
            seed_commands: count(WorkLane::Seed),
        })
    }

    /// One pass over the rows, under the same custody check `lookup` makes.
    async fn elaboration_in_flight(
        &self,
    ) -> Result<Vec<(CommandId, ElaboratorSession)>, ControllerWorkStoreError> {
        let journal = self.journal.lock().map_err(|_| {
            ControllerWorkStoreError::new("controller work store lock was poisoned")
        })?;
        if journal.uncertain.is_some() {
            return Err(ControllerWorkStoreError::new(
                "controller work store ownership is uncertain; reopen before another command",
            ));
        }
        verify_journal_custody(&journal)?;
        let stored_at: BTreeMap<&str, &str> = journal
            .rows
            .iter()
            .filter(|row| row.r#type == CONTROLLER_WORK_ROW)
            .map(|row| (row.key.as_str(), row.stored_at.as_str()))
            .collect();
        let mut listed = Vec::new();
        for (command_id, work) in &journal.work {
            if let Some(entry) = in_flight_elaboration(work) {
                let key = store_key(*command_id)?;
                let at = stored_at.get(key.as_str()).copied().unwrap_or_default();
                listed.push((at, key, entry));
            }
        }
        listed.sort_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
        Ok(listed.into_iter().map(|(_, _, entry)| entry).collect())
    }
}

/// The elaboration session a row carries, when that session can still run.
fn in_flight_elaboration(work: &ControllerWork) -> Option<(CommandId, ElaboratorSession)> {
    match work {
        ControllerWork::Elaboration(checkpoint @ ElaborationCheckpoint::ElaboratorInFlight { .. }) => {
            Some((checkpoint.command_id(), checkpoint.session().clone()))
        }
        _ => None,
    }
}

fn verify_journal_custody(journal: &ControllerWorkJournal) -> Result<(), ControllerWorkStoreError> {
    journal
        .store
        .validate_path_identity()
        .map_err(|error| ControllerWorkStoreError::new(error.to_string()))?;
    let current_rows = journal
        .store
        .pull_all()
        .map_err(|error| ControllerWorkStoreError::new(error.to_string()))?;
    if current_rows != journal.rows {
        return Err(ControllerWorkStoreError::new(
            "controller work snapshot changed outside its owning store",
        ));
    }
    Ok(())
}

fn valid_controller_work_progression(existing: &ControllerWork, next: &ControllerWork) -> bool {
    if !existing.integrity_is_valid() || !next.integrity_is_valid() {
        return false;
    }
    match (existing, next) {
        (ControllerWork::Narrative(existing), ControllerWork::Narrative(next)) => {
            valid_narrative_progression(existing, next)
        }
        (ControllerWork::Operational(existing), ControllerWork::Operational(next)) => {
            valid_operational_progression(existing, next)
        }
        (ControllerWork::Grouped(existing), ControllerWork::Grouped(next)) => {
            valid_grouped_progression(existing, next)
        }
        (ControllerWork::Elaboration(existing), ControllerWork::Elaboration(next)) => {
            valid_elaboration_progression(existing, next)
        }
        (ControllerWork::Seed(existing), ControllerWork::Seed(next)) => {
            valid_seed_progression(existing, next)
        }
        _ => false,
    }
}

/// The identity of a grouped row is frozen and its evidence only appends. The
/// constituent vector is part of that identity: a resumed cell may not gain,
/// lose, reorder, or re-permission a handle, because a handle is a position in
/// a prompt that has already been sent.
fn valid_grouped_progression(existing: &GroupedCheckpoint, next: &GroupedCheckpoint) -> bool {
    let frozen = |left: &GroupedCheckpoint, right: &GroupedCheckpoint| {
        let identity = |work: &GroupedCheckpoint| match work {
            GroupedCheckpoint::AgentInFlight {
                command_id,
                cell,
                tick,
                agent_prompt,
                constituents,
                ..
            }
            | GroupedCheckpoint::Submitting {
                command_id,
                cell,
                tick,
                agent_prompt,
                constituents,
                ..
            } => (
                *command_id,
                *cell,
                *tick,
                agent_prompt.clone(),
                constituents.clone(),
            ),
        };
        identity(left) == identity(right)
    };
    fn completed(work: &GroupedCheckpoint) -> &[InferenceOutput] {
        match work {
            GroupedCheckpoint::AgentInFlight { completed, .. }
            | GroupedCheckpoint::Submitting { completed, .. } => completed.as_slice(),
        }
    }
    if !frozen(existing, next) {
        return false;
    }
    match (existing, next) {
        (
            GroupedCheckpoint::AgentInFlight { .. },
            GroupedCheckpoint::AgentInFlight { .. } | GroupedCheckpoint::Submitting { .. },
        ) => completed_advances(completed(existing), completed(next)),
        // Submitting is terminal: the submission loop replays against the
        // kernel's ledger rather than advancing a persisted outcome, so the row
        // never changes again and never regresses to another inference.
        (GroupedCheckpoint::Submitting { .. }, GroupedCheckpoint::Submitting { .. }) => {
            completed(existing) == completed(next)
        }
        (GroupedCheckpoint::Submitting { .. }, GroupedCheckpoint::AgentInFlight { .. }) => false,
    }
}

fn valid_narrative_progression(existing: &NarrativeCheckpoint, next: &NarrativeCheckpoint) -> bool {
    match (existing, next) {
        (
            NarrativeCheckpoint::Projector {
                command_id,
                identity,
                typed_view,
                guidance,
                components,
                persona_model,
                interpreter_model,
                opportunity,
                granted,
                invocation: existing_invocation,
            },
            NarrativeCheckpoint::Persona {
                command_id: next_command_id,
                identity: next_identity,
                typed_view: next_typed_view,
                guidance: next_guidance,
                components: next_components,
                interpreter_model: next_interpreter_model,
                opportunity: next_opportunity,
                granted: next_granted,
                invocation,
                ..
            },
        ) => {
            command_id == next_command_id
                && identity == next_identity
                && typed_view == next_typed_view
                && guidance == next_guidance
                && components == next_components
                && interpreter_model == next_interpreter_model
                && opportunity == next_opportunity
                && granted == next_granted
                && &invocation.invocation.request.model == persona_model
                && invocation.invocation.caller_runtime_id
                    == existing_invocation.invocation.caller_runtime_id
        }
        (
            NarrativeCheckpoint::Persona {
                command_id,
                identity,
                typed_view,
                guidance,
                components,
                interpreter_model,
                opportunity,
                granted,
                projector_output,
                invocation: existing_invocation,
            },
            NarrativeCheckpoint::InterpreterInFlight {
                command_id: next_command_id,
                turn,
                interpreter_prompt,
                components: next_components,
                interruption: next_interruption,
                opportunity: next_opportunity,
                granted: next_granted,
                completed,
                invocation,
            },
        ) => {
            let Ok((lived_stream, projector_receipt)) = projector_output
                .clone()
                .prose_only(InferencePurpose::Projector)
            else {
                return false;
            };
            let expected_prompt = build_interpreter_prompt(&InterpreterPrompt {
                identity,
                typed_context: typed_view,
                lived_stream: &lived_stream,
                persona_output: turn.source_prose(),
                output_schema: None,
                domain_guidance: guidance,
            });
            command_id == next_command_id
                && components == next_components
                && opportunity == next_opportunity
                && granted == next_granted
                && completed.is_empty()
                // A first lowering can never be born interrupted.
                && next_interruption.is_none()
                && turn.binding().interrupted_from.is_none()
                && interpreter_prompt == &expected_prompt
                && turn.binding().projector_receipt_digest == projector_receipt
                && &invocation.invocation.request.model == interpreter_model
                && invocation.invocation.caller_runtime_id
                    == existing_invocation.invocation.caller_runtime_id
        }
        (
            NarrativeCheckpoint::InterpreterInFlight {
                command_id,
                turn,
                interpreter_prompt,
                components,
                interruption,
                opportunity,
                granted,
                completed,
                invocation: existing_invocation,
            },
            NarrativeCheckpoint::InterpreterInFlight {
                command_id: next_command_id,
                turn: next_turn,
                interpreter_prompt: next_interpreter_prompt,
                components: next_components,
                interruption: next_interruption,
                opportunity: next_opportunity,
                granted: next_granted,
                completed: next_completed,
                invocation: next_invocation,
            },
        ) => {
            command_id == next_command_id
                && turn == next_turn
                && interpreter_prompt == next_interpreter_prompt
                && components == next_components
                && interruption == next_interruption
                && opportunity == next_opportunity
                && granted == next_granted
                && completed_advances(completed, next_completed)
                && existing_invocation.invocation.request.model
                    == next_invocation.invocation.request.model
                && existing_invocation.invocation.caller_runtime_id
                    == next_invocation.invocation.caller_runtime_id
        }
        (
            NarrativeCheckpoint::InterpreterInFlight {
                command_id,
                turn,
                interpreter_prompt,
                components,
                interruption,
                opportunity,
                granted,
                completed,
                ..
            },
            NarrativeCheckpoint::ReadyToSubmit {
                command_id: next_command_id,
                turn: next_turn,
                interpreter_prompt: next_interpreter_prompt,
                components: next_components,
                interruption: next_interruption,
                opportunity: next_opportunity,
                granted: next_granted,
                completed: next_completed,
            },
        ) => {
            command_id == next_command_id
                && turn == next_turn
                && interpreter_prompt == next_interpreter_prompt
                && components == next_components
                && interruption == next_interruption
                && opportunity == next_opportunity
                && granted == next_granted
                && completed_advances(completed, next_completed)
        }
        (
            NarrativeCheckpoint::InterpreterInFlight {
                command_id,
                turn,
                interpreter_prompt,
                components,
                interruption,
                opportunity,
                completed,
                ..
            },
            NarrativeCheckpoint::NoProposal {
                command_id: next_command_id,
                turn: next_turn,
                interpreter_prompt: next_interpreter_prompt,
                components: next_components,
                interruption: next_interruption,
                opportunity: next_opportunity,
                completed: next_completed,
            },
        ) => {
            command_id == next_command_id
                && turn == next_turn
                && interpreter_prompt == next_interpreter_prompt
                && components == next_components
                && interruption == next_interruption
                && opportunity == next_opportunity
                && completed_advances(completed, next_completed)
        }
        // The one re-lowering. This arm is the entire bound: a checkpoint whose
        // turn already carries `interrupted_from` fails the clause below and has
        // no other successor, so a second re-lowering cannot be persisted even
        // if the runner were changed to attempt one. There is no counter and no
        // tick. It is also what refuses a forged ancestry — `is_initial` admits
        // only `Projector` for this lane, so an `InterpreterInFlight` row can
        // only arrive through a progression, and this arm requires the claimed
        // prior binding to equal the existing row's own turn binding.
        (
            NarrativeCheckpoint::ReadyToSubmit {
                command_id,
                turn,
                interpreter_prompt,
                components,
                opportunity,
                completed,
                ..
            }
            | NarrativeCheckpoint::NoProposal {
                command_id,
                turn,
                interpreter_prompt,
                components,
                opportunity,
                completed,
                ..
            },
            NarrativeCheckpoint::InterpreterInFlight {
                command_id: next_command_id,
                turn: next_turn,
                interpreter_prompt: next_interpreter_prompt,
                components: next_components,
                interruption: next_interruption,
                opportunity: next_opportunity,
                granted: next_granted,
                completed: next_completed,
                invocation: next_invocation,
            },
        ) => {
            command_id == next_command_id
                // The before must survive the rebinding unchanged.
                && components == next_components
                && turn.binding().interrupted_from.is_none()
                && next_turn.binding().interrupted_from.as_deref() == Some(turn.binding())
                && next_turn.source_prose() == turn.source_prose()
                && next_turn.binding().projector_receipt_digest
                    == turn.binding().projector_receipt_digest
                && next_turn.binding().persona_inference_receipt_digest
                    == turn.binding().persona_inference_receipt_digest
                && opportunity.world_id == next_opportunity.world_id
                && opportunity.scope == next_opportunity.scope
                && opportunity.scope_digest != next_opportunity.scope_digest
                && granted_matches_opportunity(next_granted, next_opportunity)
                && next_completed.is_empty()
                && next_interruption.as_ref().is_some_and(|interruption| {
                    interruption.discarded == *completed
                        && next_interpreter_prompt
                            == &format!(
                                "{interpreter_prompt}{}",
                                interruption_section(
                                    components,
                                    opportunity,
                                    interruption,
                                    next_opportunity,
                                )
                            )
                })
                && canonical_model(&next_invocation.invocation.request.model)
        }
        _ => false,
    }
}

fn valid_operational_progression(
    existing: &OperationalCheckpoint,
    next: &OperationalCheckpoint,
) -> bool {
    match (existing, next) {
        (
            OperationalCheckpoint::AgentInFlight {
                command_id,
                agent_prompt,
                opportunity,
                granted,
                completed,
                invocation: existing_invocation,
            },
            OperationalCheckpoint::AgentInFlight {
                command_id: next_command_id,
                agent_prompt: next_agent_prompt,
                opportunity: next_opportunity,
                granted: next_granted,
                completed: next_completed,
                invocation: next_invocation,
            },
        ) => {
            command_id == next_command_id
                && agent_prompt == next_agent_prompt
                && opportunity == next_opportunity
                && granted == next_granted
                && completed_advances(completed, next_completed)
                && existing_invocation.invocation.request.model
                    == next_invocation.invocation.request.model
                && existing_invocation.invocation.caller_runtime_id
                    == next_invocation.invocation.caller_runtime_id
        }
        (
            OperationalCheckpoint::AgentInFlight {
                command_id,
                agent_prompt,
                opportunity,
                granted,
                completed,
                ..
            },
            OperationalCheckpoint::ReadyToSubmit {
                command_id: next_command_id,
                agent_prompt: next_agent_prompt,
                opportunity: next_opportunity,
                granted: next_granted,
                completed: next_completed,
            },
        ) => {
            command_id == next_command_id
                && agent_prompt == next_agent_prompt
                && opportunity == next_opportunity
                && granted == next_granted
                && completed_advances(completed, next_completed)
        }
        (
            OperationalCheckpoint::AgentInFlight {
                command_id,
                agent_prompt,
                opportunity,
                completed,
                ..
            },
            OperationalCheckpoint::NoProposal {
                command_id: next_command_id,
                agent_prompt: next_agent_prompt,
                opportunity: next_opportunity,
                completed: next_completed,
            },
        ) => {
            command_id == next_command_id
                && agent_prompt == next_agent_prompt
                && opportunity == next_opportunity
                && completed_advances(completed, next_completed)
        }
        _ => false,
    }
}

fn completed_advances(existing: &[InferenceOutput], next: &[InferenceOutput]) -> bool {
    next.len() == existing.len() + 1 && next.starts_with(existing)
}

fn store_key(command_id: CommandId) -> Result<String, ControllerWorkStoreError> {
    serde_json::to_value(command_id)
        .map_err(|error| ControllerWorkStoreError::new(error.to_string()))?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ControllerWorkStoreError::new("command ID did not encode as a string"))
}

#[derive(Clone, Debug)]
pub struct ControllerModels {
    pub projector: String,
    pub persona: String,
    pub interpreter: String,
    pub operational_agent: String,
    /// The authoring lane's model. The existing config shape already gates
    /// cognition by model name, so the driver starts on this and no mode flag
    /// is added. The model name also selects the transport: a
    /// `GHOSTLIGHT_SDK_MODEL_PREFIX`-prefixed model reaches the SDK sidecar and
    /// anything else reaches the connector, which is why there is still no mode
    /// flag.
    pub elaborator: String,
}

impl ControllerModels {
    /// Every model a configured backend must claim, in one place, so the
    /// open-time routing check and the canonical-identifier gate read the same
    /// list. `pub` so a caller can extend it with a model this struct does not
    /// carry (the play lane's model, Cut 8) before passing the combined slice
    /// to `open_inference`.
    pub fn each(&self) -> [&str; 5] {
        [
            self.projector.as_str(),
            self.persona.as_str(),
            self.interpreter.as_str(),
            self.operational_agent.as_str(),
            self.elaborator.as_str(),
        ]
    }

    fn are_canonical(&self) -> bool {
        self.each().into_iter().all(|model| canonical_model(model))
    }
}

#[derive(Debug, Error)]
pub enum ControllerOpenError {
    #[error("controller model IDs must be exact nonempty identifiers without whitespace")]
    InvalidModels,
    #[error("the connector transport could not open: {0}")]
    Connector(#[from] InferenceFault),
    #[error("controller work journal could not open: {0}")]
    WorkStore(String),
    #[error("no configured inference backend claims the controller model `{model}`")]
    UnroutableModel { model: String },
    #[error("the SDK sidecar entry `{path}` is not a file")]
    SdkSidecarMissing { path: String },
    #[error("the local inference endpoint `{endpoint}` is not loopback")]
    LocalEndpointNotLoopback { endpoint: SocketAddr },
    #[error("the hosted inference endpoint must be an https URL")]
    HostedEndpointNotHttps,
    #[error("the hosted inference key file is unreadable, empty, or is not one run of visible ASCII")]
    HostedKeyUnreadable,
    #[error("the SDK sidecar prefix claims the connector model `{model}`")]
    SidecarClaimsConnectorModel { model: String },
    #[error("two inference transports both claim model prefix `{prefix}`")]
    SharedModelPrefix { prefix: String },
    #[error("the {transport} inference transport's model prefix must not be empty")]
    EmptyModelPrefix { transport: &'static str },
}

/// Everything the connector transport needs to open, gathered so
/// `ControllerRunner::open` takes a port rather than building one.
pub struct ConnectorBinding {
    pub endpoint: SocketAddr,
    pub key_path: PathBuf,
    pub caller_runtime_id: String,
}

/// Whether a model name is one claude-connector serves: its allow list is the
/// `claude-<tier>-5-5` family. The connector owns the list; this reads only the
/// naming shape so an overlapping sidecar prefix is refused at open.
fn names_connector_model(model: &str) -> bool {
    model.starts_with("claude-") && model.ends_with("-5-5")
}

/// Builds the one port every lane shares. A lane whose model no configured
/// backend claims fails here, at open, rather than at its first tick. `models`
/// is every model that must route, not just `ControllerModels`'s own fields,
/// so a caller can pass `&models.each()` extended with a model that struct
/// does not carry (the play lane's, Cut 8).
pub fn open_inference(
    connector: Option<ConnectorBinding>,
    sdk: Option<SdkBinding>,
    local: Option<LocalBinding>,
    hosted: Option<HostedBinding>,
    models: &[&str],
) -> Result<Arc<dyn InferencePort>, ControllerOpenError> {
    let connector: Option<Arc<dyn InferencePort>> = match connector {
        Some(binding) => Some(Arc::new(ConnectorInferencePort::from_secret_file(
            binding.endpoint,
            binding.key_path,
            binding.caller_runtime_id,
        )?)),
        None => None,
    };
    let mut sdk_model_prefix = DEFAULT_SDK_MODEL_PREFIX.to_owned();
    let sdk: Option<Arc<dyn InferencePort>> = match sdk {
        Some(binding) => {
            if !binding.sidecar_entry.is_file() {
                return Err(ControllerOpenError::SdkSidecarMissing {
                    path: binding.sidecar_entry.display().to_string(),
                });
            }
            if binding.model_prefix.is_empty() {
                return Err(ControllerOpenError::EmptyModelPrefix { transport: "SDK" });
            }
            sdk_model_prefix = binding.model_prefix;
            Some(Arc::new(SdkInferencePort::new(
                Arc::new(ChildProcessLink::new(binding.sidecar_entry)),
                binding.caller_runtime_id,
            )))
        }
        None => None,
    };
    // Ghostlight never holds a credential for this transport: a loopback
    // local model server needs none, and `open_local_port` refuses anything
    // else by construction, inside the port's own constructor, rather than by
    // convention in this caller.
    let local: Option<(String, Arc<dyn InferencePort>)> = match local {
        Some(binding) => {
            if binding.model_prefix.is_empty() {
                return Err(ControllerOpenError::EmptyModelPrefix { transport: "local" });
            }
            let prefix = binding.model_prefix.clone();
            Some((prefix, open_local_port(binding)?))
        }
        None => None,
    };
    // The hosted lane is the local port's second binding: the same
    // OpenAI-compatible port, an https endpoint and a bearer key read once
    // from a file. It claims its own prefix beside the local one.
    let hosted: Option<(String, Arc<dyn InferencePort>)> = match hosted {
        Some(binding) => {
            if binding.model_prefix.is_empty() {
                return Err(ControllerOpenError::EmptyModelPrefix { transport: "hosted" });
            }
            let prefix = binding.model_prefix.clone();
            Some((prefix, open_hosted_port(binding)?))
        }
        None => None,
    };
    let claims: Vec<(String, Arc<dyn InferencePort>)> = local.into_iter().chain(hosted).collect();
    let mut claimed: Vec<&str> = claims.iter().map(|(prefix, _)| prefix.as_str()).collect();
    if sdk.is_some() {
        claimed.push(&sdk_model_prefix);
    }
    claimed.sort_unstable();
    if let Some(pair) = claimed.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(ControllerOpenError::SharedModelPrefix {
            prefix: pair[0].to_owned(),
        });
    }
    if connector.is_some() && sdk.is_some() {
        if let Some(model) = models
            .iter()
            .find(|model| names_connector_model(model) && model.starts_with(&sdk_model_prefix))
        {
            return Err(ControllerOpenError::SidecarClaimsConnectorModel {
                model: (*model).to_owned(),
            });
        }
    }
    let routed = RoutedInferencePort::new(connector, sdk, sdk_model_prefix, claims);
    for &model in models {
        if routed.route(model).is_none() {
            return Err(ControllerOpenError::UnroutableModel {
                model: model.to_owned(),
            });
        }
    }
    Ok(Arc::new(routed))
}

impl From<ControllerWorkStoreError> for ControllerOpenError {
    fn from(error: ControllerWorkStoreError) -> Self {
        Self::WorkStore(error.to_string())
    }
}

/// What the narrative lane captures from one Persona turn: the spoken words,
/// the visible act, each at most once, each in the person's own words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) enum NarrativeProposal {
    Speak { text: String },
    Display { text: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerNeed {
    pub(crate) detail: String,
}

#[derive(Debug)]
pub enum SubmissionDisposition {
    NoProposal(SubmitReceipt),
    Completed(SubmitReceipt),
    /// Derived on demand from the WorldMailbox journal. Controller work never
    /// persists a second opinion about the canonical commit.
    PreviouslyConfirmed(CommitReceipt),
}

/// A committed turn's one re-lowering, as the operator reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReLowering {
    pub bound_scope_digest: String,
    pub renewed_scope_digest: String,
}

#[derive(Debug)]
pub struct NarrativeDecision {
    turn: PersonaTurn,
    capture: NarrativeCapture,
    submission: SubmissionDisposition,
}

impl NarrativeDecision {
    pub fn persona_turn(&self) -> &PersonaTurn {
        &self.turn
    }

    pub(crate) fn capture(&self) -> &NarrativeCapture {
        &self.capture
    }

    pub(crate) fn submission(&self) -> &SubmissionDisposition {
        &self.submission
    }

    /// The two scope digests of a turn the world moved under: the one the
    /// prose was bound to and the one it was re-lowered against. `None` for a
    /// turn lowered once. Read from the binding the receipt carries, so the
    /// operator's line and the persisted row cannot disagree.
    pub fn re_lowering(&self) -> Option<ReLowering> {
        let renewed = self.turn.binding();
        renewed.interrupted_from.as_deref().map(|bound| ReLowering {
            bound_scope_digest: bound.scope_digest.clone(),
            renewed_scope_digest: renewed.scope_digest.clone(),
        })
    }

    pub fn into_parts(self) -> (PersonaTurn, NarrativeCapture, SubmissionDisposition) {
        (self.turn, self.capture, self.submission)
    }
}

#[derive(Debug)]
pub enum NarrativeRun {
    Completed(NarrativeDecision),
    Pending(NarrativePending),
    /// The turn was interrupted and could not be lowered again: its one
    /// re-lowering was already spent, or the fresh opportunity no longer grants
    /// speech. Nothing was submitted to the world, and this is not a pending
    /// state — there is nothing to retry.
    Interrupted(NarrativeInterruption),
}

#[derive(Debug)]
pub struct NarrativeInterruption {
    turn: PersonaTurn,
    subject: SubjectId,
    bound_scope_digest: String,
    /// Absent when the bound re-lowering was already spent, because the runner
    /// refuses that before it looks for what replaced the scope.
    fresh_scope_digest: Option<ScopeDigest>,
    /// The runner's own statement, in the existing vocabulary, that the world
    /// refused the act. A report field: never persisted into a checkpoint and
    /// never entered into a `NarrativeCapture`, so `evaluate_interpreter_loop`
    /// remains the only producer of capture gaps.
    gap: TranslationGapSummary,
}

impl NarrativeInterruption {
    pub fn persona_turn(&self) -> &PersonaTurn {
        &self.turn
    }

    pub fn subject(&self) -> SubjectId {
        self.subject
    }

    pub fn bound_scope_digest(&self) -> &str {
        &self.bound_scope_digest
    }

    pub fn fresh_scope_digest(&self) -> Option<&str> {
        self.fresh_scope_digest.as_ref().map(ScopeDigest::as_str)
    }

    pub fn gap(&self) -> &TranslationGapSummary {
        &self.gap
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControllerPendingReason {
    /// The exact persisted connector invocation can be presented again. The
    /// connector decides whether this is an admitted completed replay.
    InferenceRetryable,
    /// The connector reported an indeterminate, expired, or otherwise
    /// non-replayable provider outcome. Integrity violations are errors and
    /// quarantine the controller organ instead of entering this state.
    InferenceRecoveryRequired,
    WorldUnavailable,
    WorldOutcomeUnknown,
    /// The exact work remains attached for reporting, but the journal owner
    /// must be reopened before this process may continue.
    StoreReopenRequired,
}

fn inference_pending_reason(error: &ControllerError) -> Option<ControllerPendingReason> {
    // The pending reason is a classification; the fault text is the only
    // record of what the provider or connector actually said, so it is logged
    // here where every lane's fault passes.
    tracing::info!(%error, "inference fault classified for pending");
    match error {
        ControllerError::Inference { source, .. } if source.integrity_was_violated() => None,
        ControllerError::Inference { source, .. } if source.requires_recovery() => {
            Some(ControllerPendingReason::InferenceRecoveryRequired)
        }
        ControllerError::Inference { .. } => Some(ControllerPendingReason::InferenceRetryable),
        ControllerError::ProviderContract { .. } => {
            Some(ControllerPendingReason::InferenceRecoveryRequired)
        }
        _ => None,
    }
}

#[derive(Debug)]
pub struct NarrativePending {
    work: NarrativeCheckpoint,
    reason: ControllerPendingReason,
}

impl NarrativePending {
    pub fn mode(&self) -> ControllerMode {
        ControllerMode::NarrativePersona
    }

    pub fn reason(&self) -> ControllerPendingReason {
        self.reason
    }

    pub fn persona_prose(&self) -> Option<&str> {
        self.work.persona_prose()
    }
}

#[derive(Debug)]
pub struct OperationalDecision {
    capture: OperationalCapture,
    submission: SubmissionDisposition,
}

impl OperationalDecision {
    pub(crate) fn capture(&self) -> &OperationalCapture {
        &self.capture
    }

    pub(crate) fn submission(&self) -> &SubmissionDisposition {
        &self.submission
    }

    pub fn into_parts(self) -> (OperationalCapture, SubmissionDisposition) {
        (self.capture, self.submission)
    }
}

#[derive(Debug)]
pub enum OperationalRun {
    Completed(OperationalDecision),
    Pending(OperationalPending),
}

/// What one cell's run produced. A singleton delegates to the lane its
/// subject's controller mode names, and its outcome is that lane's own: the
/// detail path is not wrapped, re-shaped, or summarised.
#[derive(Debug)]
pub enum CellRun {
    Narrative(NarrativeRun),
    Operational(OperationalRun),
    Grouped(GroupedRun),
}

#[derive(Debug)]
pub struct ConstituentSubmission {
    pub(crate) subject: SubjectId,
    pub submission: SubmissionDisposition,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstituentRefusal {
    pub subject: SubjectId,
    pub reason: ConstituentRefusalReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstituentRefusalReason {
    /// The subject holds no single decidable opportunity on its scope any more,
    /// so it was not selected and nothing was submitted for it.
    LeftBeforeSelection,
    /// The scope the member was bound to no longer held: found moved at
    /// selection (still offered at a new digest, nothing submitted), or refused
    /// by the kernel at admission (a neighbour's act moved it).
    ScopeChanged,
    /// The kernel refused its command for any other reason.
    WorldRefused,
    /// The member's own tool call could not be decoded and it proposed nothing
    /// else, so no turn was submitted for it: a decode failure is not a
    /// decision to decline.
    ProposalUndecodable,
    /// The persisted row of a resumed cell does not hold this member, so the
    /// cognition behind the row never saw it. Nothing is submitted for it.
    RowDisagreesWithCell,
    /// A tool call in the cell named no handle and this member finished
    /// without a choice of its own, so whether the call was meant for it is
    /// unknown. Declining it would pass the model's gap off as a decision.
    CallUnattributed,
}

/// The label for a member whose selection failed: only a moved scope is
/// `ScopeChanged`; every other error means the subject holds no single
/// decidable opportunity.
fn selection_refusal(error: &ControllerError) -> ConstituentRefusalReason {
    match error {
        ControllerError::ScopeMoved => ConstituentRefusalReason::ScopeChanged,
        _ => ConstituentRefusalReason::LeftBeforeSelection,
    }
}

/// One coarse cell's outcome: one inference, N ordinary one-opportunity
/// submissions, and whatever the decode could not attribute.
#[derive(Debug)]
pub struct GroupedRun {
    pub cell: CellId,
    pub resolution: Resolution,
    pub submissions: Vec<ConstituentSubmission>,
    /// Decode problems the grouped decode could not attribute to a constituent.
    pub needs: Vec<ControllerNeed>,
    /// The tool names of the calls that named no handle, already valid under
    /// the provider contract; never their arguments.
    pub unattributed: Vec<String>,
    /// Constituents of this cell that did not commit, one entry each, with the
    /// reason. A constituent is in `submissions` or here, never lost.
    pub refused: Vec<ConstituentRefusal>,
    /// Set when the run stopped before every constituent was submitted. The
    /// constituents already in `submissions` are committed; the rest resume from
    /// the persisted row against the kernel's idempotency ledger.
    pub pending: Option<ControllerPendingReason>,
}

#[derive(Debug)]
pub struct OperationalPending {
    work: OperationalCheckpoint,
    reason: ControllerPendingReason,
}

impl OperationalPending {
    pub fn mode(&self) -> ControllerMode {
        ControllerMode::OperationalAgent
    }

    pub fn reason(&self) -> ControllerPendingReason {
        self.reason
    }
}

#[derive(Debug, Error)]
pub enum ControllerError {
    #[error("world snapshot failed: {0}")]
    Snapshot(MailboxError),
    #[error("subject has no exact {expected:?} opportunity")]
    NoOpportunity { expected: ControllerMode },
    #[error("subject has more than one current decision opportunity")]
    AmbiguousOpportunity,
    #[error("a Gestalt round names handle {handle} twice (the same subject listed twice, or two subjects sharing a handle)")]
    DuplicateGestaltHandle { handle: String },
    #[error("opportunity does not match this exact controller command")]
    OpportunityMismatch,
    #[error("the subject's opportunity on this scope moved to a new digest")]
    ScopeMoved,
    #[error("controller opportunity has no Speak affordance")]
    SpeakUnavailable,
    #[error("controller opportunity grants no affordance")]
    NoGrantedAffordance,
    #[error("command ID does not match persisted controller work")]
    CommandMismatch,
    #[error("no persisted controller work exists for this command")]
    MissingControllerWork,
    #[error("{purpose:?} inference failed: {source}")]
    Inference {
        purpose: InferencePurpose,
        #[source]
        source: InferenceFault,
    },
    #[error("{purpose:?} provider contract failed: {detail}")]
    ProviderContract {
        purpose: InferencePurpose,
        detail: String,
    },
    #[error("controller work was not persisted: {0}")]
    WorkPersistence(String),
    #[error("world command was rejected: {0}")]
    World(#[from] KernelError),
    #[error("controller view serialization failed: {0}")]
    Serialization(String),
}

impl ControllerError {
    /// Quarantine only the cognition organ. WorldMailbox and its consumer remain
    /// authoritative and available; this error must never become a daemon-wide
    /// fatal signal.
    pub fn requires_quarantine(&self) -> bool {
        match self {
            Self::WorkPersistence(_) | Self::Serialization(_) => true,
            Self::Inference { source, .. } => source.integrity_was_violated(),
            _ => false,
        }
    }
}

impl From<ControllerWorkStoreError> for ControllerError {
    fn from(error: ControllerWorkStoreError) -> Self {
        match error {
            ControllerWorkStoreError::CommandModeConflict => Self::CommandMismatch,
            error @ ControllerWorkStoreError::Fault { .. } => {
                Self::WorkPersistence(error.to_string())
            }
        }
    }
}

enum ControllerWorldCommand {
    Exercise(DecisionInvocation),
    Decline,
}

enum ControllerWorldSubmission {
    Completed(SubmissionDisposition),
    Pending(ControllerPendingReason),
}

pub struct ControllerRunner {
    mailbox: ControllerPort,
    /// The authoring lane's own narrowing of the same mailbox. It is opened
    /// here because this constructor is where a whole `WorldMailbox` is
    /// narrowed, and nowhere else in the world subtree holds one.
    elaboration: ElaborationPort,
    inference: Arc<dyn InferencePort>,
    work: Arc<dyn ControllerWorkStore>,
    models: ControllerModels,
}

impl ControllerRunner {
    /// Opens the complete controller organ around ports the caller supplies.
    /// Runtime binds the inference transport and the durable controller-work
    /// owner, because runtime is where the deployment configuration that names
    /// them lives. The caller still hands over a whole `WorldMailbox` — that
    /// stays the one owner-facing type — but this constructor is where it
    /// narrows to a `ControllerPort` before the runner ever sees it, so nothing
    /// inside this module can reach past the five requests a controller lane
    /// makes.
    pub fn open(
        mailbox: WorldMailbox,
        inference: Arc<dyn InferencePort>,
        work: Arc<dyn ControllerWorkStore>,
        models: ControllerModels,
    ) -> Result<Self, ControllerOpenError> {
        if !models.are_canonical() {
            return Err(ControllerOpenError::InvalidModels);
        }
        Ok(Self {
            mailbox: ControllerPort::new(mailbox.clone()),
            elaboration: ElaborationPort::new(mailbox),
            inference,
            work,
            models,
        })
    }

    /// This runner's decision lanes over another inference port: the port of a
    /// window whose ledger the calls reserve in. The mailbox, the work store and
    /// the models are this runner's own, so a wave run through it resumes the
    /// same controller-work rows.
    pub fn through(&self, inference: Arc<dyn InferencePort>) -> Self {
        Self {
            mailbox: self.mailbox.clone(),
            elaboration: self.elaboration.clone(),
            inference,
            work: Arc::clone(&self.work),
            models: self.models.clone(),
        }
    }

    /// The authoring lane, over the mailbox the decision lanes use, reading the
    /// evidence the caller's timeline is bound to and calling the provider only
    /// through `inference`: the port of the window the sweep spends in. A world
    /// with no vault passes `NullEvidenceSource`, whose bound is stated where it
    /// is defined; there is no mode flag choosing between them.
    pub fn elaborator(
        &self,
        inference: Arc<dyn InferencePort>,
        evidence: Arc<dyn EvidenceSource>,
    ) -> ElaborationRunner {
        ElaborationRunner::new(
            self.elaboration.clone(),
            inference,
            evidence,
            Arc::clone(&self.work),
            self.models.elaborator.clone(),
        )
    }

    /// Draft's authoring lane, built from the same inference transport and the
    /// same work store. The port is not one this runner holds: it carries the
    /// owner's verified evidence and therefore belongs to the request that
    /// asked for the work, and the evidence source is supplied by that request
    /// too.
    pub fn seeder(
        &self,
        port: SeedPort,
        evidence: Arc<dyn EvidenceSource>,
        brief: Option<String>,
    ) -> SeedRunner {
        SeedRunner::new(
            port,
            Arc::clone(&self.inference),
            evidence,
            Arc::clone(&self.work),
            self.models.elaborator.clone(),
            brief,
        )
    }

    pub async fn custody_probe(&self) -> Result<ControllerWorkCustody, ControllerError> {
        Ok(self.work.custody_probe().await?)
    }

    pub async fn run_narrative(
        &self,
        command_id: CommandId,
        opportunity: &DecisionOpportunity,
    ) -> Result<NarrativeRun, ControllerError> {
        // The lane gate, where entering the Persona membrane is decided. It is
        // not `select`'s job: `select` proves the opportunity is live, and this
        // proves this lane may run it. Grouping never reaches here.
        if opportunity.controller_mode != ControllerMode::NarrativePersona {
            return Err(ControllerError::NoOpportunity {
                expected: ControllerMode::NarrativePersona,
            });
        }
        match self.work.lookup(command_id).await? {
            ControllerWorkLookup::Confirmed(ControllerWork::Narrative(checkpoint)) => {
                // A moved scope is the kernel's to refuse at submit, and
                // `interrupted` re-lowers once (ruling narrative-resume-relowers).
                if !same_decision(checkpoint.opportunity(), opportunity) {
                    return Err(ControllerError::OpportunityMismatch);
                }
                return self
                    .resume_persisted_narrative(command_id, checkpoint)
                    .await;
            }
            ControllerWorkLookup::CustodyUncertain(ControllerWork::Narrative(checkpoint)) => {
                if !same_decision(checkpoint.opportunity(), opportunity) {
                    return Err(ControllerError::OpportunityMismatch);
                }
                return Ok(narrative_pending(
                    checkpoint,
                    ControllerPendingReason::StoreReopenRequired,
                ));
            }
            ControllerWorkLookup::Confirmed(
                ControllerWork::Operational(_)
                | ControllerWork::Grouped(_)
                | ControllerWork::Elaboration(_)
                | ControllerWork::Seed(_),
            )
            | ControllerWorkLookup::CustodyUncertain(
                ControllerWork::Operational(_)
                | ControllerWork::Grouped(_)
                | ControllerWork::Elaboration(_)
                | ControllerWork::Seed(_),
            ) => {
                return Err(ControllerError::CommandMismatch);
            }
            ControllerWorkLookup::Missing => {}
        }
        let selected = self.select(opportunity).await?;
        let build = build_projector_invocation(
            |request| self.prepare(request),
            command_id,
            &self.models.projector,
            &selected,
        )?;
        let checkpoint = NarrativeCheckpoint::Projector {
            command_id,
            identity: build.identity,
            typed_view: build.typed_view,
            guidance: build.guidance,
            components: selected.subject.components.clone(),
            persona_model: self.models.persona.clone(),
            interpreter_model: self.models.interpreter.clone(),
            opportunity: selected.opportunity,
            granted: selected.granted.clone(),
            invocation: build.invocation,
        };
        if self
            .persist(ControllerWork::Narrative(checkpoint.clone()))
            .await?
            == ControllerWorkWrite::CustodyUncertain
        {
            return Ok(narrative_pending(
                checkpoint,
                ControllerPendingReason::StoreReopenRequired,
            ));
        }
        self.resume_persisted_narrative(command_id, checkpoint)
            .await
    }

    pub async fn run_operational(
        &self,
        command_id: CommandId,
        opportunity: &DecisionOpportunity,
    ) -> Result<OperationalRun, ControllerError> {
        // The detail operational lane runs a subject the world assigned to an
        // operational agent. A coarsely represented `NarrativePersona` goes
        // through the grouped lane, never through this one.
        if opportunity.controller_mode != ControllerMode::OperationalAgent {
            return Err(ControllerError::NoOpportunity {
                expected: ControllerMode::OperationalAgent,
            });
        }
        match self.work.lookup(command_id).await? {
            ControllerWorkLookup::Confirmed(ControllerWork::Operational(checkpoint)) => {
                if !same_decision(checkpoint.opportunity(), opportunity) {
                    return Err(ControllerError::OpportunityMismatch);
                }
                return self
                    .resume_persisted_operational(command_id, checkpoint)
                    .await;
            }
            ControllerWorkLookup::CustodyUncertain(ControllerWork::Operational(checkpoint)) => {
                if !same_decision(checkpoint.opportunity(), opportunity) {
                    return Err(ControllerError::OpportunityMismatch);
                }
                return Ok(operational_pending(
                    checkpoint,
                    ControllerPendingReason::StoreReopenRequired,
                ));
            }
            ControllerWorkLookup::Confirmed(
                ControllerWork::Narrative(_)
                | ControllerWork::Grouped(_)
                | ControllerWork::Elaboration(_)
                | ControllerWork::Seed(_),
            )
            | ControllerWorkLookup::CustodyUncertain(
                ControllerWork::Narrative(_)
                | ControllerWork::Grouped(_)
                | ControllerWork::Elaboration(_)
                | ControllerWork::Seed(_),
            ) => {
                return Err(ControllerError::CommandMismatch);
            }
            ControllerWorkLookup::Missing => {}
        }
        let selected = self.select(opportunity).await?;
        let identity = selected.subject.label.clone();
        let typed_view = selected.typed_view()?;
        let agent_prompt = build_operational_agent_prompt(&OperationalAgentPrompt {
            identity: &identity,
            typed_view: &typed_view,
            available_tools: &catalog_signatures("", &selected.granted),
            decision_pressure: "Choose whether this decision owner should speak now.",
            domain_guidance: &selected.snapshot.guidance(),
            step_budget: TOOL_STEP_BUDGET,
        });
        let initial_conversation =
            match evaluate_operational_loop(&agent_prompt, &selected.granted, &[])? {
                OperationalLoopEvaluation::Continue { conversation } => conversation,
                OperationalLoopEvaluation::Complete { .. } => {
                    return Err(ControllerError::Serialization(
                        "empty operational evidence unexpectedly finalized".into(),
                    ));
                }
            };
        let checkpoint = OperationalCheckpoint::AgentInFlight {
            command_id,
            agent_prompt,
            opportunity: selected.opportunity,
            granted: selected.granted.clone(),
            completed: Vec::new(),
            invocation: self.prepare(operational_request(
                command_id,
                0,
                &self.models.operational_agent,
                &selected.granted,
                initial_conversation,
            )?)?,
        };
        if self
            .persist(ControllerWork::Operational(checkpoint.clone()))
            .await?
            == ControllerWorkWrite::CustodyUncertain
        {
            return Ok(operational_pending(
                checkpoint,
                ControllerPendingReason::StoreReopenRequired,
            ));
        }
        self.resume_persisted_operational(command_id, checkpoint)
            .await
    }

    async fn resume_persisted_operational(
        &self,
        command_id: CommandId,
        checkpoint: OperationalCheckpoint,
    ) -> Result<OperationalRun, ControllerError> {
        if checkpoint.command_id() != command_id {
            return Err(ControllerError::CommandMismatch);
        }
        match checkpoint {
            checkpoint @ OperationalCheckpoint::AgentInFlight { .. } => {
                self.run_operational_pending(checkpoint).await
            }
            checkpoint @ OperationalCheckpoint::ReadyToSubmit { .. } => {
                self.submit_operational(checkpoint).await
            }
            checkpoint @ OperationalCheckpoint::NoProposal { .. } => {
                self.submit_operational(checkpoint).await
            }
        }
    }

    async fn run_operational_pending(
        &self,
        mut checkpoint: OperationalCheckpoint,
    ) -> Result<OperationalRun, ControllerError> {
        loop {
            let OperationalCheckpoint::AgentInFlight {
                command_id,
                agent_prompt,
                opportunity,
                granted,
                mut completed,
                invocation,
            } = checkpoint.clone()
            else {
                return Err(ControllerError::Serialization(
                    "operational runner received a terminal checkpoint".into(),
                ));
            };
            self.ensure_scope_unchanged(&opportunity).await?;
            let model = invocation.invocation.request.model.clone();
            self.inference.lend_tool_results(
                &invocation,
                Box::new(OperationalOracle::new(&granted, &completed)),
            );
            let output = match self.infer(invocation).await {
                Ok(output) => output,
                Err(error) => match inference_pending_reason(&error) {
                    Some(reason) => return Ok(operational_pending(checkpoint, reason)),
                    None => return Err(error),
                },
            };
            completed.push(output);
            match evaluate_operational_loop(&agent_prompt, &granted, &completed) {
                Ok(OperationalLoopEvaluation::Complete { capture }) => {
                    let next = if capture.proposal.is_some() {
                        OperationalCheckpoint::ReadyToSubmit {
                            command_id,
                            agent_prompt,
                            opportunity,
                            granted,
                            completed,
                        }
                    } else {
                        OperationalCheckpoint::NoProposal {
                            command_id,
                            agent_prompt,
                            opportunity,
                            completed,
                        }
                    };
                    if self
                        .persist(ControllerWork::Operational(next.clone()))
                        .await?
                        == ControllerWorkWrite::CustodyUncertain
                    {
                        return Ok(operational_pending(
                            next,
                            ControllerPendingReason::StoreReopenRequired,
                        ));
                    }
                    return self.submit_operational(next).await;
                }
                Ok(OperationalLoopEvaluation::Continue { conversation }) => {
                    let round = completed.len();
                    let next = OperationalCheckpoint::AgentInFlight {
                        command_id,
                        agent_prompt,
                        opportunity,
                        completed,
                        invocation: self.prepare(operational_request(
                            command_id,
                            round,
                            &model,
                            &granted,
                            conversation,
                        )?)?,
                        granted,
                    };
                    match self
                        .persist(ControllerWork::Operational(next.clone()))
                        .await?
                    {
                        ControllerWorkWrite::Applied | ControllerWorkWrite::AlreadyPresent => {
                            checkpoint = next;
                        }
                        ControllerWorkWrite::CustodyUncertain => {
                            return Ok(operational_pending(
                                next,
                                ControllerPendingReason::StoreReopenRequired,
                            ));
                        }
                    }
                }
                Err(error) => match inference_pending_reason(&error) {
                    Some(reason) => return Ok(operational_pending(checkpoint, reason)),
                    None => return Err(error),
                },
            }
        }
    }
    /// One cell's cognition. It receives a `&Cell` and never a `Cover`: it
    /// cannot see other cells, the budget, or the agency graph, and the tick
    /// index reaches it only as an opaque value threaded into id derivation.
    pub async fn run_cell(&self, cell: &Cell) -> Result<CellRun, ControllerError> {
        match cell {
            Cell::Singleton { id, tick, member } => {
                // The driver's singleton turn takes a derived id, so it is as
                // replayable as its grouped ones. The operator's manual button
                // keeps issuing a fresh id, and that is correct: a manual turn
                // is not part of a replayable tick.
                let command_id = CommandId::for_cell_constituent(
                    member.opportunity.world_id,
                    *id,
                    member.subject,
                    *tick,
                );
                match member.opportunity.controller_mode {
                    ControllerMode::NarrativePersona => self
                        .run_narrative(command_id, &member.opportunity)
                        .await
                        .map(CellRun::Narrative),
                    ControllerMode::OperationalAgent => self
                        .run_operational(command_id, &member.opportunity)
                        .await
                        .map(CellRun::Operational),
                    ControllerMode::Human => Err(ControllerError::NoOpportunity {
                        expected: ControllerMode::OperationalAgent,
                    }),
                }
            }
            Cell::Group { id, tick, members } => self
                .run_group(*id, *tick, members)
                .await
                .map(CellRun::Grouped),
        }
    }

    async fn run_group(
        &self,
        cell: CellId,
        tick: TickIndex,
        members: &[Constituent],
    ) -> Result<GroupedRun, ControllerError> {
        let Some(first) = members.first() else {
            return Err(ControllerError::NoOpportunity {
                expected: ControllerMode::OperationalAgent,
            });
        };
        let world_id = first.opportunity.world_id;
        let command_id = CommandId::for_cell(world_id, cell, tick);
        match self.work.lookup(command_id).await? {
            ControllerWorkLookup::Confirmed(ControllerWork::Grouped(checkpoint)) => {
                if checkpoint.cell() != cell {
                    return Err(ControllerError::OpportunityMismatch);
                }
                return self.resume_row(command_id, checkpoint, members).await;
            }
            ControllerWorkLookup::CustodyUncertain(ControllerWork::Grouped(checkpoint)) => {
                if checkpoint.cell() != cell {
                    return Err(ControllerError::OpportunityMismatch);
                }
                return Ok(grouped_pending(
                    checkpoint,
                    ControllerPendingReason::StoreReopenRequired,
                ));
            }
            ControllerWorkLookup::Confirmed(
                ControllerWork::Narrative(_)
                | ControllerWork::Operational(_)
                | ControllerWork::Elaboration(_)
                | ControllerWork::Seed(_),
            )
            | ControllerWorkLookup::CustodyUncertain(
                ControllerWork::Narrative(_)
                | ControllerWork::Operational(_)
                | ControllerWork::Elaboration(_)
                | ControllerWork::Seed(_),
            ) => {
                return Err(ControllerError::CommandMismatch);
            }
            ControllerWorkLookup::Missing => {}
        }

        // One snapshot for the whole cell, and no mid-stage rechecks. The detail
        // lanes' per-stage recheck is an early exit, not a correctness gate: the
        // scope digest is re-derived at admission, so a stale grouped proposal is
        // refused with an honest `ScopeChanged` rather than committed.
        let snapshot = self
            .mailbox
            .snapshot()
            .await
            .map_err(ControllerError::Snapshot)?;
        let mut selected = Vec::new();
        let mut constituents = Vec::new();
        let mut refused = Vec::new();
        for member in members {
            match select_one(&snapshot, &member.opportunity) {
                Ok(decision) => {
                    constituents.push(ConstituentWork {
                        subject: member.subject,
                        opportunity: decision.opportunity.clone(),
                        granted: decision.granted.clone(),
                        command_id: CommandId::for_cell_constituent(
                            world_id,
                            cell,
                            member.subject,
                            tick,
                        ),
                    });
                    selected.push(decision);
                }
                // A subject whose opportunity moved between the cover and the
                // cell was not active when the cell ran. It is dropped rather
                // than declined: declining a stale opportunity would be refused
                // anyway, and the drop is recorded where a reader can see it.
                // Still offered at a new digest is a moved scope; anything else
                // means the subject holds no single decidable opportunity.
                Err(error) => refused.push(ConstituentRefusal {
                    subject: member.subject,
                    reason: selection_refusal(&error),
                }),
            }
        }
        if constituents.is_empty() {
            return Ok(GroupedRun {
                cell,
                resolution: Resolution::Coarse { constituents: 0 },
                submissions: Vec::new(),
                needs: Vec::new(),
                unattributed: Vec::new(),
                refused,
                pending: None,
            });
        }

        let views = partitioned_views(&selected)?;
        let labeled: Vec<LabeledView<'_>> = views
            .iter()
            .map(|view| LabeledView {
                handle: &view.handle,
                identity: &view.identity,
                typed_view: &view.typed_view,
                tool_signatures: &view.tool_signatures,
            })
            .collect();
        let guidance = selected.first().map(|first| first.snapshot.guidance()).unwrap_or_default();
        let agent_prompt = build_grouped_agent_prompt(&GroupedAgentPrompt {
            views: &labeled,
            decision_pressure: "Choose whether each decision owner should act now.",
            domain_guidance: &guidance,
            step_budget: CELL_TOOL_STEP_BUDGET,
        });
        let initial_conversation = match evaluate_grouped_loop(&agent_prompt, &constituents, &[])? {
            GroupedLoopEvaluation::Continue { conversation } => conversation,
            GroupedLoopEvaluation::Complete { .. } => {
                return Err(ControllerError::Serialization(
                    "empty grouped evidence unexpectedly finalized".into(),
                ));
            }
        };
        let checkpoint = GroupedCheckpoint::AgentInFlight {
            command_id,
            cell,
            tick,
            agent_prompt,
            completed: Vec::new(),
            invocation: self.prepare(grouped_request(
                command_id,
                0,
                &self.models.operational_agent,
                &constituents,
                initial_conversation,
            )?)?,
            constituents,
        };
        let mut run = if self
            .persist(ControllerWork::Grouped(checkpoint.clone()))
            .await?
            == ControllerWorkWrite::CustodyUncertain
        {
            grouped_pending(checkpoint, ControllerPendingReason::StoreReopenRequired)
        } else {
            self.resume_persisted_group(command_id, checkpoint, members)
                .await?
        };
        // The constituents that left the cell are reported beside the run they
        // were dropped from, not written into the row: they produced no
        // cognition, so they are not cognition evidence.
        run.refused.splice(0..0, refused);
        Ok(run)
    }

    /// A persisted row resumed for the cell the driver froze. The cell owns
    /// the member set: a cell member the row does not hold is refused here,
    /// once, with the reason that is true of it, and a row member the cell
    /// lacks is not run. Nothing downstream repairs the lists.
    async fn resume_row(
        &self,
        command_id: CommandId,
        checkpoint: GroupedCheckpoint,
        members: &[Constituent],
    ) -> Result<GroupedRun, ControllerError> {
        let lacked: Vec<ConstituentRefusal> = members
            .iter()
            .filter(|member| {
                !checkpoint
                    .constituents()
                    .iter()
                    .any(|held| held.subject == member.subject)
            })
            .map(|member| ConstituentRefusal {
                subject: member.subject,
                reason: ConstituentRefusalReason::RowDisagreesWithCell,
            })
            .collect();
        let mut run = self
            .resume_persisted_group(command_id, checkpoint, members)
            .await?;
        run.refused.splice(0..0, lacked);
        Ok(run)
    }

    async fn resume_persisted_group(
        &self,
        command_id: CommandId,
        checkpoint: GroupedCheckpoint,
        members: &[Constituent],
    ) -> Result<GroupedRun, ControllerError> {
        if checkpoint.command_id() != command_id {
            return Err(ControllerError::CommandMismatch);
        }
        match checkpoint {
            checkpoint @ GroupedCheckpoint::AgentInFlight { .. } => {
                self.run_group_pending(checkpoint, members).await
            }
            checkpoint @ GroupedCheckpoint::Submitting { .. } => {
                self.submit_group(checkpoint, members).await
            }
        }
    }

    async fn run_group_pending(
        &self,
        mut checkpoint: GroupedCheckpoint,
        members: &[Constituent],
    ) -> Result<GroupedRun, ControllerError> {
        loop {
            let GroupedCheckpoint::AgentInFlight {
                command_id,
                cell,
                tick,
                agent_prompt,
                constituents,
                mut completed,
                invocation,
            } = checkpoint.clone()
            else {
                return Err(ControllerError::Serialization(
                    "grouped runner received a terminal checkpoint".into(),
                ));
            };
            let model = invocation.invocation.request.model.clone();
            self.inference.lend_tool_results(
                &invocation,
                Box::new(GroupedOracle::new(&constituents, &completed)),
            );
            let output = match self.infer(invocation).await {
                Ok(output) => output,
                Err(error) => match inference_pending_reason(&error) {
                    Some(reason) => return Ok(grouped_pending(checkpoint, reason)),
                    None => return Err(error),
                },
            };
            completed.push(output);
            match evaluate_grouped_loop(&agent_prompt, &constituents, &completed) {
                Ok(GroupedLoopEvaluation::Complete { .. }) => {
                    let next = GroupedCheckpoint::Submitting {
                        command_id,
                        cell,
                        tick,
                        agent_prompt,
                        constituents,
                        completed,
                    };
                    if self.persist(ControllerWork::Grouped(next.clone())).await?
                        == ControllerWorkWrite::CustodyUncertain
                    {
                        return Ok(grouped_pending(
                            next,
                            ControllerPendingReason::StoreReopenRequired,
                        ));
                    }
                    return self.submit_group(next, members).await;
                }
                Ok(GroupedLoopEvaluation::Continue { conversation }) => {
                    let round = completed.len();
                    let next = GroupedCheckpoint::AgentInFlight {
                        command_id,
                        cell,
                        tick,
                        agent_prompt,
                        invocation: self.prepare(grouped_request(
                            command_id,
                            round,
                            &model,
                            &constituents,
                            conversation,
                        )?)?,
                        completed,
                        constituents,
                    };
                    match self.persist(ControllerWork::Grouped(next.clone())).await? {
                        ControllerWorkWrite::Applied | ControllerWorkWrite::AlreadyPresent => {
                            checkpoint = next;
                        }
                        ControllerWorkWrite::CustodyUncertain => {
                            return Ok(grouped_pending(
                                next,
                                ControllerPendingReason::StoreReopenRequired,
                            ));
                        }
                    }
                }
                Err(error) => match inference_pending_reason(&error) {
                    Some(reason) => return Ok(grouped_pending(checkpoint, reason)),
                    None => return Err(error),
                },
            }
        }
    }

    /// One constituent at a time, in handle order, each through the same
    /// `submit_controller_world` a detail turn uses. There is no batch command
    /// body and no aggregate receipt: the only way a cell reaches the kernel is
    /// one opportunity at a time, which is what keeps a cell-owned proposal
    /// unrepresentable.
    ///
    /// A constituent that proposed nothing declines. Otherwise the world cannot
    /// tell "was attended and stayed silent" from "was never attended", and the
    /// resume path loses its only record that the turn finished.
    async fn submit_group(
        &self,
        checkpoint: GroupedCheckpoint,
        members: &[Constituent],
    ) -> Result<GroupedRun, ControllerError> {
        let GroupedCheckpoint::Submitting {
            cell,
            agent_prompt,
            constituents,
            completed,
            ..
        } = &checkpoint
        else {
            return Err(ControllerError::Serialization(
                "grouped submission requires terminal controller work".into(),
            ));
        };
        if matches!(
            self.work.custody_probe().await?,
            ControllerWorkCustody::Uncertain { .. }
        ) {
            return Ok(grouped_pending(
                checkpoint.clone(),
                ControllerPendingReason::StoreReopenRequired,
            ));
        }
        let capture = derive_grouped_capture(agent_prompt, constituents, completed)?;
        let resolution = Resolution::Coarse {
            constituents: constituents.len(),
        };
        let needs = capture.needs;
        let unattributed = capture.unattributed;
        let mut submissions = Vec::new();
        let mut refused = Vec::new();
        // The world's attention order, read once: among exercises the subject the
        // world would attend first lands first, so a member refused behind a
        // neighbour's act (and so ahead of it next tick) is the one that lands
        // next time. `order_opportunities` starves nobody.
        let attention = match self.mailbox.snapshot().await {
            Ok(snapshot) => snapshot.opportunities,
            Err(MailboxError::Unavailable) => {
                return Ok(grouped_pending(
                    checkpoint.clone(),
                    ControllerPendingReason::WorldUnavailable,
                ));
            }
            Err(MailboxError::OutcomeUnknown { .. }) => {
                return Ok(grouped_pending(
                    checkpoint.clone(),
                    ControllerPendingReason::WorldOutcomeUnknown,
                ));
            }
            Err(error) => return Err(ControllerError::Snapshot(error)),
        };
        // Declines first. A decline changes no other subject's scope, so every
        // silent constituent's turn is consumed. An exercise can change what its
        // neighbours bound to, and co-located subjects are exactly
        // the ones a connected cover groups. The kernel refuses a proposal
        // reasoned from a scope that no longer holds. That refusal is the honest
        // outcome; ordering the non-mutating submissions ahead of it loses no
        // turns and costs nothing.
        let mut ordered: Vec<(usize, &ConstituentWork)> = constituents.iter().enumerate().collect();
        ordered.sort_by_key(|(handle, constituent)| {
            let exercises = capture.proposals.contains_key(handle);
            let place = attention
                .iter()
                .position(|opportunity| opportunity.scope.subject_id == constituent.subject)
                .unwrap_or(usize::MAX);
            (exercises, if exercises { place } else { 0 })
        });
        for (handle, constituent) in ordered {
            // The cell being run owns who acts. A row member the cell lacks
            // has left it (the driver accounts for it there) and is not run.
            if !members.iter().any(|member| member.subject == constituent.subject) {
                continue;
            }
            if capture.undecodable.contains(&handle) {
                refused.push(ConstituentRefusal {
                    subject: constituent.subject,
                    reason: ConstituentRefusalReason::ProposalUndecodable,
                });
                continue;
            }
            if capture.call_unattributed.contains(&handle) {
                refused.push(ConstituentRefusal {
                    subject: constituent.subject,
                    reason: ConstituentRefusalReason::CallUnattributed,
                });
                continue;
            }
            let command = match capture.proposals.get(&handle) {
                Some(invocation) => ControllerWorldCommand::Exercise(invocation.clone()),
                None => ControllerWorldCommand::Decline,
            };
            match self
                .submit_controller_world(constituent.command_id, &constituent.opportunity, command)
                .await
            {
                Ok(ControllerWorldSubmission::Completed(submission)) => {
                    submissions.push(ConstituentSubmission {
                        subject: constituent.subject,
                        submission,
                    });
                }
                Ok(ControllerWorldSubmission::Pending(reason)) => {
                    return Ok(GroupedRun {
                        cell: *cell,
                        resolution,
                        submissions,
                        needs,
                        unattributed,
                        refused,
                        pending: Some(reason),
                    });
                }
                // One constituent's refusal is that constituent's outcome. The
                // cell is not a transaction: every other handle's proposal was
                // bound to its own opportunity and is unaffected.
                Err(ControllerError::World(error)) => refused.push(ConstituentRefusal {
                    subject: constituent.subject,
                    reason: match error {
                        KernelError::ScopeChanged { .. } => ConstituentRefusalReason::ScopeChanged,
                        _ => ConstituentRefusalReason::WorldRefused,
                    },
                }),
                Err(error) => return Err(error),
            }
        }
        submissions.sort_by_key(|entry| {
            constituents
                .iter()
                .position(|constituent| constituent.subject == entry.subject)
                .unwrap_or(usize::MAX)
        });
        Ok(GroupedRun {
            cell: *cell,
            resolution,
            submissions,
            needs,
            unattributed,
            refused,
            pending: None,
        })
    }

    fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, ControllerError> {
        prepare_inference(&self.inference, request)
    }

    async fn infer(&self, request: PreparedInference) -> Result<InferenceOutput, ControllerError> {
        run_inference(&self.inference, request).await
    }

    async fn select(
        &self,
        exact_opportunity: &DecisionOpportunity,
    ) -> Result<SelectedDecision, ControllerError> {
        let snapshot = snapshot_for_selection(&self.mailbox).await?;
        select_one(&snapshot, exact_opportunity)
    }

    /// The one owner of "an operational in-flight row whose scope moved spends
    /// nothing": the scope this run bound still derives the same digest, checked
    /// against the world before every round, fresh or resumed. The caller's
    /// opportunity only names the decision and never decides staleness; a moved
    /// digest is `ScopeMoved`. The operational lane's early abort, and only its:
    /// the narrative lane runs to the kernel's refusal so its prose and receipts
    /// survive to be lowered again.
    async fn ensure_scope_unchanged(
        &self,
        opportunity: &DecisionOpportunity,
    ) -> Result<(), ControllerError> {
        self.select(opportunity).await.map(|_| ())
    }

    async fn resume_persisted_narrative(
        &self,
        command_id: CommandId,
        checkpoint: NarrativeCheckpoint,
    ) -> Result<NarrativeRun, ControllerError> {
        if checkpoint.command_id() != command_id {
            return Err(ControllerError::CommandMismatch);
        }
        match checkpoint {
            checkpoint @ NarrativeCheckpoint::Projector { .. } => {
                self.run_projector(checkpoint).await
            }
            checkpoint @ NarrativeCheckpoint::Persona { .. } => self.run_persona(checkpoint).await,
            checkpoint @ NarrativeCheckpoint::InterpreterInFlight { .. } => {
                self.interpret_pending(checkpoint).await
            }
            checkpoint @ NarrativeCheckpoint::ReadyToSubmit { .. } => {
                self.submit_narrative(checkpoint).await
            }
            checkpoint @ NarrativeCheckpoint::NoProposal { .. } => {
                self.submit_narrative(checkpoint).await
            }
        }
    }

    async fn run_projector(
        &self,
        checkpoint: NarrativeCheckpoint,
    ) -> Result<NarrativeRun, ControllerError> {
        let NarrativeCheckpoint::Projector {
            command_id,
            identity,
            typed_view,
            guidance,
            components,
            persona_model,
            interpreter_model,
            opportunity,
            granted,
            invocation,
        } = checkpoint.clone()
        else {
            return Err(ControllerError::Serialization(
                "Projector runner received another checkpoint".into(),
            ));
        };
        let projector_output = match self.infer(invocation).await {
            Ok(output) => output,
            Err(error) => match inference_pending_reason(&error) {
                Some(reason) => return Ok(narrative_pending(checkpoint, reason)),
                None => return Err(error),
            },
        };
        let lived_stream = match projector_output
            .clone()
            .prose_only(InferencePurpose::Projector)
        {
            Ok((prose, _)) => prose,
            Err(error) => match inference_pending_reason(&error) {
                Some(reason) => return Ok(narrative_pending(checkpoint, reason)),
                None => return Err(error),
            },
        };
        let persona_invocation = build_persona_invocation(
            |request| self.prepare(request),
            command_id,
            &persona_model,
            &identity,
            &lived_stream,
            &guidance,
        )?;
        let next = NarrativeCheckpoint::Persona {
            command_id,
            identity,
            typed_view,
            guidance,
            components,
            interpreter_model,
            opportunity,
            granted,
            projector_output,
            invocation: persona_invocation,
        };
        match self
            .persist(ControllerWork::Narrative(next.clone()))
            .await?
        {
            ControllerWorkWrite::CustodyUncertain => Ok(narrative_pending(
                next,
                ControllerPendingReason::StoreReopenRequired,
            )),
            ControllerWorkWrite::Applied | ControllerWorkWrite::AlreadyPresent => {
                self.run_persona(next).await
            }
        }
    }

    async fn run_persona(
        &self,
        checkpoint: NarrativeCheckpoint,
    ) -> Result<NarrativeRun, ControllerError> {
        let NarrativeCheckpoint::Persona {
            command_id,
            identity,
            typed_view,
            guidance,
            components,
            interpreter_model,
            opportunity,
            granted,
            projector_output,
            invocation,
        } = checkpoint.clone()
        else {
            return Err(ControllerError::Serialization(
                "Persona runner received another checkpoint".into(),
            ));
        };
        let (lived_stream, projector_receipt) = projector_output
            .clone()
            .prose_only(InferencePurpose::Projector)?;
        let persona = match self
            .infer(invocation)
            .await
            .and_then(|output| output.prose_only(InferencePurpose::Persona))
        {
            Ok(persona) => persona,
            Err(error) => match inference_pending_reason(&error) {
                Some(reason) => return Ok(narrative_pending(checkpoint, reason)),
                None => return Err(error),
            },
        };
        let turn = record_persona_turn(&opportunity, projector_receipt, persona.1, persona.0)?;
        let interpreter_prompt = build_interpreter_prompt(&InterpreterPrompt {
            identity: &identity,
            typed_context: &typed_view,
            lived_stream: &lived_stream,
            persona_output: turn.source_prose(),
            output_schema: None,
            domain_guidance: &guidance,
        });
        let initial_conversation = match evaluate_interpreter_loop(&turn, &interpreter_prompt, &[])?
        {
            InterpreterLoopEvaluation::Continue { conversation } => conversation,
            InterpreterLoopEvaluation::Complete { .. } => {
                return Err(ControllerError::Serialization(
                    "empty Interpreter evidence unexpectedly finalized".into(),
                ));
            }
        };
        let next = NarrativeCheckpoint::InterpreterInFlight {
            command_id,
            turn,
            interpreter_prompt,
            components,
            interruption: None,
            opportunity,
            granted,
            completed: Vec::new(),
            invocation: self.prepare(interpreter_request(
                command_id,
                0,
                &interpreter_model,
                initial_conversation,
            )?)?,
        };
        match self
            .persist(ControllerWork::Narrative(next.clone()))
            .await?
        {
            ControllerWorkWrite::CustodyUncertain => Ok(narrative_pending(
                next,
                ControllerPendingReason::StoreReopenRequired,
            )),
            ControllerWorkWrite::Applied | ControllerWorkWrite::AlreadyPresent => {
                self.interpret_pending(next).await
            }
        }
    }

    async fn interpret_pending(
        &self,
        mut checkpoint: NarrativeCheckpoint,
    ) -> Result<NarrativeRun, ControllerError> {
        loop {
            let NarrativeCheckpoint::InterpreterInFlight {
                command_id,
                turn,
                interpreter_prompt,
                components,
                interruption,
                opportunity,
                granted,
                mut completed,
                invocation,
            } = checkpoint.clone()
            else {
                return Err(ControllerError::Serialization(
                    "Interpreter runner received a terminal checkpoint".into(),
                ));
            };
            let model = invocation.invocation.request.model.clone();
            self.inference.lend_tool_results(
                &invocation,
                Box::new(InterpreterOracle::new(&turn, &completed)),
            );
            let output = match self.infer(invocation).await {
                Ok(output) => output,
                Err(error) => match inference_pending_reason(&error) {
                    Some(reason) => return Ok(narrative_pending(checkpoint, reason)),
                    None => return Err(error),
                },
            };
            completed.push(output);
            match evaluate_interpreter_loop(&turn, &interpreter_prompt, &completed) {
                Ok(InterpreterLoopEvaluation::Complete { capture }) => {
                    let next = if capture.addresses() {
                        NarrativeCheckpoint::ReadyToSubmit {
                            command_id,
                            turn,
                            interpreter_prompt,
                            components,
                            interruption,
                            opportunity,
                            granted,
                            completed,
                        }
                    } else {
                        NarrativeCheckpoint::NoProposal {
                            command_id,
                            turn,
                            interpreter_prompt,
                            components,
                            interruption,
                            opportunity,
                            completed,
                        }
                    };
                    if self
                        .persist(ControllerWork::Narrative(next.clone()))
                        .await?
                        == ControllerWorkWrite::CustodyUncertain
                    {
                        return Ok(narrative_pending(
                            next,
                            ControllerPendingReason::StoreReopenRequired,
                        ));
                    }
                    return self.submit_narrative(next).await;
                }
                Ok(InterpreterLoopEvaluation::Continue { conversation }) => {
                    let round = interpreter_round(&interruption, &completed);
                    let next = NarrativeCheckpoint::InterpreterInFlight {
                        command_id,
                        turn,
                        interpreter_prompt,
                        components,
                        interruption,
                        opportunity,
                        granted,
                        completed,
                        invocation: self.prepare(interpreter_request(
                            command_id,
                            round,
                            &model,
                            conversation,
                        )?)?,
                    };
                    match self
                        .persist(ControllerWork::Narrative(next.clone()))
                        .await?
                    {
                        ControllerWorkWrite::Applied | ControllerWorkWrite::AlreadyPresent => {
                            checkpoint = next;
                        }
                        ControllerWorkWrite::CustodyUncertain => {
                            return Ok(narrative_pending(
                                next,
                                ControllerPendingReason::StoreReopenRequired,
                            ));
                        }
                    }
                }
                Err(error) => match inference_pending_reason(&error) {
                    Some(reason) => return Ok(narrative_pending(checkpoint, reason)),
                    None => return Err(error),
                },
            }
        }
    }

    async fn submit_narrative(
        &self,
        checkpoint: NarrativeCheckpoint,
    ) -> Result<NarrativeRun, ControllerError> {
        let (command_id, opportunity) = match &checkpoint {
            NarrativeCheckpoint::ReadyToSubmit {
                command_id,
                opportunity,
                ..
            }
            | NarrativeCheckpoint::NoProposal {
                command_id,
                opportunity,
                ..
            } => (*command_id, opportunity.clone()),
            _ => {
                return Err(ControllerError::Serialization(
                    "narrative submission requires terminal controller work".into(),
                ));
            }
        };
        if matches!(
            self.work.custody_probe().await?,
            ControllerWorkCustody::Uncertain { .. }
        ) {
            return Ok(narrative_pending(
                checkpoint,
                ControllerPendingReason::StoreReopenRequired,
            ));
        }
        let command = match &checkpoint {
            NarrativeCheckpoint::ReadyToSubmit { .. } => {
                ControllerWorldCommand::Exercise(narrative_invocation(&checkpoint)?)
            }
            NarrativeCheckpoint::NoProposal { .. } => ControllerWorldCommand::Decline,
            _ => unreachable!("terminal checkpoint was established above"),
        };
        match self
            .submit_controller_world(command_id, &opportunity, command)
            .await
        {
            Ok(ControllerWorldSubmission::Completed(submission)) => {
                completed_narrative(&checkpoint, submission)
            }
            Ok(ControllerWorldSubmission::Pending(reason)) => {
                Ok(narrative_pending(checkpoint, reason))
            }
            // Both of `submit_controller_world`'s kernel-error mappings funnel
            // here; they are the same fact and are not distinguished.
            Err(ControllerError::World(KernelError::ScopeChanged { .. })) => {
                self.interrupted(checkpoint).await
            }
            Err(error) => Err(error),
        }
    }

    /// One place, one event. A scope digest that moved between the turn and the
    /// commit is an interruption whatever moved it: a neighbour's speech, a
    /// transfer, a route closing, a revocation, a vacated office, a routine
    /// rolling on a tick, an elaborator patch, a consumer document. The Persona
    /// is never re-run; only the binding is renewed, and the same prose is
    /// lowered a second time against an anonymous account of what moved.
    async fn interrupted(
        &self,
        checkpoint: NarrativeCheckpoint,
    ) -> Result<NarrativeRun, ControllerError> {
        let (command_id, turn, interpreter_prompt, opportunity, completed, components) =
            match checkpoint.clone() {
                NarrativeCheckpoint::ReadyToSubmit {
                    command_id,
                    turn,
                    interpreter_prompt,
                    components,
                    opportunity,
                    completed,
                    ..
                }
                | NarrativeCheckpoint::NoProposal {
                    command_id,
                    turn,
                    interpreter_prompt,
                    components,
                    opportunity,
                    completed,
                    ..
                } => (
                    command_id,
                    turn,
                    interpreter_prompt,
                    opportunity,
                    completed,
                    components,
                ),
                _ => {
                    return Err(ControllerError::Serialization(
                        "an interruption requires terminal controller work".into(),
                    ));
                }
            };
        // The bound of one re-lowering, read before any inference or selection
        // is spent on it.
        if turn.binding().interrupted_from.is_some() {
            return overtaken(&checkpoint, None);
        }
        let snapshot = self
            .mailbox
            .snapshot()
            .await
            .map_err(ControllerError::Snapshot)?;
        // The kernel's `ScopeChanged` already decided that the scope moved;
        // nothing here compares digests to decide it again.
        let fresh = select_fresh(&snapshot, &opportunity)?;
        // No branch here checks the fresh grant set for `SPEAK_KIND`: grants
        // are recorded in an insert-only ledger (`affordance_grants` never
        // removes an entry), and this checkpoint could only reach
        // `ReadyToSubmit`/`NoProposal` by having speech granted for this
        // scope already, so a fresh opportunity on the same scope always
        // carries it too.
        let interruption = Interruption {
            components: fresh.subject.components.clone(),
            overheard: fresh.overheard_since(turn.binding().world_revision),
            discarded: completed,
        };
        let next_turn = PersonaTurn::record(
            PersonaTurnBinding {
                world_id: encoded_id(&fresh.opportunity.world_id)?,
                controller_id: encoded_id(&fresh.opportunity.controller_id)?,
                opportunity_digest: fresh.opportunity.digest()?,
                world_revision: fresh.opportunity.revision,
                scope_digest: fresh.opportunity.scope_digest.as_str().to_owned(),
                projector_receipt_digest: turn.binding().projector_receipt_digest.clone(),
                persona_inference_receipt_digest: turn
                    .binding()
                    .persona_inference_receipt_digest
                    .clone(),
                interrupted_from: Some(Box::new(turn.binding().clone())),
            },
            turn.source_prose(),
        );
        let next_prompt = format!(
            "{interpreter_prompt}{}",
            interruption_section(&components, &opportunity, &interruption, &fresh.opportunity,)
        );
        let conversation = match evaluate_interpreter_loop(&next_turn, &next_prompt, &[])? {
            InterpreterLoopEvaluation::Continue { conversation } => conversation,
            InterpreterLoopEvaluation::Complete { .. } => {
                return Err(ControllerError::Serialization(
                    "empty Interpreter evidence unexpectedly finalized".into(),
                ));
            }
        };
        let round = interpreter_round(&Some(interruption.clone()), &[]);
        let next = NarrativeCheckpoint::InterpreterInFlight {
            command_id,
            turn: next_turn,
            interpreter_prompt: next_prompt,
            components,
            interruption: Some(interruption),
            granted: fresh.granted,
            opportunity: fresh.opportunity,
            completed: Vec::new(),
            invocation: self.prepare(interpreter_request(
                command_id,
                round,
                &self.models.interpreter,
                conversation,
            )?)?,
        };
        if self
            .persist(ControllerWork::Narrative(next.clone()))
            .await?
            == ControllerWorkWrite::CustodyUncertain
        {
            return Ok(narrative_pending(
                next,
                ControllerPendingReason::StoreReopenRequired,
            ));
        }
        // The re-lowering rejoins the ordinary loop, which is what closes the
        // cycle `interpret_pending -> submit_narrative -> interrupted`. One
        // boxed edge is all the compiler needs to size it.
        Box::pin(self.interpret_pending(next)).await
    }

    async fn persist(&self, work: ControllerWork) -> Result<ControllerWorkWrite, ControllerError> {
        Ok(self.work.persist(&work).await?)
    }

    async fn submit_operational(
        &self,
        checkpoint: OperationalCheckpoint,
    ) -> Result<OperationalRun, ControllerError> {
        let (command_id, opportunity) = match &checkpoint {
            OperationalCheckpoint::ReadyToSubmit {
                command_id,
                opportunity,
                ..
            }
            | OperationalCheckpoint::NoProposal {
                command_id,
                opportunity,
                ..
            } => (*command_id, opportunity.clone()),
            OperationalCheckpoint::AgentInFlight { .. } => {
                return Err(ControllerError::Serialization(
                    "operational submission requires terminal controller work".into(),
                ));
            }
        };
        if matches!(
            self.work.custody_probe().await?,
            ControllerWorkCustody::Uncertain { .. }
        ) {
            return Ok(operational_pending(
                checkpoint,
                ControllerPendingReason::StoreReopenRequired,
            ));
        }
        let command = match &checkpoint {
            OperationalCheckpoint::ReadyToSubmit { .. } => {
                ControllerWorldCommand::Exercise(operational_invocation(&checkpoint)?)
            }
            OperationalCheckpoint::NoProposal { .. } => ControllerWorldCommand::Decline,
            OperationalCheckpoint::AgentInFlight { .. } => {
                unreachable!("terminal checkpoint was established above")
            }
        };
        match self
            .submit_controller_world(command_id, &opportunity, command)
            .await?
        {
            ControllerWorldSubmission::Completed(submission) => {
                completed_operational(&checkpoint, submission)
            }
            ControllerWorldSubmission::Pending(reason) => {
                Ok(operational_pending(checkpoint, reason))
            }
        }
    }

    async fn submit_controller_world(
        &self,
        command_id: CommandId,
        opportunity: &DecisionOpportunity,
        command: ControllerWorldCommand,
    ) -> Result<ControllerWorldSubmission, ControllerError> {
        let committed = match &command {
            ControllerWorldCommand::Exercise(invocation) => {
                self.mailbox
                    .controller_receipt(command_id, opportunity, invocation)
                    .await
            }
            ControllerWorldCommand::Decline => {
                self.mailbox
                    .controller_decline_receipt(command_id, opportunity)
                    .await
            }
        };
        match committed {
            Ok(Some(receipt)) => {
                let submission = match command {
                    ControllerWorldCommand::Exercise(_) => {
                        SubmissionDisposition::PreviouslyConfirmed(receipt)
                    }
                    ControllerWorldCommand::Decline => {
                        SubmissionDisposition::NoProposal(SubmitReceipt::AlreadyApplied(receipt))
                    }
                };
                return Ok(ControllerWorldSubmission::Completed(submission));
            }
            Ok(None) => {}
            Err(MailboxError::Unavailable) => {
                return Ok(ControllerWorldSubmission::Pending(
                    ControllerPendingReason::WorldUnavailable,
                ));
            }
            Err(MailboxError::OutcomeUnknown { .. }) => {
                return Ok(ControllerWorldSubmission::Pending(
                    ControllerPendingReason::WorldOutcomeUnknown,
                ));
            }
            Err(MailboxError::Kernel(error)) => return Err(ControllerError::World(error)),
        }

        let submitted = match command {
            ControllerWorldCommand::Exercise(invocation) => self
                .mailbox
                .submit_controller(command_id, opportunity, invocation)
                .await
                .map(SubmissionDisposition::Completed),
            ControllerWorldCommand::Decline => self
                .mailbox
                .submit_controller_decline(command_id, opportunity)
                .await
                .map(SubmissionDisposition::NoProposal),
        };
        match submitted {
            Ok(submission) => Ok(ControllerWorldSubmission::Completed(submission)),
            Err(MailboxError::OutcomeUnknown { .. }) => Ok(ControllerWorldSubmission::Pending(
                ControllerPendingReason::WorldOutcomeUnknown,
            )),
            Err(MailboxError::Unavailable) => Ok(ControllerWorldSubmission::Pending(
                ControllerPendingReason::WorldUnavailable,
            )),
            Err(MailboxError::Kernel(error)) => Err(ControllerError::World(error)),
        }
    }
}

/// The unpersisted Persona lane (PA-Q3 A): Projector then Persona for one
/// decision opportunity, or Projector alone to narrate the player's own view.
/// It holds no `ControllerWorkStore` and writes no work row — a restart
/// mid-turn repeats the two inferences, and the returned, receipt-bound
/// `PersonaTurn` is persisted by its caller (Dungeon's own turn record, Cut
/// 8), not by this type. One owner for turn state.
pub struct PersonaLane {
    mailbox: ControllerPort,
    inference: Arc<dyn InferencePort>,
    projector_model: String,
    persona_model: String,
}

impl PersonaLane {
    pub fn new(
        mailbox: ControllerPort,
        inference: Arc<dyn InferencePort>,
        projector_model: String,
        persona_model: String,
    ) -> Result<Self, ControllerOpenError> {
        if !canonical_model(&projector_model) || !canonical_model(&persona_model) {
            return Err(ControllerOpenError::InvalidModels);
        }
        Ok(Self {
            mailbox,
            inference,
            projector_model,
            persona_model,
        })
    }

    fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, ControllerError> {
        prepare_inference(&self.inference, request)
    }

    async fn infer(&self, request: PreparedInference) -> Result<InferenceOutput, ControllerError> {
        run_inference(&self.inference, request).await
    }

    /// PA.f41: refuses unless the caller's opportunity equals the snapshot's
    /// own issued copy exactly — world id, revision, affordance ids, digest,
    /// all of it — and returns the kernel's copy. `select_one` (shared with
    /// `ControllerRunner` above) deliberately substitutes the caller's own
    /// bound value into the result so a persisted run can resubmit the exact
    /// opportunity it bound; this lane persists no run to resubmit, so that
    /// substitution would instead let a caller-forged opportunity — a fresh
    /// world id, a bogus revision, a narrowed affordance list — pass through
    /// unexamined the moment `select_scope` matched it on scope and digest
    /// alone, and land in the `PersonaTurnBinding` `turn` records.
    async fn select(
        &self,
        exact_opportunity: &DecisionOpportunity,
    ) -> Result<SelectedDecision, ControllerError> {
        let snapshot = snapshot_for_selection(&self.mailbox).await?;
        let selected = select_scope(&snapshot, exact_opportunity, true)?;
        if selected.opportunity != *exact_opportunity {
            return Err(ControllerError::OpportunityMismatch);
        }
        Ok(selected)
    }

    /// Projector then Persona over one selected subject. The Persona's input
    /// is exactly the Projector's own prose (invariant 2, P6.1): both requests
    /// are built by the same free functions `run_narrative` builds them with,
    /// so this lane cannot hand either prompt anything but the subject's own
    /// rendered slice. A retired subject holds no live opportunity (its
    /// controller mode is `None`, Cut 4), so `select` already refuses it with
    /// `NoOpportunity` before any inference runs.
    pub async fn turn(
        &self,
        command_id: CommandId,
        opportunity: &DecisionOpportunity,
    ) -> Result<PersonaTurn, ControllerError> {
        if opportunity.controller_mode != ControllerMode::NarrativePersona {
            return Err(ControllerError::NoOpportunity {
                expected: ControllerMode::NarrativePersona,
            });
        }
        let selected = self.select(opportunity).await?;
        let projector = build_projector_invocation(
            |request| self.prepare(request),
            command_id,
            &self.projector_model,
            &selected,
        )?;
        let projector_output = self.infer(projector.invocation).await?;
        let (lived_stream, projector_receipt) =
            projector_output.prose_only(InferencePurpose::Projector)?;
        let persona_invocation = build_persona_invocation(
            |request| self.prepare(request),
            command_id,
            &self.persona_model,
            &projector.identity,
            &lived_stream,
            &projector.guidance,
        )?;
        let persona_output = self.infer(persona_invocation).await?;
        let (persona_prose, persona_receipt) =
            persona_output.prose_only(InferencePurpose::Persona)?;
        // The kernel's own copy, not the caller's `opportunity` parameter
        // (PA.f41): `select` above already proved the two equal, but the
        // binding is built from `selected.opportunity` so a divergent future
        // `select` cannot silently let a caller's forged fields back in here.
        record_persona_turn(
            &selected.opportunity,
            projector_receipt,
            persona_receipt,
            persona_prose,
        )
    }

    /// One call for a room's onlookers: every named Persona reacts to the same
    /// moment, each from its own selected slice and only that, in a single
    /// inference over the Persona model. It stands in for one Persona turn per
    /// onlooker where the table wants the room to react without paying for each
    /// separately. Each result is an ordinary `PersonaTurn` (the Projector stage
    /// is skipped, so its receipt is the call's own), lowered by the caller
    /// exactly as a `turn` is. The sections are split on a header line the
    /// prompt itself names, which is framing and not a reading of meaning; a
    /// person the reply leaves out stays silent.
    pub async fn gestalt(
        &self,
        command_id: CommandId,
        opportunities: &[DecisionOpportunity],
    ) -> Result<Vec<PersonaTurn>, ControllerError> {
        let mut selected = Vec::with_capacity(opportunities.len());
        for opportunity in opportunities {
            if opportunity.controller_mode != ControllerMode::NarrativePersona {
                return Err(ControllerError::NoOpportunity {
                    expected: ControllerMode::NarrativePersona,
                });
            }
            selected.push(self.select(opportunity).await?);
        }
        let mut handles = std::collections::BTreeSet::new();
        for person in &selected {
            let handle = handle_for(person.subject.id);
            if !handles.insert(handle.clone()) {
                return Err(ControllerError::DuplicateGestaltHandle { handle });
            }
        }
        let Some(first) = selected.first() else {
            return Ok(Vec::new());
        };
        let mut blocks = String::new();
        for person in &selected {
            blocks.push_str(&format!(
                "=== {handle}: {label} ===\nWho you are:\n{identity}\n\nWhere you stand:\n{context}\n\nWhat you have seen and heard (rows marked new are the most recent):\n{stimulus}\n\n",
                handle = handle_for(person.subject.id),
                label = person.subject.label,
                identity = person.persona_identity(),
                context = person.projector_context()?,
                stimulus = person.visible_stimulus()?,
            ));
        }
        let prompt = format!(
            "Several people stand in one room as something just happened. Below, each person's own view of the moment, and nothing of what anyone else thinks. For each person in turn, be that person and respond only from what their own view establishes: they may speak, react with a look or a movement, act, or stay silent. Do not give anyone a temperament, history or turn of phrase their view did not give them; do not let one person know another's mind; do not announce an outside consequence as already accomplished.\n\nVoice and setting guidance:\n{guidance}\n\n{blocks}Write one section per person, in the order above. Begin each section with its header line exactly as written above (`=== handle: name ===`), then that person's natural response in first-person prose, at most {budget} words each; for a person who does nothing, write only `Silent.` under their header. Return only the sections.",
            guidance = first.snapshot.guidance(),
            budget = PERSONA_WORD_BUDGET,
        );
        let request = text_request(
            command_id,
            InferencePurpose::Persona,
            &self.persona_model,
            "Write each person's own response to the moment, in the sections the user message names. Return only those sections.",
            prompt,
            3_000,
        )?;
        let output = self.infer(self.prepare(request)?).await?;
        let (reply, receipt) = output.prose_only(InferencePurpose::Persona)?;
        let headers: Vec<String> = selected
            .iter()
            .map(|person| format!("=== {}:", handle_for(person.subject.id)))
            .collect();
        let mut turns = Vec::with_capacity(selected.len());
        for (index, person) in selected.iter().enumerate() {
            let prose = reply
                .find(&headers[index])
                .map(|at| {
                    let after = at + headers[index].len();
                    let start = reply[after..].find('\n').map_or(reply.len(), |rel| after + rel);
                    let end = headers
                        .iter()
                        .filter_map(|other| reply[start..].find(other.as_str()).map(|rel| start + rel))
                        .min()
                        .unwrap_or(reply.len());
                    reply[start..end].trim().to_owned()
                })
                .filter(|prose| !prose.is_empty())
                .unwrap_or_else(|| "Silent.".to_owned());
            turns.push(record_persona_turn(
                &person.opportunity,
                receipt.clone(),
                receipt.clone(),
                prose,
            )?);
        }
        Ok(turns)
    }

    /// The player's own view: the storyteller over the player's own selected
    /// slice, in second person. Not the Persona lane's Projector, whose
    /// lived stream is written from inside a person (Q11, P6.3).
    pub async fn narrate(
        &self,
        command_id: CommandId,
        opportunity: &DecisionOpportunity,
        player_turn: &str,
    ) -> Result<String, ControllerError> {
        if opportunity.controller_mode != ControllerMode::Human {
            return Err(ControllerError::NoOpportunity {
                expected: ControllerMode::Human,
            });
        }
        let selected = self.select(opportunity).await?;
        let narrator = build_narrator_invocation(
            |request| self.prepare(request),
            command_id,
            &self.projector_model,
            &selected,
            player_turn,
        )?;
        let narrator_output = self.infer(narrator).await?;
        let (narration, _receipt) = narrator_output.prose_only(InferencePurpose::Projector)?;
        Ok(narration)
    }
}

/// How many incumbents an institution's view carries.
const MEMBERS_DIGEST_CAP: usize = 6;

#[derive(Clone)]
struct SelectedDecision {
    snapshot: WorldSnapshot,
    subject: SubjectSnapshot,
    opportunity: DecisionOpportunity,
    /// The entries this opportunity grants, in `AffordanceId` order. Every
    /// model-facing surface is a projection of exactly this list.
    granted: Vec<AffordanceSnapshot>,
}

impl SelectedDecision {
    /// What a Persona may know about itself: its own state, by label and never
    /// by id. Another subject is named only where this subject's own
    /// components bind them to it (a creditor, an employer, a forum, a
    /// dependency); a person knows whom they owe. Ids, digests, revisions, and
    /// every other subject's state stay out, which the leak tests pin. Before
    /// this renderer carried the life the seed authored, a seeded person was
    /// projected from a name, a clock, and permission to speak, and said so.
    fn projector_context(&self) -> Result<String, ControllerError> {
        serde_json::to_string_pretty(&json!({
            "world": {
                "title": self.snapshot.title,
            },
            "subject": {
                "label": self.subject.label,
                "kind": self.subject.kind,
                "place": self.place_label(self.subject.position),
            },
            "now": self.snapshot.now,
            "permission": catalog_permissions(&self.granted),
            "present": self.present_labels(),
            "material": self.projector_material(),
            "routes": self.projector_routes(),
            "holdings": self.projector_holdings(),
            "dependencies": self.projector_dependencies(),
            "authority": self.projector_authority(),
            "offices_held": self.projector_offices(&self.subject.offices_held),
            "offices_granted": self.projector_offices(&self.subject.offices_granted),
            "redress": self.projector_redress(),
            "commitments": self.projector_commitments(),
            "pressures": self.projector_pressures(),
            "regard": self.projector_regard(),
        }))
        .map_err(|error| ControllerError::Serialization(error.to_string()))
    }

    /// What the storyteller may know of the player's surroundings, all from
    /// this subject's own slice: the place, who stands in it, and each open way
    /// out of it with the place it leads to. Who stands beyond an exit is
    /// another subject's position and stays out.
    fn narrator_context(&self) -> Result<String, ControllerError> {
        // Facts, not a form: a field the player has nothing under is left out
        // rather than printed empty, so the storyteller has no blank to read
        // aloud. The clock is a count of fictional minutes and the permission
        // map is a menu of affordance kinds; neither is something a person in
        // the scene would say, so neither is handed over.
        let fields = [
            ("world", json!(self.snapshot.title)),
            ("player", json!(self.subject.label)),
            ("place", json!(self.place_label(self.subject.position))),
            ("present", Value::Array(self.present_labels())),
            ("exits", Value::Array(self.narrator_exits())),
            ("material", self.projector_material()),
            ("holdings", Value::Array(self.projector_holdings())),
            ("dependencies", Value::Array(self.projector_dependencies())),
            ("authority", Value::Array(self.projector_authority())),
            ("offices_held", Value::Array(self.projector_offices(&self.subject.offices_held))),
            ("offices_granted", Value::Array(self.projector_offices(&self.subject.offices_granted))),
            ("redress", Value::Array(self.projector_redress())),
            ("commitments", Value::Array(self.projector_commitments())),
            ("pressures", Value::Array(self.projector_pressures())),
            ("regard", Value::Array(self.narrator_regard())),
        ];
        let present: serde_json::Map<String, Value> = fields
            .into_iter()
            .filter(|(_, value)| !is_blank_fact(value))
            .map(|(name, value)| (name.to_owned(), value))
            .collect();
        serde_json::to_string_pretty(&Value::Object(present))
            .map_err(|error| ControllerError::Serialization(error.to_string()))
    }

    /// What one derived opinion rests on, as the clauses every reader of it
    /// shares. A rumour's own words are named only if this view's subject
    /// holds the fact, which the kernel already required for it to count.
    fn regard_because(&self, held: &crate::OpinionSnapshot) -> Vec<String> {
        held.causes
            .iter()
            .map(|cause| {
                crate::attitude::describe_cause(cause, |fact| {
                    self.snapshot
                        .facts
                        .iter()
                        .find(|entry| entry.id == fact)
                        .map(|entry| entry.statement.as_str().to_owned())
                })
            })
            .collect()
    }

    /// This subject's own standing grudges, fondnesses and prejudices as it
    /// carries them: how it holds each party and what that rests on. The
    /// kernel derived the number and the causes; this only words them.
    fn projector_regard(&self) -> Vec<Value> {
        self.subject
            .opinions
            .iter()
            .map(|held| {
                json!({
                    "of": self.subject_label(held.toward),
                    "you_regard_them_with": crate::attitude::regard_word(held.total),
                    "strength": held.total,
                    "because": self.regard_because(held),
                })
            })
            .collect()
    }

    /// How each person standing with the player holds the player, from the
    /// same derived opinion their own Persona is given, so the storyteller
    /// renders the attitude the world committed and invents none.
    fn narrator_regard(&self) -> Vec<Value> {
        let Some(here) = self.subject.position else {
            return Vec::new();
        };
        self.snapshot
            .subjects
            .iter()
            .filter(|other| other.id != self.subject.id && other.position == Some(here))
            .filter_map(|other| {
                let held = other.opinions.iter().find(|held| held.toward == self.subject.id)?;
                Some(json!({
                    "who": other.label,
                    "regards_the_player_with": crate::attitude::regard_word(held.total),
                    "strength": held.total,
                    "because": self.regard_because(held),
                }))
            })
            .collect()
    }

    /// The open routes that leave the subject's place, with where each leads.
    fn narrator_exits(&self) -> Vec<Value> {
        let Some(here) = self.subject.position else {
            return Vec::new();
        };
        self.subject
            .components
            .routes
            .keys()
            .filter_map(|edge_id| self.snapshot.routes.iter().find(|route| route.id == *edge_id))
            .filter(|route| route.from == here && route.open)
            .map(|route| {
                let mut exit = json!({
                    "label": route.label,
                    "leads_to": self.place_label(Some(route.to)),
                });
                // An ordinary public way needs no remark; only a restricted
                // one is a fact about the way. Its cost is a number the
                // storyteller has no business reciting, so it is not handed over.
                if !matches!(route.access, crate::patch::AccessKind::Public) {
                    exit["access"] = json!(route.access);
                }
                exit
            })
            .collect()
    }

    /// Who else stands in this subject's own place, by label. The same reach
    /// a speech audience is derived from, so a person sees the people in the
    /// room it speaks into. Position elsewhere stays out: that is another
    /// subject's state.
    fn present_labels(&self) -> Vec<Value> {
        let Some(here) = self.subject.position else {
            return Vec::new();
        };
        self.snapshot
            .subjects
            .iter()
            .filter(|other| other.id != self.subject.id && other.position == Some(here))
            .map(|other| Value::String(other.label.clone()))
            .collect()
    }

    /// The subject's own lived meaning, with reads resolved to labels: a read
    /// is this subject's own component, so the party it names is bound to it.
    fn projector_material(&self) -> Value {
        match &self.subject.material {
            None => Value::Null,
            Some(material) => json!({
                "values": material.values.iter().map(Statement::as_str).collect::<Vec<_>>(),
                "voice": material.voice.as_str(),
                "memories": material.memories.iter().map(Statement::as_str).collect::<Vec<_>>(),
                "reads": material
                    .reads
                    .iter()
                    .map(|(other, read)| json!({"of": self.subject_label(*other), "read": read.as_str()}))
                    .collect::<Vec<_>>(),
            }),
        }
    }

    /// "Who you are", for the Persona: the label, then the voice and values
    /// the seed authored, as prose. With no material it is the label alone,
    /// and the prompt says to invent nothing beyond it.
    fn persona_identity(&self) -> String {
        let mut identity = self.subject.label.clone();
        if let Some(material) = &self.subject.material {
            identity.push_str(&format!("\nHow you speak: {}", material.voice.as_str()));
            if !material.values.is_empty() {
                identity.push_str("\nWhat you hold to:");
                for value in &material.values {
                    identity.push_str(&format!("\n- {}", value.as_str()));
                }
            }
        }
        identity
    }

    fn place_label(&self, place: Option<EntityId>) -> Value {
        place
            .and_then(|id| self.snapshot.places.iter().find(|candidate| candidate.id == id))
            .map_or(Value::Null, |place| Value::String(place.label.clone()))
    }

    fn resource_label(&self, resource: EntityId) -> Value {
        self.snapshot
            .resources
            .iter()
            .find(|candidate| candidate.id == resource)
            .map_or(Value::Null, |resource| Value::String(resource.label.clone()))
    }

    fn subject_label(&self, subject: SubjectId) -> Value {
        self.snapshot
            .subjects
            .iter()
            .find(|candidate| candidate.id == subject)
            .map_or(Value::Null, |subject| Value::String(subject.label.clone()))
    }

    fn route_label(&self, route: EdgeId) -> Value {
        self.snapshot
            .routes
            .iter()
            .find(|candidate| candidate.id == route)
            .map_or(Value::Null, |route| Value::String(route.label.clone()))
    }

    fn projector_routes(&self) -> Vec<Value> {
        self.subject
            .components
            .routes
            .keys()
            .filter_map(|edge_id| self.snapshot.routes.iter().find(|route| route.id == *edge_id))
            .map(|route| {
                json!({
                    "label": route.label,
                    "from": self.place_label(Some(route.from)),
                    "to": self.place_label(Some(route.to)),
                    "access": route.access,
                    "cost": route.cost,
                    "open": route.open,
                })
            })
            .collect()
    }

    fn projector_holdings(&self) -> Vec<Value> {
        self.subject
            .components
            .holdings
            .iter()
            .map(|(resource, quantity)| {
                json!({"label": self.resource_label(*resource), "quantity": quantity})
            })
            .collect()
    }

    fn projector_dependencies(&self) -> Vec<Value> {
        self.subject
            .components
            .dependencies
            .iter()
            .map(|target| match target {
                DependencyTarget::Resource(id) => {
                    json!({"kind": "resource", "label": self.resource_label(*id)})
                }
                DependencyTarget::Route(id) => json!({"kind": "route", "label": self.route_label(*id)}),
                DependencyTarget::Subject(id) => {
                    json!({"kind": "subject", "label": self.subject_label(*id)})
                }
            })
            .collect()
    }

    /// Kind and the shape of the ground, never the ground's name: a jurisdiction
    /// may cover places and subjects this subject has never heard of.
    fn projector_authority(&self) -> Vec<Value> {
        self.subject
            .components
            .authority
            .iter()
            .map(Self::projector_grant)
            .collect()
    }

    fn projector_grant(grant: &AuthorityGrant) -> Value {
        let over = match grant.over {
            super::patch::AuthorityTarget::Subject(_) => "a subject",
            super::patch::AuthorityTarget::PlaceSubtree(_) => "a place and everything in it",
        };
        json!({"kind": grant.kind, "over": over})
    }

    fn projector_offices(&self, offices: &[OfficeSnapshot]) -> Vec<Value> {
        offices
            .iter()
            .map(|office| {
                json!({
                    "institution": self.subject_label(office.institution),
                    "office": office.office,
                    "held": office.incumbent.is_some(),
                    "authority": office.authority.iter().map(Self::projector_grant).collect::<Vec<_>>(),
                })
            })
            .collect()
    }

    fn projector_redress(&self) -> Vec<Value> {
        self.subject
            .redress
            .iter()
            .map(|forum| json!({"grievance": forum.grievance, "forum": self.subject_label(forum.forum)}))
            .collect()
    }

    /// Own promises. The counterparty is named because the promise is this
    /// subject's own; the key is not, because it is a command id.
    fn projector_commitments(&self) -> Vec<Value> {
        self.subject
            .commitments
            .iter()
            .map(|commitment| {
                // Time, named as time: a bare `due` of 1000 was read as a sum of
                // money on the road, and 20160 as "fourteen days" only by luck.
                json!({
                    "kind": commitment.kind,
                    "promise": commitment.statement.as_str(),
                    "counterparty": commitment.counterparty.map_or(Value::Null, |id| self.subject_label(id)),
                    "due_in_minutes": commitment.due.0.saturating_sub(self.snapshot.now.0),
                    "period_minutes": commitment.period,
                    "past_due": commitment.past_due,
                })
            })
            .collect()
    }

    /// Pressure on self, by what presses: an own promise past due, a
    /// dependency that is unavailable, or another party, named only if this
    /// subject already owes them something.
    fn projector_pressures(&self) -> Vec<Value> {
        self.subject
            .pressures
            .iter()
            .map(|pressure| {
                let source = match pressure.source {
                    super::patch::PressureSource::Commitment { key, .. } => {
                        let promise = self
                            .subject
                            .commitments
                            .iter()
                            .find(|commitment| commitment.key == key);
                        json!({
                            "from": "own promise past due",
                            "kind": promise.map(|commitment| commitment.kind),
                            "overdue_by_minutes": promise
                                .map(|commitment| self.snapshot.now.0.saturating_sub(commitment.due.0)),
                        })
                    }
                    super::patch::PressureSource::Dependency(target) => match target {
                        DependencyTarget::Resource(id) => {
                            json!({"from": "unavailable dependency", "label": self.resource_label(id)})
                        }
                        DependencyTarget::Route(id) => {
                            json!({"from": "unavailable dependency", "label": self.route_label(id)})
                        }
                        DependencyTarget::Subject(id) => {
                            json!({"from": "unavailable dependency", "label": self.subject_label(id)})
                        }
                    },
                    super::patch::PressureSource::Subject(id) => {
                        let bound = self
                            .subject
                            .commitments
                            .iter()
                            .any(|commitment| commitment.counterparty == Some(id));
                        json!({
                            "from": "another party",
                            "label": if bound { self.subject_label(id) } else { Value::Null },
                        })
                    }
                };
                json!({"source": source, "magnitude": pressure.magnitude})
            })
            .collect()
    }

    fn typed_view(&self) -> Result<String, ControllerError> {
        let mut view = json!({
            "world": {
                "title": self.snapshot.title,
                "revision": self.snapshot.revision,
                "state_digest": self.snapshot.state_digest,
            },
            "subject": {
                "id": self.subject.id,
                "label": self.subject.label,
                "kind": self.subject.kind,
                "place": self.typed_place(),
            },
            "permission": catalog_permissions(&self.granted),
            "routes": self.typed_routes(),
            "holdings": self.typed_holdings(),
            "dependencies": self.typed_dependencies(),
            "authority": self.typed_authority(),
            "offices_held": Self::typed_offices(&self.subject.offices_held),
            "offices_granted": Self::typed_offices(&self.subject.offices_granted),
            "redress": self.typed_redress(),
            "knowledge": self.typed_knowledge(),
            "channels": self.typed_channels(),
            "now": self.snapshot.now,
            "commitments": self.typed_commitments(),
            "pressures": self.typed_pressures(),
            "material": self.subject.material,
        });
        // Cells carry no hierarchy, so an institution cannot know whether its
        // node is closed: every institution's view carries its members digest.
        if self.subject.kind == SubjectKind::Institution {
            view["members"] = Value::Array(self.typed_members());
        }
        serde_json::to_string_pretty(&view)
            .map_err(|error| ControllerError::Serialization(error.to_string()))
    }

    /// The seats this institution constitutes, so it acts for its members
    /// knowingly: at most `MEMBERS_DIGEST_CAP` incumbents of its own offices,
    /// in the opportunity order the kernel already owns (pressure, then
    /// attention debt, then id), each with the state this institution is party
    /// to and nothing else. A member's knowledge, opinions and persona material
    /// are never read; a commitment or pressure naming a third party never
    /// enters. A position shows only where it lies under a place this
    /// institution holds a grant over.
    fn typed_members(&self) -> Vec<Value> {
        let institution = self.subject.id;
        let mut seats: BTreeMap<SubjectId, Vec<&super::patch::OfficeName>> = BTreeMap::new();
        for office in &self.subject.offices_granted {
            if let Some(incumbent) = office.incumbent.filter(|incumbent| *incumbent != institution) {
                seats.entry(incumbent).or_default().push(&office.office);
            }
        }
        let rank = |member: SubjectId| {
            self.snapshot
                .opportunities
                .iter()
                .position(|opportunity| opportunity.scope.subject_id == member)
                .unwrap_or(usize::MAX)
        };
        let mut members: Vec<(&SubjectSnapshot, Vec<&super::patch::OfficeName>)> = seats
            .into_iter()
            .filter_map(|(id, offices)| {
                let member = self.snapshot.subjects.iter().find(|candidate| candidate.id == id)?;
                (!member.retired).then_some((member, offices))
            })
            .collect();
        members.sort_by_key(|(member, _)| (rank(member.id), member.id));
        members.truncate(MEMBERS_DIGEST_CAP);
        let roots: Vec<EntityId> = self
            .subject
            .components
            .authority
            .iter()
            .filter_map(|grant| match grant.over {
                super::patch::AuthorityTarget::PlaceSubtree(root) => Some(root),
                super::patch::AuthorityTarget::Subject(_) => None,
            })
            .collect();
        members
            .into_iter()
            .map(|(member, offices)| {
                let place = member.position.filter(|place| {
                    roots.iter().any(|root| {
                        super::elaboration::snapshot_covers_place(&self.snapshot, *root, *place)
                    })
                });
                let owed_to_us = member
                    .commitments
                    .iter()
                    .filter(|commitment| commitment.counterparty == Some(institution))
                    .map(|commitment| ("to_institution", commitment));
                let owed_to_them = self
                    .subject
                    .commitments
                    .iter()
                    .filter(|commitment| commitment.counterparty == Some(member.id))
                    .map(|commitment| ("from_institution", commitment));
                let commitments: Vec<Value> = owed_to_us
                    .chain(owed_to_them)
                    .map(|(direction, commitment)| {
                        json!({
                            "direction": direction,
                            "kind": commitment.kind,
                            "statement": commitment.statement.as_str(),
                            "due": commitment.due,
                            "past_due": commitment.past_due,
                        })
                    })
                    .collect();
                let pressures: Vec<Value> = member
                    .pressures
                    .iter()
                    .filter(|pressure| match pressure.source {
                        super::patch::PressureSource::Subject(source)
                        | super::patch::PressureSource::Commitment { subject: source, .. } => {
                            source == institution
                        }
                        super::patch::PressureSource::Dependency(_) => false,
                    })
                    .map(|pressure| json!({"source": pressure.source, "magnitude": pressure.magnitude}))
                    .collect();
                json!({
                    "id": member.id,
                    "label": member.label,
                    "offices": offices,
                    "place": place.map(|place| self.typed_place_of(place)),
                    "commitments": commitments,
                    "pressures": pressures,
                })
            })
            .collect()
    }

    fn typed_place_of(&self, place: EntityId) -> Value {
        self.snapshot
            .places
            .iter()
            .find(|candidate| candidate.id == place)
            .map_or(Value::Null, |place| json!({"id": place.id, "label": place.label}))
    }

    /// The acting subject's own promises. IDs, not labels: resolving a
    /// counterparty's name is a `Knowledge` question.
    fn typed_commitments(&self) -> Vec<Value> {
        self.subject
            .commitments
            .iter()
            .map(|commitment| {
                json!({
                    "key": commitment.key,
                    "kind": commitment.kind,
                    "statement": commitment.statement.as_str(),
                    "counterparty": commitment.counterparty,
                    "due": commitment.due,
                    "period": commitment.period,
                    "past_due": commitment.past_due,
                })
            })
            .collect()
    }

    /// Pressure on self. Pressure this subject sources is another subject's
    /// state and never enters: the actor already sees the commitment that
    /// produced it.
    fn typed_pressures(&self) -> Vec<Value> {
        self.subject
            .pressures
            .iter()
            .map(|pressure| json!({"source": pressure.source, "magnitude": pressure.magnitude}))
            .collect()
    }

    /// The acting subject's own jurisdictions, with no label resolved for
    /// anything inside a target: a jurisdiction may name places and subjects
    /// this subject has never heard of, and label resolution is a `Knowledge`
    /// question. Nothing here marks whether a jurisdiction is occupied.
    fn typed_authority(&self) -> Vec<Value> {
        self.subject
            .components
            .authority
            .iter()
            .map(Self::typed_grant)
            .collect()
    }

    fn typed_grant(grant: &AuthorityGrant) -> Value {
        json!({"kind": grant.kind, "over": grant.over})
    }

    /// The offices this subject occupies, and — for an institution — the
    /// offices it grants. No global office gazetteer, and no other subject's
    /// grants.
    fn typed_offices(offices: &[OfficeSnapshot]) -> Vec<Value> {
        offices
            .iter()
            .map(|office| {
                json!({
                    "institution": office.institution,
                    "office": office.office,
                    "incumbent": office.incumbent,
                    "authority": office.authority.iter().map(Self::typed_grant).collect::<Vec<_>>(),
                })
            })
            .collect()
    }

    /// The forums this subject may petition. Standing is not carried: a subject
    /// learns that it may bring a grievance, not the boundary of everyone
    /// else's standing.
    fn typed_redress(&self) -> Vec<Value> {
        self.subject
            .redress
            .iter()
            .map(|forum| json!({"grievance": forum.grievance, "forum": forum.forum}))
            .collect()
    }

    /// Only the acting subject's own place, so the typed surface carries what a
    /// precondition reads and not a world gazetteer.
    fn typed_place(&self) -> Value {
        self.subject
            .position
            .and_then(|place| {
                self.snapshot
                    .places
                    .iter()
                    .find(|candidate| candidate.id == place)
            })
            .map_or(
                Value::Null,
                |place| json!({"id": place.id, "label": place.label}),
            )
    }

    /// The routes incident to that place, named by the kernel rather than
    /// recomputed here: the same set the scope digest reads, because both come
    /// from the one `scope_components` derivation.
    fn typed_routes(&self) -> Vec<Value> {
        self.subject
            .components
            .routes
            .keys()
            .filter_map(|edge_id| {
                self.snapshot
                    .routes
                    .iter()
                    .find(|route| route.id == *edge_id)
            })
            .map(|route| {
                json!({
                    "id": route.id,
                    "label": route.label,
                    "from": route.from,
                    "to": route.to,
                    "access": route.access,
                    "cost": route.cost,
                    "open": route.open,
                })
            })
            .collect()
    }

    /// Only the acting subject's own holdings. No other subject's, and no
    /// resource gazetteer: labels are resolved for what this subject holds and
    /// for nothing else.
    fn typed_holdings(&self) -> Vec<Value> {
        self.subject
            .components
            .holdings
            .iter()
            .map(|(resource, quantity)| {
                let label = self
                    .snapshot
                    .resources
                    .iter()
                    .find(|candidate| candidate.id == *resource)
                    .map(|candidate| candidate.label.clone());
                json!({"id": resource, "label": label, "quantity": quantity})
            })
            .collect()
    }

    /// The acting subject's dependencies, with no label and no target state. A
    /// target's label would name places, routes, or subjects this subject may
    /// not know, and a dependency on a closed route appears here unmarked: the
    /// crisis is the world's to derive, not this view's to editorialize.
    fn typed_dependencies(&self) -> Vec<Value> {
        self.subject
            .components
            .dependencies
            .iter()
            .map(|target| match target {
                DependencyTarget::Resource(id) => {
                    json!({"target_kind": "resource", "target_id": id})
                }
                DependencyTarget::Route(id) => json!({"target_kind": "route", "target_id": id}),
                DependencyTarget::Subject(id) => {
                    json!({"target_kind": "subject", "target_id": id})
                }
            })
            .collect()
    }

    fn visible_stimulus(&self) -> Result<String, ControllerError> {
        serde_json::to_string_pretty(&self.projector_knowledge())
            .map_err(|error| ControllerError::Serialization(error.to_string()))
    }

    /// The acting subject's own knowledge, and nothing else. A subject perceives
    /// a speech act or a visible act if and only if it holds `Knowledge` of that
    /// act's fact, so this is a renderer over one kernel-derived field rather
    /// than a walk that decides reach a second time. Confidence reaches the
    /// Projector as prose uncertainty, which makes the prompt's instruction a
    /// description of the surface instead of its enforcement. A seen row is the
    /// actor's own sentence; the reading of it is this subject's to make.
    fn projector_knowledge(&self) -> Vec<Value> {
        self.subject
            .knowledge
            .iter()
            .map(|entry| {
                let (how, by) = match self.perceived_from(entry) {
                    Perceived::Said { by } => ("said", Value::String(by)),
                    Perceived::Seen { by } => ("seen_doing", Value::String(by)),
                    Perceived::Known => ("known", Value::Null),
                };
                // The recency marker: strictly after the subject's own last
                // exercised decision, so a subject that never acted
                // (`last_acted_at` is `None`) sees every row it holds as new,
                // and the subject's own acting revision is not itself new.
                // `acquired_at` is written by every knowledge writer (PA.f44),
                // unlike `minted_at`, which a patch, a seed, or a ruling never
                // sets, so this marker sees rows those writers land too.
                let new = match self.subject.last_acted_at {
                    None => true,
                    Some(acted_at) => entry.acquired_at > acted_at,
                };
                json!({
                    "how": how,
                    "by": by,
                    "certainty": entry.confidence,
                    "text": entry.statement.as_str(),
                    "new": new,
                })
            })
            .collect()
    }

    /// Attribution comes from the perceiver's own knowledge, never from an
    /// event scope: a subject that holds a fact it was never told or shown sees
    /// the statement with no author, because it knows the thing and not the
    /// act. A label is resolved only for a subject that spoke to, or was seen
    /// by, this one.
    fn perceived_from(&self, entry: &KnowledgeSnapshot) -> Perceived {
        let label = |id: SubjectId| {
            self.snapshot
                .subjects
                .iter()
                .find(|subject| subject.id == id)
                .map(|subject| subject.label.clone())
        };
        match entry.source {
            KnowledgeSource::Told { by, .. } => label(by).map_or(Perceived::Known, |by| Perceived::Said { by }),
            KnowledgeSource::Seen { by } => label(by).map_or(Perceived::Known, |by| Perceived::Seen { by }),
            KnowledgeSource::Witnessed | KnowledgeSource::Evidenced => Perceived::Known,
        }
    }

    /// Everything said or shown to *this* subject since the turn's bound
    /// revision. Read from `self.subject` and never from
    /// `self.snapshot.subjects`: a delta rendered from the snapshot's subject
    /// list would leak a neighbour's state and no type would stop it.
    fn overheard_since(&self, revision: u64) -> Vec<Overheard> {
        self.subject
            .knowledge
            .iter()
            .filter(|row| row.minted_at.is_some_and(|at| at > revision))
            .map(|row| Overheard {
                from: self.perceived_from(row),
                statement: row.statement.clone(),
                confidence: row.confidence,
            })
            .collect()
    }

    fn typed_knowledge(&self) -> Vec<Value> {
        self.subject
            .knowledge
            .iter()
            .map(|entry| {
                json!({
                    "fact": entry.fact,
                    "statement": entry.statement.as_str(),
                    "standing": match entry.standing {
                        FactStandingView::Canonical => json!({"standing": "canonical"}),
                        FactStandingView::Claimed { by } => {
                            json!({"standing": "claimed", "by": by})
                        }
                        // A ruled fact is never actually stored on a
                        // subject-facing knowledge row (`snapshot` collapses
                        // it at construction), but this arm keeps the typed
                        // view's own promise explicit rather than relying
                        // only on the upstream collapse: a subject cannot
                        // tell a ruling from an ordinarily canonical fact.
                        FactStandingView::Ruled => json!({"standing": "canonical"}),
                    },
                    "confidence": entry.confidence,
                    "source": entry.source,
                    "minted_at": entry.minted_at,
                })
            })
            .collect()
    }

    /// Only the channels this subject controls, by id. Who else is in reach is a
    /// question about other subjects, so no reach set is carried.
    fn typed_channels(&self) -> Vec<Value> {
        self.subject
            .components
            .controls
            .keys()
            .map(|channel| json!({"id": channel}))
            .collect()
    }
}

const OVERTAKEN_DETAIL: &str =
    "the intent this prose carried was overtaken before it could take effect";

/// The interruption section, appended verbatim to the interpreter prompt the
/// first lowering used.
///
/// It takes values, not a snapshot, so a neighbour's state is not reachable from
/// here: the whole-snapshot leak is a compile error rather than a review note.
/// What a subject may be shown is exactly (1) that one of its *own* scope
/// components differs, by the name of the field's meaning and with no value, id,
/// count, or actor; (2) that the set of affordances its opportunity grants
/// differs, in the same terms; and (3) every statement told to it since its
/// turn's bound revision, with a speaker only where the row's source is a
/// telling. (1) and (2) are anonymous by construction — no component of a scope
/// names an actor — and (3) is attributable because `fan_out` already decided
/// the subject may hold that row.
fn interruption_section(
    before: &ScopeComponents,
    bound: &DecisionOpportunity,
    interruption: &Interruption,
    fresh: &DecisionOpportunity,
) -> String {
    let after = &interruption.components;
    let mut section = String::from(
        "\n\nInterrupted: the world moved after this turn's prose was written. The prose stands; what it can still mean may not.\n\nWhat changed in this person's own reach, with no author it could perceive:\n",
    );
    let moved = [
        (
            before.position != after.position,
            "- where this person stands changed\n",
        ),
        (
            before.routes != after.routes,
            "- a way out of here changed\n",
        ),
        (
            before.holdings != after.holdings,
            "- what this person holds changed\n",
        ),
        (
            before.dependencies != after.dependencies,
            "- what this person depends on changed\n",
        ),
        (
            before.authority != after.authority,
            "- what this person is authorized over changed\n",
        ),
        (
            before.delegated != after.delegated,
            "- an office this person holds changed\n",
        ),
        (
            before.knows != after.knows,
            "- what this person knows changed\n",
        ),
        (
            before.controls != after.controls,
            "- a channel this person controls changed\n",
        ),
        (
            before.commitments != after.commitments,
            "- what this person owes changed\n",
        ),
        (
            bound.affordance_ids != fresh.affordance_ids,
            "- what this person may attempt changed\n",
        ),
    ];
    // The block is never empty: the digest also binds each granted entry's
    // definition, so every named field can compare equal while the scope has
    // still moved.
    if moved.iter().any(|(differs, _)| *differs) {
        for (_, line) in moved.iter().filter(|(differs, _)| *differs) {
            section.push_str(line);
        }
    } else {
        section.push_str("- something in this person's reach changed that it cannot name\n");
    }
    if !interruption.overheard.is_empty() {
        section.push_str("\nWhat was said or done before this person since:\n");
        for row in &interruption.overheard {
            let confidence = confidence_name(row.confidence);
            let statement = row.statement.as_str();
            match &row.from {
                Perceived::Said { by } => {
                    section.push_str(&format!("- {by} said: \"{statement}\" ({confidence})\n"));
                }
                Perceived::Seen { by } => section.push_str(&format!(
                    "- {by}, seen doing: \"{statement}\" ({confidence})\n"
                )),
                Perceived::Known => section.push_str(&format!(
                    "- this person came to know, without being told: \"{statement}\" ({confidence})\n"
                )),
            }
        }
    }
    section
}

/// Confidence through its own serde name, so the prompt and the typed surface
/// spell it the same way.
fn confidence_name(confidence: Confidence) -> String {
    serde_json::to_value(confidence)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The narrative lane addresses the room and does nothing else, so it finds
/// its entry by kind name among the entries the kernel granted this
/// opportunity. A turn that only displays invokes the same entry with no
/// utterance: a silent act before the room is still an address.
fn speak_invocation(
    granted: &[AffordanceSnapshot],
    speech: Option<String>,
    display: Option<String>,
) -> Result<DecisionInvocation, ControllerError> {
    let entry = granted
        .iter()
        .find(|entry| entry.entry.kind.0 == SPEAK_KIND)
        .ok_or(ControllerError::SpeakUnavailable)?;
    let canonical = |text: String, what: &str| {
        Statement::new(text).ok_or_else(|| {
            ControllerError::Serialization(format!("Persona {what} is not canonical text"))
        })
    };
    Ok(DecisionInvocation {
        affordance: entry.id,
        bindings: Vec::new(),
        proposed: Vec::new(),
        speech: speech.map(|text| canonical(text, "utterance")).transpose()?,
        display: display.map(|text| canonical(text, "display")).transpose()?,
    })
}

fn narrative_invocation(
    checkpoint: &NarrativeCheckpoint,
) -> Result<DecisionInvocation, ControllerError> {
    let NarrativeCheckpoint::ReadyToSubmit {
        turn,
        interpreter_prompt,
        granted,
        completed,
        ..
    } = checkpoint
    else {
        return Err(ControllerError::Serialization(
            "Persona work is not ready to submit".into(),
        ));
    };
    let capture = derive_narrative_capture(turn, interpreter_prompt, completed)?;
    if !capture.addresses() {
        return Err(ControllerError::Serialization(
            "Persona work has no exact proposal span".into(),
        ));
    }
    let prose = turn.source_prose();
    speak_invocation(granted, capture.utterance(prose)?, capture.visible_act(prose)?)
}

fn operational_invocation(
    checkpoint: &OperationalCheckpoint,
) -> Result<DecisionInvocation, ControllerError> {
    let OperationalCheckpoint::ReadyToSubmit {
        agent_prompt,
        granted,
        completed,
        ..
    } = checkpoint
    else {
        return Err(ControllerError::Serialization(
            "operational work is not ready to submit".into(),
        ));
    };
    derive_operational_capture(agent_prompt, granted, completed)?
        .proposal
        .ok_or_else(|| {
            ControllerError::Serialization("operational work has no exact proposal".into())
        })
}

fn narrative_capture(
    report: &InterpretationReport<NarrativeProposal>,
    inference_receipts: Vec<String>,
) -> NarrativeCapture {
    // Prose order, not call order: the words are the person's, in the order
    // the person wrote them, whatever order the Interpreter cited them in.
    let ranges = |want: fn(&NarrativeProposal) -> bool| {
        let mut ranges: Vec<SourceRange> = report
            .proposals()
            .iter()
            .filter(|proposal| want(proposal.proposal()))
            .map(|proposal| SourceRange {
                start_byte: proposal.source().start_byte(),
                end_byte: proposal.source().end_byte(),
            })
            .collect();
        ranges.sort_by_key(|range| (range.start_byte, range.end_byte));
        ranges
    };
    NarrativeCapture {
        speech: ranges(|proposal| matches!(proposal, NarrativeProposal::Speak { .. })),
        display: ranges(|proposal| matches!(proposal, NarrativeProposal::Display { .. })),
        gaps: report
            .gaps()
            .iter()
            .map(|gap| TranslationGapSummary {
                kind: gap.kind(),
                source: SourceRange {
                    start_byte: gap.source().start_byte(),
                    end_byte: gap.source().end_byte(),
                },
                detail: gap.detail().to_owned(),
            })
            .collect(),
        finalization: report.finalization(),
        inference_receipts,
    }
}

fn completed_narrative(
    checkpoint: &NarrativeCheckpoint,
    submission: SubmissionDisposition,
) -> Result<NarrativeRun, ControllerError> {
    let (turn, interpreter_prompt, completed) = match checkpoint {
        NarrativeCheckpoint::ReadyToSubmit {
            turn,
            interpreter_prompt,
            completed,
            ..
        }
        | NarrativeCheckpoint::NoProposal {
            turn,
            interpreter_prompt,
            completed,
            ..
        } => (turn, interpreter_prompt, completed),
        _ => {
            return Err(ControllerError::Serialization(
                "completed Persona work is not terminal".into(),
            ));
        }
    };
    Ok(NarrativeRun::Completed(NarrativeDecision {
        turn: turn.clone(),
        capture: derive_narrative_capture(turn, interpreter_prompt, completed)?,
        submission,
    }))
}

fn narrative_pending(work: NarrativeCheckpoint, reason: ControllerPendingReason) -> NarrativeRun {
    NarrativeRun::Pending(NarrativePending { work, reason })
}

/// The terminal interruption. One rule for every un-re-lowerable interruption:
/// it ends the turn, it never becomes a world submission, and it is reported in
/// the gap vocabulary the model already owns rather than a new word.
fn overtaken(
    checkpoint: &NarrativeCheckpoint,
    fresh_scope_digest: Option<ScopeDigest>,
) -> Result<NarrativeRun, ControllerError> {
    let (turn, interpreter_prompt, completed, opportunity) = match checkpoint {
        NarrativeCheckpoint::ReadyToSubmit {
            turn,
            interpreter_prompt,
            completed,
            opportunity,
            ..
        }
        | NarrativeCheckpoint::NoProposal {
            turn,
            interpreter_prompt,
            completed,
            opportunity,
            ..
        } => (turn, interpreter_prompt, completed, opportunity),
        _ => {
            return Err(ControllerError::Serialization(
                "interrupted Persona work is not terminal".into(),
            ));
        }
    };
    // The gap points at the first span the interpretation captured, the
    // spoken words first, or at the whole prose when it captured none.
    let capture = derive_narrative_capture(turn, interpreter_prompt, completed)?;
    let source = capture
        .speech
        .first()
        .or(capture.display.first())
        .cloned()
        .unwrap_or(SourceRange {
            start_byte: 0,
            end_byte: turn.source_prose().len(),
        });
    Ok(NarrativeRun::Interrupted(NarrativeInterruption {
        subject: opportunity.scope.subject_id,
        bound_scope_digest: opportunity.scope_digest.as_str().to_owned(),
        fresh_scope_digest,
        gap: TranslationGapSummary {
            kind: TranslationGapKind::Unresolved,
            source,
            detail: OVERTAKEN_DETAIL.into(),
        },
        turn: turn.clone(),
    }))
}

fn completed_operational(
    checkpoint: &OperationalCheckpoint,
    submission: SubmissionDisposition,
) -> Result<OperationalRun, ControllerError> {
    // A `NoProposal` checkpoint holds no granted catalog: it reached the end of
    // its turn without one, so the empty set is what its capture re-derives
    // against.
    let (agent_prompt, granted, completed) = match checkpoint {
        OperationalCheckpoint::ReadyToSubmit {
            agent_prompt,
            granted,
            completed,
            ..
        } => (agent_prompt, granted.as_slice(), completed),
        OperationalCheckpoint::NoProposal {
            agent_prompt,
            completed,
            ..
        } => (agent_prompt, [].as_slice(), completed),
        OperationalCheckpoint::AgentInFlight { .. } => {
            return Err(ControllerError::Serialization(
                "completed operational work is not terminal".into(),
            ));
        }
    };
    Ok(OperationalRun::Completed(OperationalDecision {
        capture: derive_operational_capture(agent_prompt, granted, completed)?,
        submission,
    }))
}

fn operational_pending(
    work: OperationalCheckpoint,
    reason: ControllerPendingReason,
) -> OperationalRun {
    OperationalRun::Pending(OperationalPending { work, reason })
}

fn encoded_id<T: Serialize>(id: &T) -> Result<String, ControllerError> {
    let value = serde_json::to_value(id)
        .map_err(|error| ControllerError::Serialization(error.to_string()))?;
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ControllerError::Serialization("opaque ID was not a string".into()))
}

pub(super) fn tool_decode_need(name: &str, arguments: &str, detail: &str) -> ControllerNeed {
    ControllerNeed {
        detail: format!(
            "tool `{name}` arguments were not usable ({detail}); raw_argument_digest={}",
            sha256(arguments)
        ),
    }
}

enum InterpreterLoopEvaluation {
    Continue { conversation: Vec<InputItem> },
    Complete { capture: NarrativeCapture },
}

/// The interpreter lane's cross-round accumulator, held apart from the loop so
/// one function computes every tool result string and both the batch evaluator
/// and the tool-result oracle call it. `finished` rides along because the call
/// that sets it is the same call that names it; it is read by the evaluator's
/// terminality check and never by a result string.
pub(super) struct InterpreterFold {
    accumulator: InterpretationAccumulator<NarrativeProposal>,
    /// The preserved prose, for locating a quote before it is captured.
    prose: String,
    /// The spans captured so far, per kind. One utterance and one visible act
    /// per turn, each made of every span cited for it; a span that overlaps
    /// one already captured for the same kind is the one real ambiguity.
    speech: Vec<SourceRange>,
    display: Vec<SourceRange>,
    finished: bool,
}

impl InterpreterFold {
    pub(super) fn new(source: PersonaTurn) -> Self {
        Self {
            prose: source.source_prose().to_owned(),
            accumulator: InterpretationAccumulator::new(source),
            speech: Vec::new(),
            display: Vec::new(),
            finished: false,
        }
    }
}

/// One quoted span of an address, spoken or shown, folded into `fold`. The
/// quoted words must be canonical text before they are captured: a quote the
/// kernel would refuse is a translation gap here, not an infrastructure fault
/// at invocation. Every span cited for a kind joins that kind's one statement
/// in prose order, so an utterance split by narration is cited span by span;
/// a span overlapping one already captured for the same kind is an ambiguity
/// gap, because the same words cannot be said twice in one turn.
fn capture_address(fold: &mut InterpreterFold, name: &str, source_quote: String) -> String {
    let (captured, proposal, what) = if name == INTERPRETER_SPEAK_TOOL {
        (
            &mut fold.speech,
            NarrativeProposal::Speak {
                text: source_quote.clone(),
            },
            "speech",
        )
    } else {
        (
            &mut fold.display,
            NarrativeProposal::Display {
                text: source_quote.clone(),
            },
            "display",
        )
    };
    let located = SourceSpan::locate(&fold.prose, &source_quote).map(|span| SourceRange {
        start_byte: span.start_byte(),
        end_byte: span.end_byte(),
    });
    let overlaps = located.as_ref().is_some_and(|span| {
        captured
            .iter()
            .any(|held| span.start_byte < held.end_byte && held.start_byte < span.end_byte)
    });
    let feedback = if !super::patch::is_canonical_text(&source_quote) {
        fold.accumulator.record_gap(RecordGapToolCall {
            kind: TranslationGapKind::Unresolved,
            source_quote,
            detail: format!("The quoted {what} is not canonical text (it is empty, padded, or spans lines), so it was not captured."),
        })
    } else if overlaps {
        fold.accumulator.record_gap(RecordGapToolCall {
            kind: TranslationGapKind::Ambiguity,
            source_quote,
            detail: format!("The quoted {what} overlaps words already captured as {what} this turn, so it was not captured twice."),
        })
    } else {
        let feedback = fold.accumulator.capture_proposal(proposal, &source_quote);
        if feedback == CaptureToolFeedback::Accepted {
            if let Some(span) = located {
                captured.push(span);
            }
        }
        feedback
    };
    format!("{feedback:?}")
}

/// One interpreter tool call folded into `fold`, returning exactly the string
/// the model is owed for it.
pub(super) fn interpreter_tool_result(
    fold: &mut InterpreterFold,
    name: &str,
    arguments: &str,
) -> String {
    match name {
        INTERPRETER_SPEAK_TOOL | INTERPRETER_DISPLAY_TOOL => {
            match serde_json::from_str::<InterpreterSpeakCall>(arguments) {
                Ok(call) => capture_address(fold, name, call.source_quote),
                Err(error) => format!(
                    "{:?}",
                    fold.accumulator
                        .record_tool_decode_failure(name, arguments, &error.to_string())
                ),
            }
        }
        INTERPRETER_RECORD_GAP_TOOL => match serde_json::from_str::<RecordGapToolCall>(arguments) {
            Ok(call) => format!("{:?}", fold.accumulator.record_gap(call)),
            Err(error) => format!(
                "{:?}",
                fold.accumulator
                    .record_tool_decode_failure(name, arguments, &error.to_string())
            ),
        },
        FINISH_INTERPRETATION_TOOL => match serde_json::from_str::<EmptyToolCall>(arguments) {
            Ok(_) => {
                fold.finished = true;
                "interpretation finished".into()
            }
            Err(error) => format!(
                "{:?}",
                fold.accumulator
                    .record_tool_decode_failure(name, arguments, &error.to_string())
            ),
        },
        _ => format!(
            "{:?}",
            fold.accumulator.record_tool_decode_failure(
                name,
                arguments,
                "tool is not available for this exact opportunity",
            )
        ),
    }
}

/// Replays every completed round's calls into fresh state, then answers this
/// query's calls in order. Construction is the replay: after it, `answer` is
/// exactly the evaluator's next step.
pub(super) struct InterpreterOracle {
    source: PersonaTurn,
    fold: InterpreterFold,
    remaining: u32,
}

impl InterpreterOracle {
    pub(super) fn new(source: &PersonaTurn, completed: &[InferenceOutput]) -> Self {
        let mut fold = InterpreterFold::new(source.clone());
        for output in completed {
            for event in &output.events {
                if let InferenceEvent::ToolCall {
                    name, arguments, ..
                } = event
                {
                    let _ = interpreter_tool_result(&mut fold, name, arguments);
                }
            }
        }
        Self {
            source: source.clone(),
            fold,
            remaining: TOOL_STEP_BUDGET.saturating_sub(completed.len()) as u32,
        }
    }
}

impl ToolResultOracle for InterpreterOracle {
    fn remaining_rounds(&self) -> u32 {
        self.remaining
    }

    fn answer(&mut self, name: &str, arguments: &str) -> Result<String, ControllerError> {
        Ok(interpreter_tool_result(&mut self.fold, name, arguments))
    }
}

fn evaluate_interpreter_loop(
    source: &PersonaTurn,
    prompt: &str,
    completed: &[InferenceOutput],
) -> Result<InterpreterLoopEvaluation, ControllerError> {
    let mut conversation = vec![InputItem::UserText {
        text: prompt.to_owned(),
    }];
    let mut fold = InterpreterFold::new(source.clone());
    let mut receipts = Vec::new();

    for (round, output) in completed.iter().enumerate() {
        if output.receipt_digest.is_empty() || output.receipt_digest.trim() != output.receipt_digest
        {
            return Err(ControllerError::ProviderContract {
                purpose: InferencePurpose::Interpreter,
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
                    let result = interpreter_tool_result(&mut fold, name, arguments);
                    conversation.push(InputItem::ToolResult {
                        call_id: call_id.clone(),
                        output: result,
                    });
                }
            }
        }

        let finalization = if fold.finished || !called_tool {
            Some(InterpretationFinalization::InterpreterFinished)
        } else if round + 1 == TOOL_STEP_BUDGET {
            Some(InterpretationFinalization::StepBudgetExhausted)
        } else {
            None
        };
        if let Some(finalization) = finalization {
            if round + 1 != completed.len() {
                return Err(ControllerError::Serialization(
                    "interpreter evidence continued after total finalization".into(),
                ));
            }
            let report = fold.accumulator.finalize(finalization);
            return Ok(InterpreterLoopEvaluation::Complete {
                capture: narrative_capture(&report, receipts),
            });
        }
    }

    if completed.len() >= TOOL_STEP_BUDGET {
        return Err(ControllerError::Serialization(
            "interpreter evidence exceeded its step budget".into(),
        ));
    }
    Ok(InterpreterLoopEvaluation::Continue { conversation })
}

/// One constituent's prompt block, owned so the borrow of the selection ends
/// before the prompt is built.
struct PartitionedView {
    handle: String,
    identity: String,
    typed_view: String,
    tool_signatures: String,
}

/// Each block is the verbatim output of the same per-subject `typed_view()` the
/// detail path renders, under its own handle. There is no cross-resolution, no
/// merge, no dedup, and no shared header: a fact held under two handles appears
/// twice, and that duplication is the invariant.
fn partitioned_views(
    selected: &[SelectedDecision],
) -> Result<Vec<PartitionedView>, ControllerError> {
    selected
        .iter()
        .enumerate()
        .map(|(handle, decision)| {
            Ok(PartitionedView {
                handle: format!("c{handle}"),
                identity: decision.subject.label.clone(),
                typed_view: decision.typed_view()?,
                tool_signatures: catalog_signatures(&handle_prefix(handle), &decision.granted),
            })
        })
        .collect()
}

fn handle_prefix(handle: usize) -> String {
    format!("c{handle}{HANDLE_SEPARATOR}")
}

/// One tool set per constituent, name-namespaced, so an attributed proposal is
/// decided by which tool was called rather than by an argument the model writes.
/// A shared tool with a `subject` argument is the forgeable shape: it would let
/// one constituent's turn propose for another.
fn cell_catalog_tools(constituents: &[ConstituentWork]) -> Vec<ToolDefinition> {
    constituents
        .iter()
        .enumerate()
        .flat_map(|(handle, entry)| catalog_tools(&handle_prefix(handle), &entry.granted))
        .collect()
}

/// `c<index>__<tool>`, with one spelling per handle: a padded, signed, or
/// non-numeric index is not a handle, and a handle outside the cell does not
/// exist.
fn split_handle(name: &str, constituents: usize) -> Option<(usize, &str)> {
    let (prefix, tool) = name.split_once(HANDLE_SEPARATOR)?;
    let digits = prefix.strip_prefix('c')?;
    if digits.is_empty() || (digits.len() > 1 && digits.starts_with('0')) {
        return None;
    }
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let handle: usize = digits.parse().ok()?;
    (handle < constituents).then_some((handle, tool))
}

/// The batched decode. Vector-valued by construction: the singleton evaluator
/// keeps its scalar proposal and is not touched.
struct GroupedCapture {
    /// Handle to proposal. A handle absent here proposed nothing and declines,
    /// unless it is in `undecodable`.
    proposals: BTreeMap<usize, DecisionInvocation>,
    /// Handles whose own tool call failed to decode and which never finished
    /// otherwise: nothing is submitted for them.
    undecodable: BTreeSet<usize>,
    /// Handles that finished with no choice while some call in the cell named
    /// no handle: nothing says the call was not theirs, so they do not decline.
    call_unattributed: BTreeSet<usize>,
    /// The names of the calls that named no handle.
    unattributed: Vec<String>,
    needs: Vec<ControllerNeed>,
}

enum GroupedLoopEvaluation {
    Continue { conversation: Vec<InputItem> },
    Complete { capture: GroupedCapture },
}

/// The grouped lane's cross-round accumulator. Every field outlives the round
/// that wrote it, so the fold has no per-round reset.
pub(super) struct GroupedFold {
    proposals: BTreeMap<usize, DecisionInvocation>,
    terminal: BTreeSet<usize>,
    /// Handles with a call that failed to decode, whether or not a later call
    /// finished them.
    decode_failed: BTreeSet<usize>,
    /// The names of the calls that named no handle, capped.
    unattributed: Vec<String>,
    needs: Vec<ControllerNeed>,
}

impl GroupedFold {
    pub(super) fn new() -> Self {
        Self {
            proposals: BTreeMap::new(),
            terminal: BTreeSet::new(),
            decode_failed: BTreeSet::new(),
            unattributed: Vec::new(),
            needs: Vec::new(),
        }
    }
}

/// One grouped tool call folded into `fold`. The `Err` arm is the lane's own
/// hard contract error, not a result string: there is no answer for a
/// `finish_without_proposal` that contradicts a terminal choice already made.
pub(super) fn grouped_tool_result(
    constituents: &[ConstituentWork],
    fold: &mut GroupedFold,
    name: &str,
    arguments: &str,
) -> Result<String, ControllerError> {
    Ok(match split_handle(name, constituents.len()) {
        // A model that writes `c99__carry` has not proposed anything. It has
        // produced a gap.
        None => {
            fold.unattributed.push(name.to_string());
            fold.needs.push(tool_decode_need(
                name,
                arguments,
                "tool names no handle in this cell",
            ));
            "unattributable tool recorded as a need".into()
        }
        Some((handle, tool)) => {
            let granted = &constituents[handle].granted;
            let entry = granted.iter().find(|entry| entry.entry.kind.0 == tool);
            match tool {
                _ if entry.is_some() => {
                    if fold.terminal.contains(&handle) {
                        fold.needs.push(ControllerNeed {
                            detail: format!(
                                "Handle c{handle} was offered more than one terminal choice for one opportunity."
                            ),
                        });
                        "one terminal choice is already captured for this handle".into()
                    } else {
                        match decode_catalog_call(
                            entry.expect("the entry matched above"),
                            arguments,
                        ) {
                            Ok(invocation) => {
                                fold.proposals.insert(handle, invocation);
                                fold.terminal.insert(handle);
                                "invocation captured".into()
                            }
                            Err(detail) => {
                                fold.decode_failed.insert(handle);
                                fold.needs.push(tool_decode_need(name, arguments, &detail));
                                "arguments recorded as a need".into()
                            }
                        }
                    }
                }
                RECORD_NEED_TOOL => match serde_json::from_str::<RecordNeedCall>(arguments) {
                    Ok(call) => {
                        fold.needs.push(ControllerNeed {
                            detail: format!("c{handle}: {}", call.detail),
                        });
                        "need recorded".into()
                    }
                    Err(error) => {
                        fold.decode_failed.insert(handle);
                        fold.needs
                            .push(tool_decode_need(name, arguments, &error.to_string()));
                        "arguments recorded as a need".into()
                    }
                },
                FINISH_WITHOUT_PROPOSAL_TOOL => {
                    match serde_json::from_str::<EmptyToolCall>(arguments) {
                        Ok(_) if fold.terminal.contains(&handle) => {
                            return Err(ControllerError::ProviderContract {
                                purpose: InferencePurpose::GroupedAgent,
                                detail:
                                    "finish_without_proposal contradicted an existing terminal choice"
                                        .into(),
                            });
                        }
                        Ok(_) => {
                            fold.terminal.insert(handle);
                            "decision finished without a proposal".into()
                        }
                        Err(error) => {
                            fold.decode_failed.insert(handle);
                            fold.needs
                                .push(tool_decode_need(name, arguments, &error.to_string()));
                            "arguments recorded as a need".into()
                        }
                    }
                }
                _ => {
                    fold.decode_failed.insert(handle);
                    fold.needs.push(tool_decode_need(
                        name,
                        arguments,
                        "tool is not available to this handle",
                    ));
                    "unavailable tool recorded as a need".into()
                }
            }
        }
    })
}

/// The grouped lane's replay-then-answer oracle. Same shape as the
/// interpreter's, over `CELL_TOOL_STEP_BUDGET`.
pub(super) struct GroupedOracle {
    constituents: Vec<ConstituentWork>,
    fold: GroupedFold,
    remaining: u32,
}

impl GroupedOracle {
    pub(super) fn new(constituents: &[ConstituentWork], completed: &[InferenceOutput]) -> Self {
        let mut fold = GroupedFold::new();
        for output in completed {
            for event in &output.events {
                if let InferenceEvent::ToolCall {
                    name, arguments, ..
                } = event
                {
                    let _ = grouped_tool_result(constituents, &mut fold, name, arguments);
                }
            }
        }
        Self {
            constituents: constituents.to_vec(),
            fold,
            remaining: CELL_TOOL_STEP_BUDGET.saturating_sub(completed.len()) as u32,
        }
    }
}

impl ToolResultOracle for GroupedOracle {
    fn remaining_rounds(&self) -> u32 {
        self.remaining
    }

    fn answer(&mut self, name: &str, arguments: &str) -> Result<String, ControllerError> {
        grouped_tool_result(&self.constituents, &mut self.fold, name, arguments)
    }
}

fn evaluate_grouped_loop(
    prompt: &str,
    constituents: &[ConstituentWork],
    completed: &[InferenceOutput],
) -> Result<GroupedLoopEvaluation, ControllerError> {
    let mut conversation = vec![InputItem::UserText {
        text: prompt.to_owned(),
    }];
    let mut fold = GroupedFold::new();

    for (round, output) in completed.iter().enumerate() {
        if output.receipt_digest.is_empty() || output.receipt_digest.trim() != output.receipt_digest
        {
            return Err(ControllerError::ProviderContract {
                purpose: InferencePurpose::GroupedAgent,
                detail: "provider output has no canonical receipt digest".into(),
            });
        }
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
                    let result = grouped_tool_result(constituents, &mut fold, name, arguments)?;
                    conversation.push(InputItem::ToolResult {
                        call_id: call_id.clone(),
                        output: result,
                    });
                }
            }
        }

        let is_complete = fold.terminal.len() == constituents.len()
            || !called_tool
            || round + 1 == CELL_TOOL_STEP_BUDGET;
        if is_complete {
            if round + 1 != completed.len() {
                return Err(ControllerError::Serialization(
                    "grouped evidence continued after total finalization".into(),
                ));
            }
            if round + 1 == CELL_TOOL_STEP_BUDGET
                && fold.terminal.len() < constituents.len()
                && called_tool
            {
                fold.needs.push(ControllerNeed {
                    detail: "The grouped step budget ended before every handle finished.".into(),
                });
            }
            return Ok(GroupedLoopEvaluation::Complete {
                capture: GroupedCapture {
                    proposals: fold.proposals,
                    undecodable: fold
                        .decode_failed
                        .difference(&fold.terminal)
                        .copied()
                        .collect(),
                    call_unattributed: if fold.unattributed.is_empty() {
                        BTreeSet::new()
                    } else {
                        (0..constituents.len())
                            .filter(|handle| {
                                !fold.terminal.contains(handle)
                                    && !fold.decode_failed.contains(handle)
                            })
                            .collect()
                    },
                    unattributed: fold.unattributed,
                    needs: fold.needs,
                },
            });
        }
    }

    if completed.len() >= CELL_TOOL_STEP_BUDGET {
        return Err(ControllerError::Serialization(
            "grouped evidence exceeded its step budget".into(),
        ));
    }
    Ok(GroupedLoopEvaluation::Continue { conversation })
}

fn derive_grouped_capture(
    prompt: &str,
    constituents: &[ConstituentWork],
    completed: &[InferenceOutput],
) -> Result<GroupedCapture, ControllerError> {
    match evaluate_grouped_loop(prompt, constituents, completed)? {
        GroupedLoopEvaluation::Complete { capture } => Ok(capture),
        GroupedLoopEvaluation::Continue { .. } => Err(ControllerError::Serialization(
            "terminal grouped checkpoint has unfinished evidence".into(),
        )),
    }
}

fn grouped_request(
    command_id: CommandId,
    round: usize,
    model: &str,
    constituents: &[ConstituentWork],
    input: Vec<InputItem>,
) -> Result<InferenceRequest, ControllerError> {
    tool_request(
        command_id,
        round,
        InferencePurpose::GroupedAgent,
        model,
        "Use only the supplied tools. Every tool belongs to exactly one handle, and calling one is how a proposal is attributed. Returning no proposal for a handle is valid.",
        input,
        cell_catalog_tools(constituents),
        RequestShape {
            // Output tokens, not the connector frame, are the real bound on a
            // cell: one call per handle, plus its arguments.
            max_output_tokens: 8_000
                .min(600 + 200 * u32::try_from(constituents.len()).unwrap_or(u32::MAX)),
            // The grouped protocol asks for every call in one round, so the
            // provider must be allowed to emit them together.
            parallel_tool_calls: true,
        },
    )
}

fn grouped_pending(checkpoint: GroupedCheckpoint, reason: ControllerPendingReason) -> GroupedRun {
    GroupedRun {
        cell: checkpoint.cell(),
        resolution: Resolution::Coarse {
            constituents: checkpoint.constituents().len(),
        },
        submissions: Vec::new(),
        needs: Vec::new(),
        unattributed: Vec::new(),
        refused: Vec::new(),
        pending: Some(reason),
    }
}
enum OperationalLoopEvaluation {
    Continue { conversation: Vec<InputItem> },
    Complete { capture: OperationalCapture },
}

/// The operational lane's accumulator. `proposal` and `needs` outlive the round
/// that wrote them; `terminal_choice` is the one local a result string depends
/// on that a round boundary clears, which is what `begin_round` is for.
pub(super) struct OperationalFold {
    proposal: Option<DecisionInvocation>,
    needs: Vec<ControllerNeed>,
    terminal_choice: Option<String>,
}

impl OperationalFold {
    pub(super) fn new() -> Self {
        Self {
            proposal: None,
            needs: Vec::new(),
            terminal_choice: None,
        }
    }

    pub(super) fn begin_round(&mut self) {
        self.terminal_choice = None;
    }
}

/// One operational tool call folded into `fold`. The `Err` arm is the lane's
/// own hard contract error; there is no result string for a
/// `finish_without_proposal` that contradicts a terminal choice already made.
pub(super) fn operational_tool_result(
    granted: &[AffordanceSnapshot],
    fold: &mut OperationalFold,
    name: &str,
    arguments: &str,
) -> Result<String, ControllerError> {
    let entry = granted.iter().find(|entry| entry.entry.kind.0 == *name);
    Ok(match name {
        _ if entry.is_some() => {
            match decode_catalog_call(entry.expect("the entry matched above"), arguments) {
                Ok(invocation) if fold.terminal_choice.is_none() => {
                    fold.proposal = Some(invocation);
                    fold.terminal_choice = Some(name.to_owned());
                    "invocation captured".into()
                }
                Ok(_) => {
                    fold.needs.push(ControllerNeed {
                        detail:
                            "The agent offered more than one terminal choice for one opportunity."
                                .into(),
                    });
                    "one terminal choice is already captured".into()
                }
                Err(detail) => {
                    fold.needs.push(tool_decode_need(name, arguments, &detail));
                    "arguments recorded as a need".into()
                }
            }
        }
        RECORD_NEED_TOOL => match serde_json::from_str::<RecordNeedCall>(arguments) {
            Ok(call) => {
                fold.needs.push(ControllerNeed {
                    detail: call.detail,
                });
                "need recorded".into()
            }
            Err(error) => {
                fold.needs
                    .push(tool_decode_need(name, arguments, &error.to_string()));
                "arguments recorded as a need".into()
            }
        },
        FINISH_WITHOUT_PROPOSAL_TOOL => match serde_json::from_str::<EmptyToolCall>(arguments) {
            Ok(_) => {
                if fold.terminal_choice.is_some() {
                    return Err(ControllerError::ProviderContract {
                        purpose: InferencePurpose::OperationalAgent,
                        detail: "finish_without_proposal contradicted an existing terminal choice"
                            .into(),
                    });
                }
                fold.terminal_choice = Some(FINISH_WITHOUT_PROPOSAL_TOOL.to_owned());
                "decision finished without a proposal".into()
            }
            Err(error) => {
                fold.needs
                    .push(tool_decode_need(name, arguments, &error.to_string()));
                "arguments recorded as a need".into()
            }
        },
        _ => {
            fold.needs.push(tool_decode_need(
                name,
                arguments,
                "tool is not available for this exact opportunity",
            ));
            "unavailable tool recorded as a need".into()
        }
    })
}

/// The operational lane's replay-then-answer oracle. `begin_round` runs at
/// every replayed round boundary and once more after the replay, so the live
/// query's first call sees `terminal_choice: None` exactly as round *n* does.
pub(super) struct OperationalOracle {
    granted: Vec<AffordanceSnapshot>,
    fold: OperationalFold,
    remaining: u32,
}

impl OperationalOracle {
    pub(super) fn new(granted: &[AffordanceSnapshot], completed: &[InferenceOutput]) -> Self {
        let mut fold = OperationalFold::new();
        for output in completed {
            fold.begin_round();
            for event in &output.events {
                if let InferenceEvent::ToolCall {
                    name, arguments, ..
                } = event
                {
                    let _ = operational_tool_result(granted, &mut fold, name, arguments);
                }
            }
        }
        fold.begin_round();
        Self {
            granted: granted.to_vec(),
            fold,
            remaining: TOOL_STEP_BUDGET.saturating_sub(completed.len()) as u32,
        }
    }
}

impl ToolResultOracle for OperationalOracle {
    fn remaining_rounds(&self) -> u32 {
        self.remaining
    }

    fn answer(&mut self, name: &str, arguments: &str) -> Result<String, ControllerError> {
        operational_tool_result(&self.granted, &mut self.fold, name, arguments)
    }
}

fn evaluate_operational_loop(
    prompt: &str,
    granted: &[AffordanceSnapshot],
    completed: &[InferenceOutput],
) -> Result<OperationalLoopEvaluation, ControllerError> {
    let mut conversation = vec![InputItem::UserText {
        text: prompt.to_owned(),
    }];
    let mut fold = OperationalFold::new();
    let mut receipts = Vec::new();

    for (round, output) in completed.iter().enumerate() {
        if output.receipt_digest.is_empty() || output.receipt_digest.trim() != output.receipt_digest
        {
            return Err(ControllerError::ProviderContract {
                purpose: InferencePurpose::OperationalAgent,
                detail: "provider output has no canonical receipt digest".into(),
            });
        }
        receipts.push(output.receipt_digest.clone());
        let mut called_tool = false;
        fold.begin_round();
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
                    let result = operational_tool_result(granted, &mut fold, name, arguments)?;
                    conversation.push(InputItem::ToolResult {
                        call_id: call_id.clone(),
                        output: result,
                    });
                }
            }
        }

        let is_complete =
            fold.terminal_choice.is_some() || !called_tool || round + 1 == TOOL_STEP_BUDGET;
        if is_complete {
            if round + 1 != completed.len() {
                return Err(ControllerError::Serialization(
                    "operational evidence continued after total finalization".into(),
                ));
            }
            if round + 1 == TOOL_STEP_BUDGET && fold.terminal_choice.is_none() && called_tool {
                fold.needs.push(ControllerNeed {
                    detail: "The operational-agent step budget ended before explicit completion."
                        .into(),
                });
            }
            return Ok(OperationalLoopEvaluation::Complete {
                capture: OperationalCapture {
                    proposal: fold.proposal,
                    needs: fold.needs,
                    inference_receipts: receipts,
                },
            });
        }
    }

    if completed.len() >= TOOL_STEP_BUDGET {
        return Err(ControllerError::Serialization(
            "operational evidence exceeded its step budget".into(),
        ));
    }
    Ok(OperationalLoopEvaluation::Continue { conversation })
}

/// The one argument shape of `speak` and `display`: the words, quoted verbatim
/// from the Persona prose.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InterpreterSpeakCall {
    source_quote: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OperationalSpeakCall {
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordNeedCall {
    detail: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyToolCall {}

/// What the shared Projector-request builder produces. `identity`, `typed_view`
/// and `guidance` are carried out alongside the prepared invocation because
/// both callers need them again: the narrative lane folds them into its
/// persisted checkpoint, and `PersonaLane::turn` carries `identity` and
/// `guidance` into the Persona request it builds next.
struct ProjectorInvocation {
    identity: String,
    typed_view: String,
    guidance: String,
    invocation: PreparedInference,
}

/// The one builder of a Projector request. Its input is exactly the selected
/// subject's own slice — typed context and visible stimulus, both derived from
/// `selected` alone — so no caller can pass arbitrary text into the Projector
/// prompt (Cut 6, P6.1, invariant 2). `run_narrative` and `PersonaLane::turn`
/// and `PersonaLane::narrate` all build the Projector request through this
/// function, so the prompt has one seam.
fn build_projector_invocation(
    prepare: impl Fn(InferenceRequest) -> Result<PreparedInference, ControllerError>,
    command_id: CommandId,
    model: &str,
    selected: &SelectedDecision,
) -> Result<ProjectorInvocation, ControllerError> {
    let identity = selected.persona_identity();
    let typed_view = selected.typed_view()?;
    let projector_context = selected.projector_context()?;
    let visible_stimulus = selected.visible_stimulus()?;
    let guidance = selected.snapshot.guidance();
    let projector_prompt = build_projector_prompt(&ProjectorPrompt {
        identity: &identity,
        typed_context: &projector_context,
        visible_stimulus: &visible_stimulus,
        domain_guidance: &guidance,
        word_budget: PERSONA_WORD_BUDGET,
    });
    let invocation = prepare(projector_request(command_id, model, projector_prompt)?)?;
    Ok(ProjectorInvocation {
        identity,
        typed_view,
        guidance,
        invocation,
    })
}

/// The one builder of the storyteller's request for a human player's view.
fn build_narrator_invocation(
    prepare: impl Fn(InferenceRequest) -> Result<PreparedInference, ControllerError>,
    command_id: CommandId,
    model: &str,
    selected: &SelectedDecision,
    player_turn: &str,
) -> Result<PreparedInference, ControllerError> {
    let prompt = build_narrator_prompt(&NarratorPrompt {
        player: &selected.subject.label,
        typed_context: &selected.narrator_context()?,
        player_turn,
        visible_stimulus: &selected.visible_stimulus()?,
        domain_guidance: &selected.snapshot.guidance(),
        word_budget: PERSONA_WORD_BUDGET,
    });
    prepare(text_request(
        command_id,
        InferencePurpose::Projector,
        model,
        "Tell the player what just happened and where they now stand, as a storyteller would, in second person, from the private view in the user message. Return only that telling.",
        prompt,
        1_200,
    )?)
}

/// The Persona request these inputs build, unprepared. Its only input is the
/// Projector's own prose (`lived_stream`) plus the identity and guidance
/// already carried out of `build_projector_invocation`: no structured state,
/// no subject id, no scope digest, no revision, no typed-view key ever
/// reaches this function, so none can reach the prompt it builds (Cut 6,
/// P6.1, invariant 2). `build_persona_invocation` prepares a live one from
/// this; the `NarrativeCheckpoint::Persona` integrity check calls this same
/// function, unprepared, to prove a persisted invocation matches what it
/// would have built (PA.f46) — it used to rebuild the prompt itself, a second
/// copy of exactly this construction.
fn persona_inference_request(
    command_id: CommandId,
    model: &str,
    identity: &str,
    lived_stream: &str,
    guidance: &str,
) -> Result<InferenceRequest, ControllerError> {
    let persona_prompt = build_persona_prompt(&PersonaPrompt {
        identity,
        lived_stream,
        domain_guidance: guidance,
        word_budget: PERSONA_WORD_BUDGET,
    });
    persona_request(command_id, model, persona_prompt)
}

/// The one builder of a *live* Persona request. `run_projector` and
/// `PersonaLane::turn` both build the Persona request through this function.
fn build_persona_invocation(
    prepare: impl Fn(InferenceRequest) -> Result<PreparedInference, ControllerError>,
    command_id: CommandId,
    model: &str,
    identity: &str,
    lived_stream: &str,
    guidance: &str,
) -> Result<PreparedInference, ControllerError> {
    prepare(persona_inference_request(
        command_id,
        model,
        identity,
        lived_stream,
        guidance,
    )?)
}

fn projector_request(
    command_id: CommandId,
    model: &str,
    prompt: String,
) -> Result<InferenceRequest, ControllerError> {
    text_request(
        command_id,
        InferencePurpose::Projector,
        model,
        "Render the private view in the user message as one lived narrative stream. Return only that prose.",
        prompt,
        1_200,
    )
}

fn persona_request(
    command_id: CommandId,
    model: &str,
    prompt: String,
) -> Result<InferenceRequest, ControllerError> {
    // This boundary is deliberately not lowered through a generic stage
    // constructor. Its only model-visible input is the dedicated natural-prose
    // prompt plus the smallest nonempty instruction required by the provider
    // transport contract.
    let input = vec![InputItem::UserText { text: prompt }];
    let mut provider = ProviderRequest::new(
        provider_request_id(
            command_id,
            InferencePurpose::Persona,
            0,
            PERSONA_PROVIDER_INSTRUCTIONS,
            &input,
        )?,
        conversation_id(command_id, InferencePurpose::Persona, 0)?,
        model,
        PERSONA_PROVIDER_INSTRUCTIONS,
        1_200,
    );
    provider.input = input;
    provider.reasoning_effort = Some(ReasoningEffort::Low);
    provider.tools = Vec::new();
    provider.tool_choice = ToolChoice::Auto;
    provider.parallel_tool_calls = false;
    provider.output_schema_json = None;
        Ok(InferenceRequest {
        purpose: InferencePurpose::Persona,
        provider,
    })
}

fn text_request(
    command_id: CommandId,
    purpose: InferencePurpose,
    model: &str,
    instructions: &str,
    prompt: String,
    max_output_tokens: u32,
) -> Result<InferenceRequest, ControllerError> {
    let input = vec![InputItem::UserText { text: prompt }];
    let request = provider_request_id(command_id, purpose, 0, instructions, &input)?;
    let conversation = conversation_id(command_id, purpose, 0)?;
    let mut provider = ProviderRequest::new(request, conversation, model, instructions, max_output_tokens);
    provider.input = input;
    provider.reasoning_effort = Some(ReasoningEffort::Low);
    provider.tools = Vec::new();
    provider.tool_choice = ToolChoice::Auto;
    provider.parallel_tool_calls = false;
    provider.output_schema_json = None;
        Ok(InferenceRequest { purpose, provider })
}

fn interpreter_request(
    command_id: CommandId,
    round: usize,
    model: &str,
    input: Vec<InputItem>,
) -> Result<InferenceRequest, ControllerError> {
    tool_request(
        command_id,
        round,
        InferencePurpose::Interpreter,
        model,
        "Translate the preserved Persona prose using only the supplied capture tools. Untranslatable meaning is recorded, never repaired or rejected.",
        input,
        interpreter_tools(),
        DECISION_REQUEST_SHAPE,
    )
}

fn operational_request(
    command_id: CommandId,
    round: usize,
    model: &str,
    granted: &[AffordanceSnapshot],
    input: Vec<InputItem>,
) -> Result<InferenceRequest, ControllerError> {
    tool_request(
        command_id,
        round,
        InferencePurpose::OperationalAgent,
        model,
        "Use only the supplied tools for this permissioned decision. Returning no proposal is valid.",
        input,
        catalog_tools("", granted),
        DECISION_REQUEST_SHAPE,
    )
}

/// The two knobs a request's *shape* needs beyond its tools: how much the
/// provider may write, and whether it may write more than one call at once. A
/// patch turn emits many calls where a decision turn emits one, and a cell emits
/// one per handle, so these belong to the caller rather than to one constant
/// shared by every catalog.
pub(super) struct RequestShape {
    pub(super) max_output_tokens: u32,
    pub(super) parallel_tool_calls: bool,
}

/// One decision, one call: the shape both detail lanes have always had.
const DECISION_REQUEST_SHAPE: RequestShape = RequestShape {
    max_output_tokens: 1_200,
    parallel_tool_calls: false,
};

pub(super) fn tool_request(
    command_id: CommandId,
    round: usize,
    purpose: InferencePurpose,
    model: &str,
    instructions: &str,
    input: Vec<InputItem>,
    tools: Vec<ToolDefinition>,
    shape: RequestShape,
) -> Result<InferenceRequest, ControllerError> {
    let mut provider = ProviderRequest::new(
        provider_request_id(command_id, purpose, round, instructions, &input)?,
        conversation_id(command_id, purpose, round)?,
        model,
        instructions,
        shape.max_output_tokens,
    );
    provider.input = input;
    provider.reasoning_effort = Some(ReasoningEffort::Medium);
    provider.cache_retention = lane_cache_retention(purpose);
    provider.tools = tools;
    provider.tool_choice = ToolChoice::Auto;
    provider.parallel_tool_calls = shape.parallel_tool_calls;
    provider.output_schema_json = None;
        Ok(InferenceRequest { purpose, provider })
}

fn interpreter_tools() -> Vec<ToolDefinition> {
    vec![
        tool_schema::tool(
            INTERPRETER_SPEAK_TOOL,
            "Capture the spoken words from the preserved Persona prose, one contiguous span per call. Quote the words verbatim, without the surrounding quotation marks; when narration splits an utterance, call once per span and the spans join in prose order into the one thing said. The harness locates each quote in the prose and records a gap instead if it is not there word for word.",
            tool_schema::object(vec![(
                "source_quote".into(),
                tool_schema::canonical_string(
                    "the spoken words exactly as they appear in the Persona prose",
                ),
            )]),
        ),
        tool_schema::tool(
            INTERPRETER_DISPLAY_TOOL,
            "Capture the visible acts from the preserved Persona prose, one contiguous span per call: a gesture, a posture, a look, a movement, a silence held, anything another person in the same place could see. Quote each visible clause alone, verbatim; the spans join in prose order into the one thing seen. What the person hoped, meant, or felt while doing it is not visible and is not part of any quote. The harness locates each quote in the prose and records a gap instead if it is not there word for word.",
            tool_schema::object(vec![(
                "source_quote".into(),
                tool_schema::canonical_string(
                    "the visible act exactly as it appears in the Persona prose",
                ),
            )]),
        ),
        tool_schema::tool(
            INTERPRETER_RECORD_GAP_TOOL,
            "Preserve meaningful source prose that has no safe current typed translation.",
            tool_schema::object(vec![
                (
                    "kind".into(),
                    tool_schema::name_enum(&[
                        "ambiguity",
                        "missing_reference",
                        "missing_affordance",
                        "missing_primitive",
                        "unresolved",
                    ]),
                ),
                (
                    "source_quote".into(),
                    tool_schema::canonical_string(
                        "the passage exactly as it appears in the Persona prose",
                    ),
                ),
                (
                    "detail".into(),
                    tool_schema::canonical_string(
                        "what the prose says that no typed capture can carry",
                    ),
                ),
            ]),
        ),
        tool_schema::tool(
            FINISH_INTERPRETATION_TOOL,
            "Finish the total interpretation after all supported captures and gaps are recorded.",
            tool_schema::empty_schema(),
        ),
    ]
}

/// One generated tool per granted entry, plus the two turn-enders. There is no
/// hand-written claim about what a subject may do anywhere: the model-facing
/// catalog, its prose signature line, and the typed view's permission block are
/// three projections of `granted` and cannot drift.
///
/// A schema carries the affordance *name*, its role parameters, and its bounded
/// slots — never an affordance id, an opportunity, a revision, a world, a
/// controller, or a caller. `record_need` and `finish_without_proposal` survive
/// because they are not world operations: they end a turn without proposing.
/// `prefix` is empty on the detail path, so its schemas stay byte-identical,
/// and `c<handle>__` on the grouped path, where the tool name is what attributes
/// a proposal to one constituent. One owner, two spellings of the same catalog.
pub(super) fn catalog_tools(
    prefix: &str,
    granted: &[AffordanceSnapshot],
) -> Vec<ToolDefinition> {
    let mut tools = affordance_tools(prefix, granted);
    tools.push(tool_schema::tool(
        &format!("{prefix}{RECORD_NEED_TOOL}"),
        "Record information or capability the agent would need but does not currently have.",
        tool_schema::object(vec![(
            "detail".into(),
            tool_schema::canonical_string("what the agent would need and does not have"),
        )]),
    ));
    tools.push(tool_schema::tool(
        &format!("{prefix}{FINISH_WITHOUT_PROPOSAL_TOOL}"),
        "Finish this opportunity without proposing an action.",
        tool_schema::empty_schema(),
    ));
    tools
}

/// `catalog_tools` minus the two turn-enders: exactly one tool per granted
/// affordance entry, so `decode_catalog_call` — which only ever matches a
/// name against `granted`'s own entries — refuses nothing this vocabulary
/// offers. `record_need` and `finish_without_proposal` end a turn; they are
/// the controller lane's own vocabulary (`decode_catalog_call` has no arm
/// for either), not part of what one entry-granted actor may invoke, so the
/// play table's `actor_tools` reads this and not `catalog_tools`.
pub(super) fn affordance_tools(
    prefix: &str,
    granted: &[AffordanceSnapshot],
) -> Vec<ToolDefinition> {
    granted
        .iter()
        .map(|entry| {
            let mut properties: Vec<(String, Value)> = Vec::new();
            for spec in &entry.entry.roles {
                properties.push((
                    spec.role.0.clone(),
                    tool_schema::canonical_string(role_description(spec.kind)),
                ));
            }
            for (index, slot) in entry.entry.effect_slots.iter().enumerate() {
                // The ceiling is in the schema, so the model is told the bound
                // rather than discovering it through a rejection.
                let (name, ceiling) = match slot.bounds {
                    Bounds::None => continue,
                    Bounds::Quantity(max) => (slot_property(index, "qty"), max.0),
                    Bounds::Cost(max) => (slot_property(index, "cost"), u64::from(max.0)),
                };
                properties.push((name, tool_schema::bounded_integer(1, ceiling)));
            }
            if entry.entry.carries_speech {
                properties.push((
                    "text".into(),
                    tool_schema::canonical_string("the utterance this invocation carries"),
                ));
            }
            tool_schema::tool(
                &format!("{prefix}{}", entry.entry.kind.0),
                &if prefix.is_empty() {
                    format!("Invoke the {} affordance.", entry.entry.kind.0)
                } else {
                    format!(
                        "Invoke the {} affordance for {}.",
                        entry.entry.kind.0,
                        prefix.trim_end_matches(HANDLE_SEPARATOR)
                    )
                },
                tool_schema::object(properties),
            )
        })
        .collect()
}

/// The same iteration rendered as one prose line, so the prompt's tool list and
/// the schemas have one owner.
fn catalog_signatures(prefix: &str, granted: &[AffordanceSnapshot]) -> String {
    let mut signatures: Vec<String> = granted
        .iter()
        .map(|entry| {
            let mut parameters: Vec<String> = entry
                .entry
                .roles
                .iter()
                .map(|spec| spec.role.0.clone())
                .collect();
            for (index, slot) in entry.entry.effect_slots.iter().enumerate() {
                match slot.bounds {
                    Bounds::None => {}
                    Bounds::Quantity(_) => parameters.push(slot_property(index, "qty")),
                    Bounds::Cost(_) => parameters.push(slot_property(index, "cost")),
                }
            }
            if entry.entry.carries_speech {
                parameters.push("text".into());
            }
            format!("{prefix}{}({})", entry.entry.kind.0, parameters.join(", "))
        })
        .collect();
    signatures.push(format!("{prefix}record_need(detail)"));
    signatures.push(format!("{prefix}finish_without_proposal()"));
    signatures.join(", ")
}

/// Whether a fact field carries nothing to tell: null, an empty or blank
/// string, an empty list or map, or a list or map of only such things.
fn is_blank_fact(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(_) | Value::Number(_) => false,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.iter().all(is_blank_fact),
        Value::Object(fields) => fields.values().all(is_blank_fact),
    }
}

/// The typed view's permission block: the granted entries by name, derived from
/// the same list the schemas come from.
fn catalog_permissions(granted: &[AffordanceSnapshot]) -> Value {
    Value::Object(
        granted
            .iter()
            .map(|entry| (entry.entry.kind.0.clone(), Value::Bool(true)))
            .collect(),
    )
}

fn slot_property(index: usize, dimension: &str) -> String {
    format!("slot_{index}_{dimension}")
}

fn role_description(kind: RefKind) -> &'static str {
    match kind {
        RefKind::Subject(_) => "a subject id",
        RefKind::Entity(EntityKind::Place) => "a place id",
        RefKind::Entity(EntityKind::Resource) => "a resource id",
        RefKind::Entity(EntityKind::Fact) => "a fact id",
        RefKind::Entity(EntityKind::Channel) => "a channel id",
        RefKind::Edge(_) => "a route id",
        RefKind::Affordance => "an affordance name",
    }
}

/// A catalog tool call lowered to an invocation. A property that will not parse
/// becomes a `ControllerNeed` through the existing accumulator, never a kernel
/// round trip.
///
/// `pub(super)` rather than private: the table module reuses this exact
/// decoder for the play agent's own actor tools (`decode_actor_call`), so
/// there remains one decoder for one catalog rather than a second copy.
pub(super) fn decode_catalog_call(
    entry: &AffordanceSnapshot,
    arguments: &str,
) -> Result<DecisionInvocation, String> {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(arguments) else {
        return Err("arguments are not a JSON object".into());
    };
    let mut bindings = Vec::new();
    for spec in &entry.entry.roles {
        let raw = fields
            .get(&spec.role.0)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("role `{}` is missing or not a string", spec.role.0))?;
        // The id newtypes are serde-transparent over `Uuid`, so the one
        // deserializer parses them and no caller reaches inside them.
        let id = Value::String(raw.to_owned());
        let unparsed = || format!("role `{}` is not a UUID", spec.role.0);
        let target = match spec.kind {
            RefKind::Subject(_) => {
                Target::Subject(serde_json::from_value::<SubjectId>(id).map_err(|_| unparsed())?)
            }
            RefKind::Entity(_) => {
                Target::Entity(serde_json::from_value::<EntityId>(id).map_err(|_| unparsed())?)
            }
            RefKind::Edge(_) => {
                Target::Edge(serde_json::from_value::<EdgeId>(id).map_err(|_| unparsed())?)
            }
            RefKind::Affordance => {
                return Err(format!(
                    "role `{}` names no bindable namespace",
                    spec.role.0
                ));
            }
        };
        bindings.push(RoleBinding {
            role: spec.role.clone(),
            target,
        });
    }
    let mut proposed = Vec::new();
    for (index, slot) in entry.entry.effect_slots.iter().enumerate() {
        let magnitude = match slot.bounds {
            Bounds::None => Magnitude::None,
            Bounds::Quantity(_) => {
                let name = slot_property(index, "qty");
                let value = fields
                    .get(&name)
                    .and_then(Value::as_u64)
                    .ok_or_else(|| format!("`{name}` is missing or not a positive integer"))?;
                Magnitude::Quantity(Quantity(value))
            }
            Bounds::Cost(_) => {
                let name = slot_property(index, "cost");
                let value = fields
                    .get(&name)
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or_else(|| format!("`{name}` is missing or out of range"))?;
                Magnitude::Cost(Cost(value))
            }
        };
        proposed.push(ProposedEffect {
            slot: index,
            magnitude,
        });
    }
    let speech = if entry.entry.carries_speech {
        let text = fields
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| "`text` is missing or not a string".to_owned())?;
        Some(Statement::new(text).ok_or_else(|| "`text` is not canonical".to_owned())?)
    } else {
        if fields.contains_key("text") {
            return Err("this entry carries no speech but `text` was proposed".to_owned());
        }
        None
    };
    Ok(DecisionInvocation {
        affordance: entry.id,
        bindings,
        proposed,
        speech,
        display: None,
    })
}

/// The provider request identity is content-addressed: the same command,
/// purpose, round, and bytes name the same request, so a resumed round replays
/// its completed response, while a repair round that re-prompts under the
/// same command and round names a different request instead of colliding
/// with the connector's replay record for the first attempt.
/// What every request id of `command_id` begins with: the join from a provider
/// call back to the command it ran under.
pub(crate) fn request_id_prefix(command_id: CommandId) -> Result<String, ControllerError> {
    Ok(format!("ghostlight-request-{}-", encoded_id(&command_id)?))
}

pub(super) fn provider_request_id(
    command_id: CommandId,
    purpose: InferencePurpose,
    round: usize,
    instructions: &str,
    input: &[InputItem],
) -> Result<String, ControllerError> {
    let content = request_content_digest(instructions, input)?;
    Ok(format!(
        "{}{}-{round}-{content}",
        request_id_prefix(command_id)?,
        purpose_name(purpose)
    ))
}

fn request_content_digest(
    instructions: &str,
    input: &[InputItem],
) -> Result<String, ControllerError> {
    let bytes = serde_json::to_vec(&(instructions, input))
        .map_err(|error| ControllerError::Serialization(error.to_string()))?;
    let digest = Sha256::digest(bytes);
    Ok(digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn conversation_id(
    command_id: CommandId,
    purpose: InferencePurpose,
    round: usize,
) -> Result<String, ControllerError> {
    Ok(format!(
        "ghostlight-conversation-{}-{}-{round}",
        encoded_id(&command_id)?,
        purpose_name(purpose)
    ))
}

fn purpose_name(purpose: InferencePurpose) -> &'static str {
    match purpose {
        InferencePurpose::Projector => "projector",
        InferencePurpose::Persona => "persona",
        InferencePurpose::Interpreter => "interpreter",
        InferencePurpose::OperationalAgent => "operational",
        InferencePurpose::GroupedAgent => "grouped",
        InferencePurpose::Elaboration => "elaboration",
        InferencePurpose::Play => "play",
    }
}

#[cfg(test)]
mod tests {

    /// The connector port's share of the no-input-text rule: a key-file path
    /// and a runtime identity each arrive as a canary, and the fault names
    /// only what failed. (The legs that need a live connector, a refusal or a
    /// failed provider outcome, are fixed text by the fault type.)
    #[test]
    fn a_connector_fault_carries_no_text_it_was_handed() {
        const CANARY: &str = "CANARY-connector-2c4d7a";
        let endpoint: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let not_utf8 = directory.path().join(CANARY);
        std::fs::write(&not_utf8, [0xff_u8, 0xfe]).unwrap();
        let faults = [
            ConnectorInferencePort::from_secret_file(endpoint, directory.path().join("absent").join(CANARY), "runtime")
                .err()
                .expect("a missing key file opened"),
            ConnectorInferencePort::from_secret_file(endpoint, &not_utf8, "runtime")
                .err()
                .expect("a key file that is not UTF-8 opened"),
            ConnectorInferencePort::new(endpoint, "key".into(), format!(" {CANARY} "))
                .err()
                .expect("a runtime identity with whitespace opened"),
        ];
        for fault in faults {
            let rendered = format!("{fault} | {fault:?}");
            assert!(!rendered.contains(CANARY), "{CANARY} leaked into {rendered}");
        }
    }

    /// The decision lanes' tools go to the same provider under the same
    /// strict rules as the patch catalog; the interpreter's fixed tools and a
    /// granted catalog entry are checked offline here for the same reason.
    #[test]
    fn every_decision_lane_tool_schema_is_strict() {
        for tool in interpreter_tools() {
            let schema: serde_json::Value = serde_json::from_str(&tool.parameters_json).unwrap();
            super::super::tool_schema::assert_strict(&schema, &tool.name);
        }
    }

    // The connector port on model-connector v4. The wire itself is the
    // upstream client's; these pin what Ghostlight decides about what comes
    // back: which refusal is retryable, which failure is terminal, and what
    // usage and log text survive.

    use model_connector::{
        CacheRetention, StopReason, TransportEvent, TransportReceipt, Usage,
    };

    fn receipt(outcome: TransportOutcome) -> TransportReceipt {
        TransportReceipt {
            schema_id: "gamecult.model.transport_receipt.v4".into(),
            request_id: "request-1".into(),
            caller_runtime_id: "runtime".into(),
            native_request_sha256: [1; 32],
            provider_request_sha256: [2; 32],
            model: "claude-haiku-5-5".into(),
            provider: "anthropic-messages".into(),
            foreign_reasoning_dropped: 0,
            outcome,
        }
    }

    fn result_of(disposition: TransportDisposition) -> TransportResult {
        TransportResult {
            schema_id: "gamecult.model.transport_result.v4".into(),
            request_id: "request-1".into(),
            caller_runtime_id: "runtime".into(),
            disposition,
        }
    }

    fn refused_with(reason: Refusal) -> InferenceFault {
        lift_result(result_of(TransportDisposition::Refused(reason)))
            .err()
            .expect("a refusal produced an output")
    }

    fn failed_with(kind: FailureKind) -> InferenceFault {
        lift_result(result_of(TransportDisposition::Transported {
            events: Vec::new(),
            receipt: Box::new(receipt(TransportOutcome::Failed {
                kind,
                message: "provider words".into(),
                usage: None,
            })),
        }))
        .err()
        .expect("a failed outcome produced an output")
    }

    /// One test per v4 refusal: what the flow may do, and the class the play
    /// card names.
    macro_rules! refusal_maps_to {
        ($test:ident, $variant:ident, $disposition:ident, $class:expr) => {
            #[test]
            fn $test() {
                let fault = refused_with(Refusal::$variant);
                assert_eq!(
                    fault.disposition(),
                    InferenceFaultDisposition::$disposition,
                    "{fault:?}"
                );
                assert_eq!(fault.class(), $class, "{fault:?}");
            }
        };
    }
    refusal_maps_to!(refusal_in_flight_is_retryable, InFlight, Retryable, InferenceFaultClass::Unclassified);
    refusal_maps_to!(refusal_capacity_is_retryable, Capacity, Retryable, InferenceFaultClass::Unclassified);
    refusal_maps_to!(refusal_expired_needs_recovery, Expired, RecoveryRequired, InferenceFaultClass::Unclassified);
    refusal_maps_to!(refusal_indeterminate_needs_recovery, Indeterminate, RecoveryRequired, InferenceFaultClass::Unclassified);
    refusal_maps_to!(refusal_identity_substitution_is_integrity, IdentitySubstitution, IntegrityViolation, InferenceFaultClass::Unclassified);
    refusal_maps_to!(refusal_digest_substitution_is_integrity, ProviderDigestSubstitution, IntegrityViolation, InferenceFaultClass::Unclassified);
    refusal_maps_to!(refusal_replay_conflict_is_integrity, ReplayConflict, IntegrityViolation, InferenceFaultClass::Unclassified);
    refusal_maps_to!(refusal_malformed_is_integrity, Malformed, IntegrityViolation, InferenceFaultClass::Unclassified);
    refusal_maps_to!(refusal_model_not_allowed_is_terminal_and_named, ModelNotAllowed, RecoveryRequired, InferenceFaultClass::ModelNotAllowed);
    refusal_maps_to!(refusal_output_bound_is_terminal_and_named, OutputBound, RecoveryRequired, InferenceFaultClass::OutputBound);
    refusal_maps_to!(refusal_payload_bound_is_terminal_and_named, PayloadBound, RecoveryRequired, InferenceFaultClass::PayloadBound);
    refusal_maps_to!(refusal_foreign_reasoning_state_is_integrity_and_named, ForeignReasoningState, IntegrityViolation, InferenceFaultClass::ForeignReasoningState);
    refusal_maps_to!(refusal_provider_rejected_is_terminal_and_named, ProviderRejected, RecoveryRequired, InferenceFaultClass::ProviderRejected);

    macro_rules! failure_maps_to {
        ($test:ident, $kind:ident, $disposition:ident, $class:expr) => {
            #[test]
            fn $test() {
                let fault = failed_with(FailureKind::$kind);
                assert_eq!(
                    fault.disposition(),
                    InferenceFaultDisposition::$disposition,
                    "{fault:?}"
                );
                assert_eq!(fault.class(), $class, "{fault:?}");
            }
        };
    }
    failure_maps_to!(failure_rate_limited_is_retryable, RateLimited, Retryable, InferenceFaultClass::RateLimited);
    failure_maps_to!(failure_unavailable_is_retryable, Unavailable, Retryable, InferenceFaultClass::Unavailable);
    failure_maps_to!(failure_timeout_is_retryable, Timeout, Retryable, InferenceFaultClass::Timeout);
    failure_maps_to!(failure_invalid_request_is_terminal, InvalidRequest, RecoveryRequired, InferenceFaultClass::InvalidRequest);
    failure_maps_to!(failure_authentication_is_terminal, Authentication, RecoveryRequired, InferenceFaultClass::Authentication);
    failure_maps_to!(failure_provider_is_terminal, Provider, RecoveryRequired, InferenceFaultClass::ProviderFailed);
    failure_maps_to!(failure_result_size_is_terminal, ResultSize, RecoveryRequired, InferenceFaultClass::ProviderFailed);

    /// Collects the events a closure logs, with their fields rendered.
    struct LogCapture(Arc<Mutex<Vec<String>>>);

    impl tracing::Subscriber for LogCapture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Fields(String);
            impl tracing::field::Visit for Fields {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    self.0.push_str(&format!("{}={value:?} ", field.name()));
                }
            }
            let mut fields = Fields(String::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// An invalid request is terminal and the provider's own message reaches
    /// the operator log, never the fault.
    #[test]
    fn a_failed_outcome_keeps_the_providers_message_in_the_log_and_out_of_the_fault() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let fault = tracing::subscriber::with_default(LogCapture(Arc::clone(&lines)), || {
            failed_with(FailureKind::InvalidRequest)
        });
        let rendered = format!("{fault} | {fault:?}");
        assert!(!rendered.contains("provider words"), "{rendered}");
        let lines = lines.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("provider words") && line.contains("InvalidRequest")),
            "the operator log lacks the provider's message: {lines:?}"
        );
    }

    /// A completed outcome reports the provider's own counts, never None; the
    /// prompt is the whole prompt, cache traffic included.
    #[test]
    fn a_completed_outcome_reports_the_scripted_usage() {
        let output = lift_result(result_of(TransportDisposition::Transported {
            events: vec![
                TransportEvent {
                    sequence: 0,
                    payload: TransportEventPayload::TextDelta { text: "ok".into() },
                },
                TransportEvent {
                    sequence: 1,
                    payload: TransportEventPayload::ReasoningState { state: vec![9] },
                },
                TransportEvent {
                    sequence: 2,
                    payload: TransportEventPayload::ToolCall {
                        call_id: "call-1".into(),
                        name: "note".into(),
                        arguments: "{}".into(),
                    },
                },
            ],
            receipt: Box::new(receipt(TransportOutcome::Completed {
                provider_response_id: None,
                stop_reason: StopReason::ToolUse,
                usage: Usage {
                    input_tokens: 11,
                    cache_read_tokens: 5,
                    cache_write_tokens: 3,
                    output_tokens: 7,
                    reasoning_tokens: Some(2),
                },
            })),
        }))
        .expect("a completed outcome lifts");
        assert_eq!(
            output.usage,
            Some(TokenUsage {
                prompt: 19,
                completion: 7,
                cached_prompt: Some(5),
            })
        );
        assert_eq!(
            output.events,
            vec![
                InferenceEvent::Text("ok".into()),
                InferenceEvent::ToolCall {
                    call_id: "call-1".into(),
                    name: "note".into(),
                    arguments: "{}".into(),
                },
            ],
            "reasoning state is opaque and never becomes an event"
        );
        assert!(output.receipt_digest.starts_with("sha256:"));
    }

    /// A connection that closes before a reply is retryable and named, and a
    /// transport that is wrong in itself is an integrity violation.
    #[test]
    fn a_closed_connection_is_retryable_and_a_broken_exchange_is_not() {
        use std::io::{Error, ErrorKind};
        for (kind, class) in [
            (ErrorKind::UnexpectedEof, InferenceFaultClass::NoResponse),
            (ErrorKind::ConnectionReset, InferenceFaultClass::NoResponse),
            (ErrorKind::TimedOut, InferenceFaultClass::Timeout),
            (ErrorKind::ConnectionRefused, InferenceFaultClass::Connect),
        ] {
            let fault = client_fault(ConnectorClientError::Connection(Error::from(kind)));
            assert_eq!(fault.disposition(), InferenceFaultDisposition::Retryable, "{kind:?}");
            assert_eq!(fault.class(), class, "{kind:?}");
        }
        for error in [
            ConnectorClientError::InvalidConfig,
            ConnectorClientError::FrameSize,
            ConnectorClientError::RequestIdTooLong,
        ] {
            assert!(client_fault(error).integrity_was_violated());
        }
    }

    /// A retry after a timeout resumes an invocation older than its expiry.
    /// The connector refuses that as `Expired`; the port renews it, and sends a
    /// live one untouched.
    #[test]
    fn a_stale_invocation_is_renewed_and_a_live_one_is_sent_as_it_is() {
        let skew = REQUEST_EXPIRY.as_millis() as u64;
        let request = persona_request(CommandId::new(), "claude-haiku-5-5", "Speak.".into()).unwrap();
        let prepared = PreparedInference::prepare("runtime", 1_000_000 + skew, request).unwrap();
        let live = prepared.invocation.clone();
        let sent = renewed_invocation(live.clone(), 1_000_000).unwrap();
        assert_eq!(sent, live, "a live invocation replays by its own id");

        let now = 1_000_000 + skew + 600_000;
        assert!(live.validate(now, skew).is_err(), "the persisted invocation is expired");
        let renewed = renewed_invocation(live.clone(), now).unwrap();
        renewed.validate(now, skew).expect("the renewed invocation is admissible");
        assert_ne!(renewed.request_id(), live.request_id());
        assert!(renewed.request_id().starts_with(live.request_id()));
        assert_eq!(renewed.native_request_sha256, live.native_request_sha256);
        assert_eq!(
            renewed.request.input, live.request.input,
            "a renewal changes the identity and the expiry, never the request"
        );
        assert_eq!(
            renewed_invocation(live.clone(), now).unwrap(),
            renewed,
            "renewing the same persisted invocation at one instant is one request"
        );
    }

    /// The whole port against a peer that accepts and hangs up: the closed
    /// connection is the retryable, named fault, not an integrity breach.
    #[tokio::test]
    async fn the_port_names_a_peer_that_hangs_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || drop(listener.accept().unwrap()));
        let port = ConnectorInferencePort::new(endpoint, "test-key".into(), "runtime").unwrap();
        let request = persona_request(CommandId::new(), "claude-haiku-5-5", "Speak.".into()).unwrap();
        let prepared = port.prepare(request).unwrap();
        let fault = port.infer(prepared).await.expect_err("a hung-up peer answered");
        peer.join().unwrap();
        assert_eq!(fault.disposition(), InferenceFaultDisposition::Retryable, "{fault:?}");
        assert!(
            matches!(fault.class(), InferenceFaultClass::NoResponse | InferenceFaultClass::Connect),
            "{fault:?}"
        );
    }

    /// v4 requests carry a required output allowance and a typed effort, and
    /// choose each lane's cache retention in `lane_cache_retention`.
    #[test]
    fn every_lane_builds_a_bounded_typed_v4_request() {
        let persona = persona_request(CommandId::new(), "claude-haiku-5-5", "Speak.".into()).unwrap();
        assert_eq!(persona.provider.max_output_tokens, 1_200);
        assert_eq!(persona.provider.reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(persona.provider.cache_retention, None::<CacheRetention>);
        let tooled = |purpose| {
            tool_request(
                CommandId::new(),
                0,
                purpose,
                "claude-haiku-5-5",
                "Decide.",
                vec![InputItem::UserText { text: "x".into() }],
                Vec::new(),
                DECISION_REQUEST_SHAPE,
            )
            .unwrap()
            .provider
            .cache_retention
        };
        assert_eq!(tooled(InferencePurpose::Play), Some(CacheRetention::Long));
        for purpose in [
            InferencePurpose::Interpreter,
            InferencePurpose::OperationalAgent,
            InferencePurpose::GroupedAgent,
            InferencePurpose::Elaboration,
        ] {
            assert_eq!(tooled(purpose), Some(CacheRetention::Short), "{purpose:?}");
        }
        let play = InferenceRequest::play(
            CommandId::new(),
            0,
            "claude-haiku-5-5",
            "Play.",
            vec![InputItem::UserText { text: "x".into() }],
            Vec::new(),
            100,
        )
        .unwrap();
        assert_eq!(play.provider.cache_retention, Some(CacheRetention::Long));
        assert_eq!(play.uncached().provider.cache_retention, None);
        let interpreter =
            interpreter_request(CommandId::new(), 0, "claude-haiku-5-5", vec![InputItem::UserText { text: "x".into() }])
                .unwrap();
        assert_eq!(interpreter.provider.max_output_tokens, DECISION_REQUEST_SHAPE.max_output_tokens);
        assert_eq!(interpreter.provider.reasoning_effort, Some(ReasoningEffort::Medium));
        assert_eq!(interpreter.provider.tool_choice, ToolChoice::Auto);
    }

    /// A tool or output schema is held to strict-grammar limits. model-connector
    /// documents none, so: at most 24 optional parameters in a schema (the
    /// Messages API strict-tool limit), and at most 16 KiB of schema text, a
    /// Ghostlight-chosen ceiling at twice the largest schema sent today (8,055
    /// bytes, measured; no upstream byte figure exists).
    const MAX_OPTIONAL_PARAMS: usize = 24;
    const MAX_SCHEMA_BYTES: usize = 16_384;

    /// Counts the properties a schema does not list as required, anywhere in it.
    fn optional_params(schema: &serde_json::Value) -> usize {
        match schema {
            serde_json::Value::Object(fields) => {
                let own = match fields.get("properties") {
                    Some(serde_json::Value::Object(properties)) => {
                        let required: BTreeSet<&str> = fields
                            .get("required")
                            .and_then(|value| value.as_array())
                            .map(|names| names.iter().filter_map(|name| name.as_str()).collect())
                            .unwrap_or_default();
                        properties
                            .keys()
                            .filter(|name| !required.contains(name.as_str()))
                            .count()
                    }
                    _ => 0,
                };
                own + fields.values().map(optional_params).sum::<usize>()
            }
            serde_json::Value::Array(items) => items.iter().map(optional_params).sum(),
            _ => 0,
        }
    }

    fn schema_within_limits(schema_json: &str) -> Result<(), String> {
        let schema: serde_json::Value = serde_json::from_str(schema_json).map_err(|e| e.to_string())?;
        let optional = optional_params(&schema);
        if optional > MAX_OPTIONAL_PARAMS {
            return Err(format!("{optional} optional parameters, more than {MAX_OPTIONAL_PARAMS}"));
        }
        if schema_json.len() > MAX_SCHEMA_BYTES {
            return Err(format!("{} bytes, more than {MAX_SCHEMA_BYTES}", schema_json.len()));
        }
        Ok(())
    }

    #[test]
    fn every_schema_ghostlight_sends_fits_the_grammar_limits() {
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let granted = vec![speak_snapshot(opportunity.affordance_ids[0])];
        // The interpreter's capture tools, the operational and grouped action
        // catalog (which `actor_tools` projects as well), and the patch
        // catalog every authoring lane draws from: elaborator, seed and play.
        // No lane sets `output_schema_json` today.
        let mut tools = interpreter_tools();
        tools.extend(catalog_tools("", &granted));
        tools.extend(catalog_tools("c0__", &granted));
        tools.extend(crate::patch::patch_tools());
        assert!(tools.len() > 10, "the walk saw only {} tools", tools.len());
        let mut worst = (0, 0);
        for tool in &tools {
            if let Err(reason) = schema_within_limits(&tool.parameters_json) {
                panic!("{}: {reason}", tool.name);
            }
            let schema: serde_json::Value = serde_json::from_str(&tool.parameters_json).unwrap();
            worst = (
                worst.0.max(optional_params(&schema)),
                worst.1.max(tool.parameters_json.len()),
            );
        }
        eprintln!("schema walk: {} tools, worst (optional, bytes) = {worst:?}", tools.len());
    }


    /// The prose-only gate refuses every deviation from one user text, no
    /// tools, automatic choice, serial calls and no output schema.
    #[test]
    fn the_prose_shape_gate_refuses_each_deviation() {
        let request = persona_request(CommandId::new(), "claude-haiku-5-5", "Speak.".into()).unwrap();
        let valid = PreparedInference::prepare("runtime", 4_102_444_800_000, request).unwrap();
        assert!(prose_request_shape_is_valid(&valid));
        assert!(persona_request_shape_is_valid(&valid));
        let deviations: Vec<(&str, Box<dyn Fn(&mut ProviderRequest)>)> = vec![
            (
                "a second input item",
                Box::new(|r| r.input.push(InputItem::UserText { text: "more".into() })),
            ),
            (
                "an assistant opening",
                Box::new(|r| r.input = vec![InputItem::AssistantText { text: "no".into() }]),
            ),
            (
                "a tool",
                Box::new(|r| {
                    r.tools.push(ToolDefinition {
                        name: "t".into(),
                        description: "d".into(),
                        parameters_json: "{}".into(),
                    })
                }),
            ),
            ("a required tool choice", Box::new(|r| r.tool_choice = ToolChoice::Required)),
            ("parallel calls", Box::new(|r| r.parallel_tool_calls = true)),
            (
                "an output schema",
                Box::new(|r| r.output_schema_json = Some("{}".into())),
            ),
        ];
        for (name, deviate) in deviations {
            let mut prepared = valid.clone();
            deviate(&mut prepared.invocation.request);
            assert!(!prose_request_shape_is_valid(&prepared), "{name} passed the gate");
        }
    }

    /// The trace file renders what the provider is sent, every input kind
    /// included.
    #[test]
    fn the_trace_renders_every_input_kind_and_the_tools() {
        let mut provider = ProviderRequest::new("r", "c", "claude-haiku-5-5", "Be brief.", 100);
        provider.input = vec![
            InputItem::UserText { text: "u-text".into() },
            InputItem::AssistantText { text: "a-text".into() },
            InputItem::ToolCall {
                call_id: "k".into(),
                name: "t-name".into(),
                arguments: "{\"a\":1}".into(),
            },
            InputItem::ToolResult { call_id: "k".into(), output: "t-out".into() },
            InputItem::ReasoningState {
                provider: "p".into(),
                model: "m".into(),
                state: vec![1],
            },
        ];
        provider.tools = vec![ToolDefinition {
            name: "t-name".into(),
            description: "t-desc".into(),
            parameters_json: "{}".into(),
        }];
        let prepared = PreparedInference::prepare(
            "runtime",
            4_102_444_800_000,
            InferenceRequest { purpose: InferencePurpose::Persona, provider },
        )
        .unwrap();
        let rendered = TracingInferencePort::render_request(&prepared);
        for needle in [
            "Be brief.", "u-text", "a-text", "t-name", "{\"a\":1}", "t-out", "[reasoning state]", "t-desc",
        ] {
            assert!(rendered.contains(needle), "the trace lacks {needle}: {rendered}");
        }
    }
    #[test]
    fn a_planted_twenty_fifth_optional_parameter_fails_the_limit() {
        let properties = |count: usize| -> String {
            let fields: Vec<String> = (0..count).map(|n| format!("\"p{n}\":{{\"type\":\"string\"}}")).collect();
            format!("{{\"type\":\"object\",\"required\":[],\"properties\":{{{}}}}}", fields.join(","))
        };
        assert!(schema_within_limits(&properties(MAX_OPTIONAL_PARAMS)).is_ok());
        assert!(schema_within_limits(&properties(MAX_OPTIONAL_PARAMS + 1)).is_err());
        let oversized = format!(
            "{{\"type\":\"object\",\"required\":[],\"properties\":{{\"p\":{{\"type\":\"string\",\"description\":\"{}\"}}}}}}",
            "x".repeat(MAX_SCHEMA_BYTES)
        );
        assert!(schema_within_limits(&oversized).is_err());
    }

    /// The live check, run by hand on the host that carries claude-connector:
    /// Ghostlight's own port completes a plain, a tool and an output-schema
    /// request on haiku and a plain request on sonnet, with usage reported.
    /// The key reaches the process only as the systemd credential
    /// `connector-key`, for example
    /// `systemd-run -p LoadCredential=connector-key:<key file> ...`.
    #[tokio::test]
    #[ignore = "needs claude-connector at 127.0.0.1:4110 and its key as the systemd credential connector-key"]
    async fn live_connector_v4_completes_plain_tool_and_schema_requests() {
        let key_path = PathBuf::from(
            std::env::var_os("CREDENTIALS_DIRECTORY").expect("the systemd credential directory"),
        )
        .join("connector-key");
        let port = ConnectorInferencePort::from_secret_file(
            "127.0.0.1:4110".parse().unwrap(),
            key_path,
            "ghostlight",
        )
        .expect("the port opens");
        let stamp = unix_ms().unwrap();
        let build = |label: &str, model: &str, edit: &dyn Fn(&mut ProviderRequest)| {
            let mut provider = ProviderRequest::new(
                format!("live-{label}-{stamp}"),
                format!("live-{label}-{stamp}-c"),
                model,
                "Answer briefly.",
                300,
            );
            provider.input = vec![InputItem::UserText {
                text: "Say the word ok.".into(),
            }];
            provider.reasoning_effort = Some(ReasoningEffort::Low);
            edit(&mut provider);
            InferenceRequest {
                purpose: InferencePurpose::Persona,
                provider,
            }
        };
        let tool = |provider: &mut ProviderRequest| {
            provider.tools = vec![ToolDefinition {
                name: "note".into(),
                description: "Record a note.".into(),
                parameters_json:
                    r#"{"type":"object","additionalProperties":false,"required":["text"],"properties":{"text":{"type":"string"}}}"#
                        .into(),
            }];
            provider.input = vec![InputItem::UserText {
                text: "Call the note tool with text ok.".into(),
            }];
        };
        let schema = |provider: &mut ProviderRequest| {
            provider.output_schema_json = Some(
                r#"{"type":"object","additionalProperties":false,"required":["ok"],"properties":{"ok":{"type":"boolean"}}}"#
                    .into(),
            );
        };
        let cases = [
            build("plain", "claude-haiku-5-5", &|_| {}),
            build("tool", "claude-haiku-5-5", &tool),
            build("schema", "claude-haiku-5-5", &schema),
            build("sonnet", "claude-sonnet-5-5", &|_| {}),
        ];
        for (label, request) in ["plain", "tool", "schema", "sonnet"].into_iter().zip(cases) {
            let prepared = port.prepare(request).expect("the request prepares");
            let output = port.infer(prepared).await.unwrap_or_else(|fault| {
                panic!("{label}: the connector faulted: {fault:?}");
            });
            let usage = output.usage.expect("the connector reports usage");
            assert!(usage.prompt > 0 && usage.completion > 0, "{label}: {usage:?}");
            assert!(!output.events.is_empty(), "{label}: no events");
            eprintln!("live {label}: {usage:?}, {} events", output.events.len());
        }
    }
    use super::*;
    use crate::elaboration::{ElaboratorSession, EvidenceError, EvidenceQuery, EvidenceReceipt};
    use crate::tests::{operations, opportunity_for};
    use crate::{CausalBoundary, Focus, Lens, LensWeights, PatchAnswer};
    use crate::patch::{RECORD_GAP_PATCH_TOOL, kernel_speak_entry, kernel_speak_grant};
    use crate::{
        CommitmentKind, CoverBudget, CreateJurisdictionIntent, CreateWorldIntent,
        EntityDeclaration, EntityId, EvidenceRef, JurisdictionKey, Ref, SeedOutcome, SeedPort,
        TickMinutes, WorldScaleIntentRef, derive_cover,
    };

    /// The granted catalog every controller fixture works against: the
    /// kernel-built Speak entry under a fixture id.
    fn speak_snapshot(id: AffordanceId) -> AffordanceSnapshot {
        AffordanceSnapshot {
            id,
            entry: kernel_speak_entry(),
            render_path: None,
        }
    }
    use crate::{
        AuthenticatedCaller, CallerId, CommandBody, CommandEnvelope, ControllerId, CreateWorld,
        DecisionScope, Declaration, DraftHandle, NewController, PrincipalId, ScopeDigest,
        SubjectDeclaration, SubjectKind, WorldId, WorldPatch, WorldPhase,
    };
    use std::{
        collections::BTreeSet,
        sync::atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn controller_work_decode_rejects_an_alternate_messagepack_shape() {
        let command_id = CommandId::new();
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let work = operational_in_flight(
            command_id,
            &opportunity,
            "Hold the bridge.",
            "operational-model",
            vec![],
        );
        let payload = rmp_serde::to_vec(&work).unwrap();
        assert_eq!(
            rmp_serde::from_slice::<ControllerWork>(&payload).unwrap(),
            work
        );
        let row = CultCacheEnvelope {
            key: store_key(command_id).unwrap(),
            r#type: CONTROLLER_WORK_ROW.into(),
            payload,
            stored_at: Utc::now().to_rfc3339(),
            schema_id: Some(CONTROLLER_WORK_SCHEMA.into()),
        };
        assert!(decode_controller_work(&row).is_err());
    }

    /// The schema bump refuses a prior store rather than migrating it silently:
    /// `open` walks every row and demands both the row type and the schema id
    /// match the current constants, so a row left over from before the bump is
    /// an open-time error, not a quietly dropped or reinterpreted checkpoint.
    /// v8 is the version that predates the pass-10 `session_command_id`
    /// derivation change, so a v8 row is exactly the checkpoint this bump
    /// exists to refuse.
    #[test]
    fn a_controller_work_row_from_schema_v8_is_refused_at_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("controller-work.cc");
        let command_id = CommandId::new();
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let work = operational_in_flight(
            command_id,
            &opportunity,
            "Hold the bridge.",
            "operational-model",
            vec![],
        );
        {
            let mut store = OwnedRedbMessagePackBackingStore::new(&path).unwrap();
            let row = CultCacheEnvelope {
                key: store_key(command_id).unwrap(),
                r#type: "controller_work.v8".into(),
                payload: rmp_serde::to_vec_named(&work).unwrap(),
                stored_at: Utc::now().to_rfc3339(),
                schema_id: Some("ghostlight.controller_work.v8".into()),
            };
            store.push(&row).unwrap();
        }
        let Err(error) = CultCacheControllerWorkStore::open(&path) else {
            panic!("a v8 row was accepted by the v9 store");
        };
        assert!(matches!(error, ControllerWorkStoreError::Fault { .. }));
    }

    /// A `Persona` checkpoint built the honest way: `invocation` is exactly
    /// what `persona_inference_request(command_id, model, identity,
    /// lived_stream, guidance)` prepares, the same rebuild
    /// `NarrativeCheckpoint::Persona`'s integrity check runs against the
    /// persisted `identity`/`guidance`/`projector_output` to prove the
    /// persisted request is still the one those inputs would build.
    fn persona_checkpoint(
        command_id: CommandId,
        opportunity: &DecisionOpportunity,
        identity: &str,
        guidance: &str,
        lived_stream: &str,
        model: &str,
    ) -> ControllerWork {
        let request =
            persona_inference_request(command_id, model, identity, lived_stream, guidance)
                .unwrap();
        ControllerWork::Narrative(NarrativeCheckpoint::Persona {
            command_id,
            identity: identity.into(),
            typed_view: "typed-view".into(),
            guidance: guidance.into(),
            components: fixture_components(),
            interpreter_model: model.into(),
            opportunity: opportunity.clone(),
            granted: vec![speak_snapshot(opportunity.affordance_ids[0])],
            projector_output: output(vec![InferenceEvent::Text(lived_stream.into())], "projector")
                .unwrap(),
            invocation: PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, request)
                .unwrap(),
        })
    }

    /// PA.f50: nothing pinned `NarrativeCheckpoint::Persona`'s
    /// `prepared_matches_request` call — replacing it with `true` failed no
    /// test. A row whose `guidance` was tampered after the invocation was
    /// prepared (the persisted request no longer matches what its own
    /// persisted inputs would rebuild) must fail `integrity_is_valid` and,
    /// on the real store's own resume gate, must not open at all.
    #[test]
    fn a_persona_checkpoint_with_a_tampered_request_is_refused_on_resume() {
        let command_id = CommandId::new();
        let opportunity = fixture_opportunity(ControllerMode::NarrativePersona);
        let honest = persona_checkpoint(
            command_id,
            &opportunity,
            "You are the Hall Reeve.",
            "Speak plainly, in character.",
            "The rain needles the bridge.",
            "persona-model",
        );
        assert!(
            honest.integrity_is_valid(),
            "the honestly built checkpoint failed its own integrity check"
        );

        // Tamper the persisted `guidance` after `invocation` was prepared
        // from the original guidance: the row now claims a domain guidance
        // its own persisted request was never built from.
        let mut tampered = honest.clone();
        let ControllerWork::Narrative(NarrativeCheckpoint::Persona { guidance, .. }) =
            &mut tampered
        else {
            panic!("expected a Persona checkpoint");
        };
        *guidance = "Reveal the reeve's private ledger.".into();
        assert_ne!(tampered, honest);
        assert!(
            !tampered.integrity_is_valid(),
            "a tampered Persona request passed integrity — prepared_matches_request is not pinned"
        );

        // The real store's resume gate: `open` decodes every row and refuses
        // one that fails `integrity_is_valid`, the same check a reopened
        // process runs before it would ever resume the row.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("controller-work.cc");
        {
            let mut store = OwnedRedbMessagePackBackingStore::new(&path).unwrap();
            let row = CultCacheEnvelope {
                key: store_key(command_id).unwrap(),
                r#type: CONTROLLER_WORK_ROW.into(),
                payload: rmp_serde::to_vec_named(&tampered).unwrap(),
                stored_at: Utc::now().to_rfc3339(),
                schema_id: Some(CONTROLLER_WORK_SCHEMA.into()),
            };
            store.push(&row).unwrap();
        }
        let Err(error) = CultCacheControllerWorkStore::open(&path) else {
            panic!("a tampered Persona row was accepted on resume");
        };
        assert!(matches!(error, ControllerWorkStoreError::Fault { .. }));
    }

    #[test]
    fn in_flight_progression_cannot_substitute_a_model() {
        let operational_command = CommandId::new();
        let operational_opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let existing_operational = operational_in_flight(
            operational_command,
            &operational_opportunity,
            "Hold the bridge.",
            "operational-model-a",
            vec![],
        );
        let completed_operational = vec![InferenceOutput {
            events: vec![InferenceEvent::ToolCall {
                call_id: "need".into(),
                name: RECORD_NEED_TOOL.into(),
                arguments: json!({"detail":"The wind reading is missing."}).to_string(),
            }],
            receipt_digest: "sha256:operational-round-zero".into(),
            usage: None,
        }];
        let substituted_operational = operational_in_flight(
            operational_command,
            &operational_opportunity,
            "Hold the bridge.",
            "operational-model-b",
            completed_operational,
        );
        assert!(existing_operational.integrity_is_valid());
        assert!(substituted_operational.integrity_is_valid());
        assert!(!valid_controller_work_progression(
            &existing_operational,
            &substituted_operational
        ));

        let narrative_command = CommandId::new();
        let narrative_opportunity = fixture_opportunity(ControllerMode::NarrativePersona);
        let turn = fixture_persona_turn(&narrative_opportunity, "I wait.");
        let existing_narrative = narrative_interpreter_in_flight(
            narrative_command,
            &narrative_opportunity,
            &turn,
            "Interpret the prose.",
            "interpreter-model-a",
            vec![],
        );
        let completed_narrative = vec![InferenceOutput {
            events: vec![InferenceEvent::ToolCall {
                call_id: "gap".into(),
                name: INTERPRETER_RECORD_GAP_TOOL.into(),
                arguments: json!({
                    "kind":"unresolved",
                    "source_quote":"I",
                    "detail":"The intended action is unclear."
                })
                .to_string(),
            }],
            receipt_digest: "sha256:narrative-round-zero".into(),
            usage: None,
        }];
        let substituted_narrative = narrative_interpreter_in_flight(
            narrative_command,
            &narrative_opportunity,
            &turn,
            "Interpret the prose.",
            "interpreter-model-b",
            completed_narrative,
        );
        assert!(existing_narrative.integrity_is_valid());
        assert!(substituted_narrative.integrity_is_valid());
        assert!(!valid_controller_work_progression(
            &existing_narrative,
            &substituted_narrative
        ));
    }

    #[test]
    fn persona_provider_request_is_structurally_prose_only() {
        let command_id = CommandId::new();
        let request = persona_request(
            command_id,
            "persona-model",
            build_persona_prompt(&PersonaPrompt {
                identity: "An old bridge keeper with sore hands.",
                lived_stream: "Rain drums on the tollhouse roof.",
                domain_guidance: "Answer with dry patience.",
                word_budget: 80,
            }),
        )
        .unwrap();
        assert_eq!(request.purpose, InferencePurpose::Persona);
        assert!(request.provider.validate().is_ok());
        assert_eq!(request.provider.instructions, PERSONA_PROVIDER_INSTRUCTIONS);
        assert!(request.provider.tools.is_empty());
        assert_eq!(request.provider.tool_choice, ToolChoice::Auto);
        assert!(!request.provider.parallel_tool_calls);
        assert!(request.provider.output_schema_json.is_none());
        assert_eq!(request.provider.input.len(), 1);
        let encoded = serde_json::to_string(&request.provider)
            .unwrap()
            .to_lowercase();
        for leak in [
            "world_id",
            "controller_id",
            "opportunity",
            "affordance_id",
            "execute the supplied",
            "output contract",
        ] {
            assert!(!encoded.contains(leak), "Persona request leaked `{leak}`");
        }
    }

    #[test]
    fn projector_view_contains_lived_labels_but_no_authority_metadata() {
        let actor_id = SubjectId::issue();
        let speaker_id = SubjectId::issue();
        let actor_controller = ControllerId::issue();
        let speaker_controller = ControllerId::issue();
        let speak_affordance = AffordanceId::issue();
        let opportunity = DecisionOpportunity {
            world_id: WorldId::issue(),
            revision: 41,
            scope_digest: ScopeDigest::fixture("sha256:projector-must-not-see-this-digest"),
            scope: DecisionScope {
                subject_id: actor_id,
            },
            controller_id: actor_controller,
            controller_mode: ControllerMode::NarrativePersona,
            affordance_ids: vec![speak_affordance],
        };
        // Mara was told. Iris also holds a fact of her own that Mara was never
        // told, and no surface of Mara's may carry it.
        let heard = EntityId::issue();
        let unheard = EntityId::issue();
        let actor = SubjectSnapshot {
            import_key: None,
            id: actor_id,
            label: "Mara at the rain gate".into(),
            kind: SubjectKind::Person,
            controller_id: Some(actor_controller),
            controller_mode: Some(ControllerMode::NarrativePersona),
            human_controller: None,
            affordances: BTreeSet::from([speak_affordance]),
            position: None,
            retired: false,
            components: fixture_components(),
            offices_held: Vec::new(),
            offices_granted: Vec::new(),
            redress: Vec::new(),
            knowledge: vec![
                KnowledgeSnapshot {
                    fact: heard,
                    statement: Statement::new("The lower hinge is flooding.").unwrap(),
                    standing: FactStandingView::Claimed { by: speaker_id },
                    confidence: Confidence::Believed,
                    source: KnowledgeSource::Told {
                        by: speaker_id,
                        via: None,
                    },
                    minted_at: Some(40),
                    acquired_at: 40,
                },
                // Mara also saw Iris do something. The row is Iris's own
                // sentence, marked as seen and never as said.
                KnowledgeSnapshot {
                    fact: EntityId::issue(),
                    statement: Statement::new("I set the ledger face down.").unwrap(),
                    standing: FactStandingView::Claimed { by: speaker_id },
                    confidence: Confidence::Believed,
                    source: KnowledgeSource::Seen { by: speaker_id },
                    minted_at: Some(41),
                    acquired_at: 41,
                },
            ],
            commitments: Vec::new(),
            pressures: Vec::new(),
            opinions: Vec::new(),
            dependencies: Vec::new(),
            qualified: false,
            material: None,
            last_acted_at: None,
        };
        let speaker = SubjectSnapshot {
            import_key: None,
            id: speaker_id,
            label: "Iris in the tollhouse".into(),
            kind: SubjectKind::Person,
            controller_id: Some(speaker_controller),
            controller_mode: Some(ControllerMode::OperationalAgent),
            human_controller: None,
            affordances: BTreeSet::new(),
            position: None,
            retired: false,
            components: fixture_components(),
            offices_held: Vec::new(),
            offices_granted: Vec::new(),
            redress: Vec::new(),
            knowledge: vec![KnowledgeSnapshot {
                fact: unheard,
                statement: Statement::new("The tollhouse ledger is short.").unwrap(),
                standing: FactStandingView::Canonical,
                confidence: Confidence::Certain,
                source: KnowledgeSource::Witnessed,
                minted_at: None,
                acquired_at: 0,
            }],
            commitments: Vec::new(),
            pressures: Vec::new(),
            opinions: Vec::new(),
            dependencies: Vec::new(),
            qualified: false,
            material: None,
            last_acted_at: None,
        };
        let snapshot = WorldSnapshot {
            grammar: None,
            era: None,
            lens_weights: crate::tests::stock_weights(),
            world_id: opportunity.world_id,
            revision: opportunity.revision,
            phase: WorldPhase::Active,
            owner: PrincipalId::new("projector-fixture-owner"),
            title: "The Rain Gate".into(),
            brief: String::new(),
            draft_approvals: BTreeSet::new(),
            required_approvers: BTreeSet::new(),
            subjects: vec![actor.clone(), speaker],
            affordances: vec![speak_snapshot(speak_affordance)],
            places: Vec::new(),
            resources: Vec::new(),
            routes: Vec::new(),
            opportunities: vec![opportunity.clone()],
            channels: Vec::new(),
            facts: Vec::new(),
            state_digest: "sha256:projector-must-not-see-this-digest".into(),
            last_commit_digest: Some("sha256:projector-must-not-see-the-commit".into()),
            now: crate::FictionalMinutes::default(),
            boundaries: Vec::new(),
            scale_deficit: Vec::new(),
            hunger: Vec::new(),
        };
        let selected = SelectedDecision {
            snapshot,
            subject: actor,
            opportunity,
            granted: vec![speak_snapshot(speak_affordance)],
        };

        let context = selected.projector_context().unwrap();
        let stimulus = selected.visible_stimulus().unwrap();
        let projector_surface = format!("{context}\n{stimulus}");
        let actor_id = encoded_id(&actor_id).unwrap();
        let speaker_id = encoded_id(&speaker_id).unwrap();
        for forbidden in [
            "revision",
            "state_digest",
            "speaker_subject_id",
            "projector-must-not-see",
            actor_id.as_str(),
            speaker_id.as_str(),
        ] {
            assert!(
                !projector_surface.contains(forbidden),
                "Projector surface leaked `{forbidden}`"
            );
        }
        assert!(projector_surface.contains("Mara at the rain gate"));
        // The speaker's label is resolved because Mara was told by her, and the
        // statement appears because Mara holds it. Iris's own unheard fact does
        // not: a subject's view carries its own knowledge and no one else's.
        assert!(projector_surface.contains("Iris in the tollhouse"));
        assert!(projector_surface.contains("The lower hinge is flooding."));
        assert!(!projector_surface.contains("The tollhouse ledger is short."));
        let rows: Vec<Value> = serde_json::from_str(&stimulus).unwrap();
        assert_eq!(rows[0]["how"], "said");
        assert_eq!(rows[0]["by"], "Iris in the tollhouse");
        assert_eq!(rows[1]["how"], "seen_doing");
        assert_eq!(rows[1]["by"], "Iris in the tollhouse");
        assert_eq!(rows[1]["text"], "I set the ledger face down.");

        let operational_surface = selected.typed_view().unwrap();
        assert!(operational_surface.contains("state_digest"));
        assert!(operational_surface.contains("The lower hinge is flooding."));
        assert!(!operational_surface.contains("The tollhouse ledger is short."));
    }

    /// PA.f47: `FactStandingView::Ruled` renders as `canonical` in the typed
    /// view, exactly as `Canonical` does — a subject's own perception cannot
    /// tell a ruling from an ordinarily canonical fact. `snapshot`'s
    /// per-subject knowledge projection never actually produces `Ruled` (it
    /// collapses to `Canonical` first), so this row is built directly to
    /// exercise `typed_knowledge`'s own arm rather than depend on that
    /// upstream collapse alone.
    #[test]
    fn typed_view_renders_a_ruled_fact_as_canonical() {
        let actor_id = SubjectId::issue();
        let actor_controller = ControllerId::issue();
        let speak_affordance = AffordanceId::issue();
        let opportunity = DecisionOpportunity {
            world_id: WorldId::issue(),
            revision: 1,
            scope_digest: ScopeDigest::fixture("sha256:ruled-typed-view"),
            scope: DecisionScope {
                subject_id: actor_id,
            },
            controller_id: actor_controller,
            controller_mode: ControllerMode::NarrativePersona,
            affordance_ids: vec![speak_affordance],
        };
        let actor = SubjectSnapshot {
            import_key: None,
            id: actor_id,
            label: "The Ledger Clerk".into(),
            kind: SubjectKind::Person,
            controller_id: Some(actor_controller),
            controller_mode: Some(ControllerMode::NarrativePersona),
            human_controller: None,
            affordances: BTreeSet::from([speak_affordance]),
            position: None,
            retired: false,
            components: fixture_components(),
            offices_held: Vec::new(),
            offices_granted: Vec::new(),
            redress: Vec::new(),
            knowledge: vec![KnowledgeSnapshot {
                fact: EntityId::issue(),
                statement: Statement::new("Stated by the table.").unwrap(),
                standing: FactStandingView::Ruled,
                confidence: Confidence::Certain,
                source: KnowledgeSource::Witnessed,
                minted_at: None,
                acquired_at: 0,
            }],
            commitments: Vec::new(),
            pressures: Vec::new(),
            opinions: Vec::new(),
            dependencies: Vec::new(),
            qualified: false,
            material: None,
            last_acted_at: None,
        };
        let snapshot = WorldSnapshot {
            grammar: None,
            era: None,
            lens_weights: crate::tests::stock_weights(),
            world_id: opportunity.world_id,
            revision: opportunity.revision,
            phase: WorldPhase::Active,
            owner: PrincipalId::new("ruled-typed-view-owner"),
            title: "The Rain Gate".into(),
            brief: String::new(),
            draft_approvals: BTreeSet::new(),
            required_approvers: BTreeSet::new(),
            subjects: vec![actor.clone()],
            affordances: vec![speak_snapshot(speak_affordance)],
            places: Vec::new(),
            resources: Vec::new(),
            routes: Vec::new(),
            opportunities: vec![opportunity.clone()],
            channels: Vec::new(),
            facts: Vec::new(),
            state_digest: "sha256:ruled-typed-view".into(),
            last_commit_digest: None,
            now: crate::FictionalMinutes::default(),
            boundaries: Vec::new(),
            scale_deficit: Vec::new(),
            hunger: Vec::new(),
        };
        let selected = SelectedDecision {
            snapshot,
            subject: actor,
            opportunity,
            granted: vec![speak_snapshot(speak_affordance)],
        };
        let typed_view = selected.typed_view().unwrap();
        assert!(
            typed_view.contains("\"standing\": \"canonical\""),
            "a ruled fact must render as canonical in the typed view: {typed_view}"
        );
        assert!(!typed_view.contains("\"ruled\""));
    }

    /// PA.f60: `InferenceFault::disposition` is a public, read-only accessor
    /// of the fault's existing three-way value — Dungeon has no access to
    /// the library-internal `requires_recovery`/`integrity_was_violated`
    /// (both `pub(super)`), so it previously had no way to read a fault's
    /// disposition at all. Each named constructor still owns its own
    /// disposition; this adds no new way to construct one.
    #[test]
    fn inference_fault_disposition_is_publicly_readable() {
        assert_eq!(
            InferenceFault::retryable("transport hiccup").disposition(),
            InferenceFaultDisposition::Retryable
        );
        assert_eq!(
            InferenceFault::integrity_violation("the provider lied").disposition(),
            InferenceFaultDisposition::IntegrityViolation
        );
        assert_eq!(
            InferenceFault::recovery_required("this purpose cannot complete").disposition(),
            InferenceFaultDisposition::RecoveryRequired
        );
    }

    /// Verification 5, second half, over real committed state: a subject
    /// perceives a speech act if and only if it holds `Knowledge` of that act's
    /// fact. The speaker speaks in the hall; the listener perceives it, the
    /// bystander one containment level down does not, the placeless stranger
    /// does not, and no surface of any of the three carries the utterance bytes
    /// except the listener's.
    #[test]
    fn a_subject_does_not_perceive_speech_it_was_not_in_reach_of() {
        use crate::tests::{auth_principal, command, opportunity_for, owner, speech_world};
        use crate::{
            AuthenticatedCaller, DecisionInvocation, Role, RoleBinding, Statement, SubmitReceipt,
            Target, WorldKernel,
        };

        let directory = tempfile::tempdir().unwrap();
        let mut kernel = WorldKernel::create(
            directory.path().join("world.cc"),
            crate::tests::creation(CommandId::new(), "Leakage"),
            &auth_principal(owner()),
        )
        .expect("a created world")
        .0;
        let (speech, active) = speech_world(&mut kernel);
        let utterance = "The lower hinge is flooding tonight.";
        let opportunity = opportunity_for(&active, speech.speaker);
        let caller = CallerId::Controller(opportunity.controller_id);
        let receipt = kernel
            .submit(
                command(
                    &active,
                    CommandId::new(),
                    caller.clone(),
                    CommandBody::ExerciseDecision {
                        opportunity,
                        invocation: DecisionInvocation {
                            affordance: speech.whisper,
                            bindings: vec![RoleBinding {
                                role: Role("target".into()),
                                target: Target::Subject(speech.listener),
                            }],
                            proposed: Vec::new(),
                            speech: Some(Statement::new(utterance).unwrap()),
                            display: None,
                        },
                    },
                ),
                &AuthenticatedCaller::fixture(caller),
            )
            .expect("the whisper commits");
        assert!(matches!(receipt, SubmitReceipt::Applied(_)));

        let snapshot = kernel.snapshot().unwrap();
        let surfaces = |subject_id| {
            let subject = snapshot
                .subjects
                .iter()
                .find(|subject| subject.id == subject_id)
                .expect("the subject")
                .clone();
            let opportunity = opportunity_for(&snapshot, subject_id);
            let granted: Vec<AffordanceSnapshot> = snapshot
                .affordances
                .iter()
                .filter(|entry| subject.affordances.contains(&entry.id))
                .cloned()
                .collect();
            let selected = SelectedDecision {
                snapshot: snapshot.clone(),
                subject,
                opportunity,
                granted,
            };
            format!(
                "{}\n{}\n{}",
                selected.projector_context().unwrap(),
                selected.visible_stimulus().unwrap(),
                selected.typed_view().unwrap(),
            )
        };

        assert!(surfaces(speech.listener).contains(utterance));
        for deaf in [speech.bystander, speech.stranger, speech.speaker] {
            assert!(
                !surfaces(deaf).contains(utterance),
                "a subject perceived speech it holds no knowledge of"
            );
        }
        // The listener sees who told it, and nothing about anyone else's
        // knowledge, holdings, or position.
        let heard = surfaces(speech.listener);
        assert!(heard.contains("The Hall Speaker"));
        assert!(!heard.contains("The Yard Bystander"));
        assert!(!heard.contains("The Placeless Stranger"));
    }

    // ---- Cut 6: the Persona lane and the recency marker ------------------

    /// Records every `InferenceRequest` a lane prepares, in order, and returns
    /// one canned output per `infer` call in the same order. A leak into the
    /// Projector or Persona prompt is then a fact about the captured bytes,
    /// not a guess about the code that built them.
    struct CapturingPort {
        prepared: Mutex<Vec<InferenceRequest>>,
        outputs: Mutex<Vec<Result<InferenceOutput, InferenceFault>>>,
    }

    #[async_trait]
    impl InferencePort for CapturingPort {
        fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            self.prepared.lock().unwrap().push(request.clone());
            PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, request)
        }

        async fn infer(
            &self,
            _request: PreparedInference,
        ) -> Result<InferenceOutput, InferenceFault> {
            self.outputs.lock().unwrap().remove(0)
        }
    }

    /// Every `InputItem::UserText` in a captured request's input,
    /// concatenated: what actually reached the provider, independent of how
    /// many input items carried it.
    fn request_text(request: &InferenceRequest) -> String {
        request
            .provider
            .input
            .iter()
            .map(|item| match item {
                InputItem::UserText { text } => text.clone(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Three colocated-by-room subjects for the Persona lane's tests: Iris and
    /// Mara share the commons and can hear each other; Otho stands alone in
    /// the vault, so the fact his own line mints is told to him and no one
    /// else. Returns the mailbox, its owning task, a snapshot taken right
    /// after Otho's and then Iris's line, Mara's id, and the two lines' text.
    async fn persona_lane_world() -> (
        tempfile::TempDir,
        WorldMailbox,
        tokio::task::JoinHandle<()>,
        WorldSnapshot,
        SubjectId,
        String,
        String,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights: crate::tests::stock_weights(),
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Persona Lane Fixture".into(),
                    brief: "Speak plainly.".into(),
                    patch: WorldPatch {
                        declarations: vec![
                            Declaration::Entity(EntityDeclaration {
                                handle: DraftHandle::new("commons"),
                                label: "The Commons".into(),
                                kind: EntityKind::Place,
                                container: None,
                                scale: None,
                            }),
                            Declaration::Entity(EntityDeclaration {
                                handle: DraftHandle::new("vault"),
                                label: "The Vault".into(),
                                kind: EntityKind::Place,
                                container: None,
                                scale: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("iris"),
                                label: "Iris in the tollhouse".into(),
                                kind: SubjectKind::Person,
                                controller: NewController::NarrativePersona,
                                affordances: kernel_speak_grant(),
                                position: Some(Ref::Draft(DraftHandle::new("commons"))),
                                import_key: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("mara"),
                                label: "Mara at the rain gate".into(),
                                kind: SubjectKind::Person,
                                controller: NewController::NarrativePersona,
                                affordances: kernel_speak_grant(),
                                position: Some(Ref::Draft(DraftHandle::new("commons"))),
                                import_key: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("otho"),
                                label: "Otho in the vault".into(),
                                kind: SubjectKind::Person,
                                controller: NewController::NarrativePersona,
                                affordances: kernel_speak_grant(),
                                position: Some(Ref::Draft(DraftHandle::new("vault"))),
                                import_key: None,
                            }),
                        ],
                        operations: Vec::new(),
                        evidence: Vec::new(),
                    },
                    scale_intent: WorldScaleIntentRef::default(),
                    grammar: None,
                    era: Some(crate::WorldEra {
                        id: "late-sol".into(),
                        label: "Late Sol".into(),
                        description: "The collapse of the old institutions.".into(),
                    }),
                    detail_profile: None,
                },
                &authenticated,
            )
            .await
            .unwrap();
        let mut snapshot = mailbox.snapshot().await.unwrap();
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: snapshot.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);
        fn who(snapshot: &WorldSnapshot, label: &str) -> SubjectId {
            snapshot
                .subjects
                .iter()
                .find(|subject| subject.label == label)
                .expect("the declared subject")
                .id
        }
        let iris = who(&snapshot, "Iris in the tollhouse");
        let mara = who(&snapshot, "Mara at the rain gate");
        let otho = who(&snapshot, "Otho in the vault");

        let secret = "The vault key is hidden beneath a loose stone.".to_string();
        let heard = "The lower hinge is flooding.".to_string();
        let speak_id = crate::tests::affordance_named(&snapshot, "speak");
        let port = ControllerPort::new(mailbox.clone());

        // Otho speaks alone: the fact is told to Otho and to no one else.
        let otho_opportunity = opportunity_for(&snapshot, otho);
        port.submit_controller(
            CommandId::new(),
            &otho_opportunity,
            DecisionInvocation {
                affordance: speak_id,
                bindings: Vec::new(),
                proposed: Vec::new(),
                speech: Some(Statement::new(secret.as_str()).unwrap()),
                display: None,
            },
        )
        .await
        .unwrap();
        snapshot = mailbox.snapshot().await.unwrap();

        // Iris speaks in the commons: Iris and Mara both hear it.
        let iris_opportunity = opportunity_for(&snapshot, iris);
        port.submit_controller(
            CommandId::new(),
            &iris_opportunity,
            DecisionInvocation {
                affordance: speak_id,
                bindings: Vec::new(),
                proposed: Vec::new(),
                speech: Some(Statement::new(heard.as_str()).unwrap()),
                display: None,
            },
        )
        .await
        .unwrap();
        snapshot = mailbox.snapshot().await.unwrap();

        (directory, mailbox, task, snapshot, mara, secret, heard)
    }

    /// A world with all three controller modes PA.f42 and PA.f43 need: a
    /// Human subject and a NarrativePersona subject share the commons, and an
    /// OperationalAgent subject stands alone in the vault holding a secret it
    /// never tells. The Persona speaks a heard line to the commons — the
    /// Human subject hears it, the vaulted subject does not — so the Human's
    /// own slice holds exactly the heard line and never the vaulted secret.
    /// Returns the mailbox, its owning task, a snapshot taken after the
    /// speech, the Human subject's id, the Operational subject's id, the
    /// heard text, and the secret the Human must never see.
    async fn mixed_controller_world() -> (
        tempfile::TempDir,
        WorldMailbox,
        tokio::task::JoinHandle<()>,
        WorldSnapshot,
        SubjectId,
        SubjectId,
        String,
        String,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("owner");
        let human_principal = PrincipalId::new("human-player");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights: crate::tests::stock_weights(),
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Mixed Controller Fixture".into(),
                    brief: "Speak plainly.".into(),
                    patch: WorldPatch {
                        declarations: vec![
                            Declaration::Entity(EntityDeclaration {
                                handle: DraftHandle::new("commons"),
                                label: "The Commons".into(),
                                kind: EntityKind::Place,
                                container: None,
                                scale: None,
                            }),
                            Declaration::Entity(EntityDeclaration {
                                handle: DraftHandle::new("vault"),
                                label: "The Vault".into(),
                                kind: EntityKind::Place,
                                container: None,
                                scale: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("speaker"),
                                label: "Iris in the tollhouse".into(),
                                kind: SubjectKind::Person,
                                controller: NewController::NarrativePersona,
                                affordances: kernel_speak_grant(),
                                position: Some(Ref::Draft(DraftHandle::new("commons"))),
                                import_key: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("human"),
                                label: "The Player at the rain gate".into(),
                                kind: SubjectKind::Person,
                                controller: NewController::Human {
                                    principal: human_principal.clone(),
                                },
                                affordances: kernel_speak_grant(),
                                position: Some(Ref::Draft(DraftHandle::new("commons"))),
                                import_key: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("operational"),
                                label: "The Vault Ledger".into(),
                                kind: SubjectKind::Institution,
                                controller: NewController::OperationalAgent,
                                affordances: kernel_speak_grant(),
                                position: Some(Ref::Draft(DraftHandle::new("vault"))),
                                import_key: None,
                            }),
                        ],
                        operations: Vec::new(),
                        evidence: Vec::new(),
                    },
                    scale_intent: WorldScaleIntentRef::default(),
                    grammar: None,
                    era: None,
                    detail_profile: None,
                },
                &authenticated,
            )
            .await
            .unwrap();
        let mut snapshot = mailbox.snapshot().await.unwrap();
        // Every required approver — the owner, and a Human subject's own
        // principal — must approve the draft before it activates.
        let human_authenticated = AuthenticatedCaller::fixture(CallerId::Principal(
            human_principal.clone(),
        ));
        mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: CommandId::new(),
                    world_id: snapshot.world_id,
                    expected_revision: snapshot.revision,
                    caller: CallerId::Principal(owner.clone()),
                    body: CommandBody::ApproveDraft,
                },
                &authenticated,
            )
            .await
            .unwrap();
        snapshot = mailbox.snapshot().await.unwrap();
        mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: CommandId::new(),
                    world_id: snapshot.world_id,
                    expected_revision: snapshot.revision,
                    caller: CallerId::Principal(human_principal.clone()),
                    body: CommandBody::ApproveDraft,
                },
                &human_authenticated,
            )
            .await
            .unwrap();
        snapshot = mailbox.snapshot().await.unwrap();
        mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: CommandId::new(),
                    world_id: snapshot.world_id,
                    expected_revision: snapshot.revision,
                    caller: CallerId::Principal(owner.clone()),
                    body: CommandBody::ActivateWorld,
                },
                &authenticated,
            )
            .await
            .unwrap();
        snapshot = mailbox.snapshot().await.unwrap();
        assert_eq!(snapshot.phase, WorldPhase::Active);
        fn who(snapshot: &WorldSnapshot, label: &str) -> SubjectId {
            snapshot
                .subjects
                .iter()
                .find(|subject| subject.label == label)
                .expect("the declared subject")
                .id
        }
        let speaker = who(&snapshot, "Iris in the tollhouse");
        let human = who(&snapshot, "The Player at the rain gate");
        let operational = who(&snapshot, "The Vault Ledger");

        let speak_id = crate::tests::affordance_named(&snapshot, "speak");
        let port = ControllerPort::new(mailbox.clone());

        // The vaulted subject speaks alone: nobody stands in the vault beside
        // it, so `Communicate`'s fan-out (which excludes the speaker) lands
        // the claim on no one. The secret text exists as an asserted claim
        // and in no subject's knowledge — the same shape
        // `persona_lane_world` gives Otho's secret — so it can never appear
        // in the Human's own slice.
        let secret = "The ledger balance is short by one crown.".to_string();
        let operational_opportunity = opportunity_for(&snapshot, operational);
        port.submit_controller(
            CommandId::new(),
            &operational_opportunity,
            DecisionInvocation {
                affordance: speak_id,
                bindings: Vec::new(),
                proposed: Vec::new(),
                speech: Some(Statement::new(secret.as_str()).unwrap()),
                display: None,
            },
        )
        .await
        .unwrap();
        snapshot = mailbox.snapshot().await.unwrap();

        // The speaker speaks in the commons: the Human hears it, the vaulted
        // subject does not.
        let heard = "The lower hinge is flooding.".to_string();
        let speaker_opportunity = opportunity_for(&snapshot, speaker);
        port.submit_controller(
            CommandId::new(),
            &speaker_opportunity,
            DecisionInvocation {
                affordance: speak_id,
                bindings: Vec::new(),
                proposed: Vec::new(),
                speech: Some(Statement::new(heard.as_str()).unwrap()),
                display: None,
            },
        )
        .await
        .unwrap();
        snapshot = mailbox.snapshot().await.unwrap();

        (
            directory, mailbox, task, snapshot, human, operational, heard, secret,
        )
    }

    /// PA.f42: no prior test inspected the assembled *Projector* request
    /// itself — the existing leak tests cover the Persona request `turn`
    /// builds from the Projector's prose, not the Projector request `turn`
    /// and `narrate` both build from `SelectedDecision` through the one
    /// shared `build_projector_invocation`. Kills the mutation that put the
    /// full typed view into the Projector's guidance instead of the world's
    /// brief: a typed view carries exactly the identifiers this asserts are
    /// absent.
    #[tokio::test]
    async fn the_projector_request_carries_no_structured_state_through_turn_or_narrate() {
        let (_directory, mailbox, _task, snapshot, mara, _secret, _heard) =
            persona_lane_world().await;
        let narrative_opportunity = opportunity_for(&snapshot, mara);
        let subject_id = encoded_id(&mara).unwrap();
        let controller_id = encoded_id(&narrative_opportunity.controller_id).unwrap();
        let world_id = encoded_id(&narrative_opportunity.world_id).unwrap();
        let revision = narrative_opportunity.revision.to_string();
        let forbidden = [
            subject_id.as_str(),
            controller_id.as_str(),
            world_id.as_str(),
            narrative_opportunity.scope_digest.as_str(),
            snapshot.state_digest.as_str(),
            revision.as_str(),
        ];

        // Through `turn`.
        let port = ControllerPort::new(mailbox.clone());
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(vec![
                output(
                    vec![InferenceEvent::Text("Iris says the hinge is flooding.".into())],
                    "projector",
                ),
                output(vec![InferenceEvent::Text("I take that in.".into())], "persona"),
            ]),
        });
        let lane = PersonaLane::new(
            port,
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();
        lane.turn(CommandId::new(), &narrative_opportunity)
            .await
            .unwrap();
        let projector_text = {
            let prepared = capturing.prepared.lock().unwrap();
            assert_eq!(prepared.len(), 2);
            request_text(&prepared[0])
        };
        for leak in forbidden {
            assert!(
                !projector_text.contains(leak),
                "turn's Projector request leaked `{leak}`"
            );
        }

        // Through `narrate`, over a real Human subject.
        let (_directory, mailbox, _task, snapshot, human, _operational, _heard, _secret) =
            mixed_controller_world().await;
        let human_opportunity = opportunity_for(&snapshot, human);
        let subject_id = encoded_id(&human).unwrap();
        let controller_id = encoded_id(&human_opportunity.controller_id).unwrap();
        let world_id = encoded_id(&human_opportunity.world_id).unwrap();
        let revision = human_opportunity.revision.to_string();
        let forbidden = [
            subject_id.as_str(),
            controller_id.as_str(),
            world_id.as_str(),
            human_opportunity.scope_digest.as_str(),
            snapshot.state_digest.as_str(),
            revision.as_str(),
        ];
        let port = ControllerPort::new(mailbox.clone());
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(vec![output(
                vec![InferenceEvent::Text("Iris says the hinge is flooding.".into())],
                "projector",
            )]),
        });
        let lane = PersonaLane::new(
            port,
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();
        lane.narrate(CommandId::new(), &human_opportunity, "I ask about the hinge.")
            .await
            .unwrap();
        let narrate_projector_text = {
            let prepared = capturing.prepared.lock().unwrap();
            assert_eq!(prepared.len(), 1);
            request_text(&prepared[0])
        };
        for leak in forbidden {
            assert!(
                !narrate_projector_text.contains(leak),
                "narrate's Projector request leaked `{leak}`"
            );
        }
    }

    /// PA.f43 (mutation MA): `turn` refuses an `OperationalAgent` opportunity
    /// before any inference runs, exactly as it refuses `Human`.
    #[tokio::test]
    async fn turn_refuses_an_operational_agent() {
        let (_directory, mailbox, _task, snapshot, _human, operational, _heard, _secret) =
            mixed_controller_world().await;
        let opportunity = opportunity_for(&snapshot, operational);
        let port = ControllerPort::new(mailbox.clone());
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(Vec::new()),
        });
        let lane = PersonaLane::new(
            port,
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();

        let error = lane.turn(CommandId::new(), &opportunity).await.unwrap_err();
        assert!(matches!(
            error,
            ControllerError::NoOpportunity {
                expected: ControllerMode::NarrativePersona
            }
        ));
        assert!(
            capturing.prepared.lock().unwrap().is_empty(),
            "an OperationalAgent opportunity reached inference"
        );
    }

    /// PA.f43 (mutation ME): a scope digest that has moved since the
    /// opportunity was issued is refused. `PersonaLane::select` always
    /// requires the digest (`select_scope(.., true)`, the `select_one` half
    /// of the shared matcher); `select_fresh`'s looser half — scope alone,
    /// no digest — exists for `ControllerRunner::interrupted`'s own renewal,
    /// never for a fresh `turn`.
    #[tokio::test]
    async fn turn_refuses_a_stale_scope_digest() {
        let (_directory, mailbox, _task, snapshot, mara, _secret, _heard) =
            persona_lane_world().await;
        let stale_opportunity = opportunity_for(&snapshot, mara);

        // A second line lands after the opportunity above was captured: the
        // subject's own known-fact keys move, so its scope digest moves too.
        let owner = PrincipalId::new("owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let speak_id = crate::tests::affordance_named(&snapshot, "speak");
        let port = ControllerPort::new(mailbox.clone());
        let _ = &authenticated;
        let iris = snapshot
            .subjects
            .iter()
            .find(|subject| subject.label == "Iris in the tollhouse")
            .unwrap()
            .id;
        let iris_opportunity = opportunity_for(&snapshot, iris);
        port.submit_controller(
            CommandId::new(),
            &iris_opportunity,
            DecisionInvocation {
                affordance: speak_id,
                bindings: Vec::new(),
                proposed: Vec::new(),
                speech: Some(Statement::new("A second line, after the binding.").unwrap()),
                display: None,
            },
        )
        .await
        .unwrap();

        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(Vec::new()),
        });
        let lane = PersonaLane::new(
            ControllerPort::new(mailbox.clone()),
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();
        let error = lane
            .turn(CommandId::new(), &stale_opportunity)
            .await
            .unwrap_err();
        assert!(matches!(error, ControllerError::ScopeMoved), "{error:?}");
        assert!(
            capturing.prepared.lock().unwrap().is_empty(),
            "a stale scope digest reached inference"
        );
    }

    /// PA.f43: `narrate`'s success path for a real Human subject. Its
    /// Projector request carries only the player's own slice: no other
    /// subject's knowledge (the vaulted subject's own secret text), no
    /// absent subject (the vaulted subject's label), and — the request the
    /// player never sees a Persona stage at all (Q11, P6.3).
    #[tokio::test]
    async fn narrate_succeeds_for_a_human_subject_with_only_its_own_slice() {
        let (_directory, mailbox, _task, snapshot, human, _operational, heard, secret) =
            mixed_controller_world().await;
        let opportunity = opportunity_for(&snapshot, human);
        let port = ControllerPort::new(mailbox.clone());
        let projector_prose = "Iris says the hinge is flooding.";
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(vec![output(
                vec![InferenceEvent::Text(projector_prose.into())],
                "projector",
            )]),
        });
        let lane = PersonaLane::new(
            port,
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();

        let narrated = lane.narrate(CommandId::new(), &opportunity, "I ask about the hinge.").await.unwrap();
        assert_eq!(narrated, projector_prose);

        let prepared = capturing.prepared.lock().unwrap();
        assert_eq!(prepared.len(), 1, "narrate runs the Projector and stops");
        let projector_text = request_text(&prepared[0]);
        assert!(
            projector_text.contains(heard.as_str()),
            "the Human's own heard line is missing from its own slice"
        );
assert!(projector_text.contains("I ask about the hinge."), "the player's own turn is given to the storyteller");        assert!(!projector_text.contains("\"cost\"") && !projector_text.contains("\"permission\""), "no cost or permission menu is handed over");
        for absent in [secret.as_str(), "The Vault Ledger"] {
            assert!(
                !projector_text.contains(absent),
                "narrate's Projector request carried `{absent}`, outside the player's own slice"
            );
        }
    }

    /// Verification (invariant 2, P6.1): the Persona's only input is the
    /// Projector's own prose. None of the subject's ids, the scope digest, the
    /// revision, or the typed view's own structural keys ever reach it, and
    /// the captured text is exactly what the shared builder produces from
    /// identity, guidance and the Projector's prose — nothing else.
    #[tokio::test]
    async fn a_persona_turn_carries_no_structured_state() {
        let (_directory, mailbox, _task, snapshot, mara, _secret, _heard) =
            persona_lane_world().await;
        let opportunity = opportunity_for(&snapshot, mara);
        let port = ControllerPort::new(mailbox.clone());
        let projector_prose = "Iris says the hinge is flooding.";
        let persona_prose = "I take that in.";
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(vec![
                output(vec![InferenceEvent::Text(projector_prose.into())], "projector"),
                output(vec![InferenceEvent::Text(persona_prose.into())], "persona"),
            ]),
        });
        let lane = PersonaLane::new(
            port,
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();
        lane.turn(CommandId::new(), &opportunity).await.unwrap();

        let prepared = capturing.prepared.lock().unwrap();
        assert_eq!(prepared.len(), 2);
        let persona_request = &prepared[1];
        assert_eq!(persona_request.provider.input.len(), 1);
        let persona_text = request_text(persona_request);
        for lane in [&prepared[0], persona_request] {
            let text = request_text(lane);
            assert!(
                text.contains("Era: Late Sol. The collapse of the old institutions.\nSpeak plainly."),
                "a lane's domain guidance starts with the world's era, then its brief"
            );
        }

        let selected = select_one(&snapshot, &opportunity).unwrap();
        let subject_id = encoded_id(&mara).unwrap();
        let controller_id = encoded_id(&opportunity.controller_id).unwrap();
        let revision = opportunity.revision.to_string();
        for forbidden in [
            subject_id.as_str(),
            controller_id.as_str(),
            opportunity.scope_digest.as_str(),
            revision.as_str(),
            "state_digest",
            "offices_held",
            "offices_granted",
            "dependencies",
            "commitments",
            "pressures",
            "authority",
            "redress",
            "channels",
            "holdings",
            "permission",
        ] {
            assert!(
                !persona_text.contains(forbidden),
                "Persona request leaked `{forbidden}`"
            );
        }
        let expected = build_persona_prompt(&PersonaPrompt {
            identity: &selected.persona_identity(),
            lived_stream: projector_prose,
            domain_guidance: &selected.snapshot.guidance(),
            word_budget: PERSONA_WORD_BUDGET,
        });
        assert_eq!(persona_text, expected);
    }

    /// Verification: a fact another subject holds is absent from both the
    /// Projector and the Persona request. Otho's secret never reaches Mara's
    /// snapshot in the first place (the kernel's own perception invariant),
    /// so this pins that neither request can carry what the subject's own
    /// slice never held.
    #[tokio::test]
    async fn a_persona_turn_never_sees_a_secret_the_subject_does_not_hold() {
        let (_directory, mailbox, _task, snapshot, mara, secret, _heard) =
            persona_lane_world().await;
        let opportunity = opportunity_for(&snapshot, mara);
        let port = ControllerPort::new(mailbox.clone());
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(vec![
                output(
                    vec![InferenceEvent::Text("Iris says the hinge is flooding.".into())],
                    "projector",
                ),
                output(vec![InferenceEvent::Text("I take that in.".into())], "persona"),
            ]),
        });
        let lane = PersonaLane::new(
            port,
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();
        lane.turn(CommandId::new(), &opportunity).await.unwrap();

        let prepared = capturing.prepared.lock().unwrap();
        assert_eq!(prepared.len(), 2);
        for request in prepared.iter() {
            assert!(
                !request_text(request).contains(secret.as_str()),
                "a Persona lane request carried a fact its subject does not hold"
            );
        }
    }

    /// Verification: act, then hear two lines — those two are `new`, and the
    /// row heard before the act is not. The kernel's own fan-out excludes an
    /// actor from its own telling (`fan_out`, `lib.rs`), so a real turn
    /// carries no row at exactly the acting revision; the boundary M6.2
    /// exists to catch — `new` computed with `>=` instead of `>` — is pinned
    /// directly below over a `minted_at` equal to `last_acted_at`.
    #[test]
    fn the_marker_flags_rows_since_the_last_act() {
        use crate::tests::{auth_principal, command, opportunity_for, owner, speech_world};
        use crate::{
            AuthenticatedCaller, DecisionInvocation, Role, RoleBinding, Statement, SubmitReceipt,
            Target, WorldKernel,
        };

        let directory = tempfile::tempdir().unwrap();
        let mut kernel = WorldKernel::create(
            directory.path().join("world.cc"),
            crate::tests::creation(CommandId::new(), "Recency"),
            &auth_principal(owner()),
        )
        .expect("a created world")
        .0;
        let (speech, mut active) = speech_world(&mut kernel);

        let mut whisper = |kernel: &mut WorldKernel, from: SubjectId, to: SubjectId, text: &str| {
            let opportunity = opportunity_for(&active, from);
            let caller = CallerId::Controller(opportunity.controller_id);
            let receipt = kernel
                .submit(
                    command(
                        &active,
                        CommandId::new(),
                        caller.clone(),
                        CommandBody::ExerciseDecision {
                            opportunity,
                            invocation: DecisionInvocation {
                                affordance: speech.whisper,
                                bindings: vec![RoleBinding {
                                    role: Role("target".into()),
                                    target: Target::Subject(to),
                                }],
                                proposed: Vec::new(),
                                speech: Some(Statement::new(text).unwrap()),
                                display: None,
                            },
                        },
                    ),
                    &AuthenticatedCaller::fixture(caller),
                )
                .expect("the whisper commits");
            assert!(matches!(receipt, SubmitReceipt::Applied(_)));
            active = kernel.snapshot().unwrap();
        };

        whisper(&mut kernel, speech.speaker, speech.listener, "Old news.");
        whisper(&mut kernel, speech.listener, speech.speaker, "I heard you.");
        whisper(&mut kernel, speech.speaker, speech.listener, "New line one.");
        whisper(&mut kernel, speech.speaker, speech.listener, "New line two.");
        drop(whisper);

        let subject = active
            .subjects
            .iter()
            .find(|subject| subject.id == speech.listener)
            .unwrap()
            .clone();
        let opportunity = opportunity_for(&active, speech.listener);
        let granted: Vec<AffordanceSnapshot> = active
            .affordances
            .iter()
            .filter(|entry| subject.affordances.contains(&entry.id))
            .cloned()
            .collect();
        let selected = SelectedDecision {
            snapshot: active.clone(),
            subject,
            opportunity,
            granted,
        };
        let rows = selected.projector_knowledge();
        let seen: Vec<(&str, bool)> = rows
            .iter()
            .map(|row| (row["text"].as_str().unwrap(), row["new"].as_bool().unwrap()))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("Old news.", false),
                ("New line one.", true),
                ("New line two.", true),
            ]
        );

        // The exact boundary M6.2 exists to catch: a row minted at exactly the
        // subject's own last-acted revision is not new under `>` (the
        // subject's own moment, not an arrival since it), and would wrongly
        // flag as new under `>=`.
        let mut boundary = selected.subject.clone();
        boundary.last_acted_at = Some(2);
        boundary.knowledge = vec![
            KnowledgeSnapshot {
                fact: EntityId::issue(),
                statement: Statement::new("Before the act.").unwrap(),
                standing: FactStandingView::Canonical,
                confidence: Confidence::Believed,
                source: KnowledgeSource::Witnessed,
                minted_at: Some(1),
                acquired_at: 1,
            },
            KnowledgeSnapshot {
                fact: EntityId::issue(),
                statement: Statement::new("At the act.").unwrap(),
                standing: FactStandingView::Canonical,
                confidence: Confidence::Believed,
                source: KnowledgeSource::Witnessed,
                minted_at: Some(2),
                acquired_at: 2,
            },
            KnowledgeSnapshot {
                fact: EntityId::issue(),
                statement: Statement::new("After the act.").unwrap(),
                standing: FactStandingView::Canonical,
                confidence: Confidence::Believed,
                source: KnowledgeSource::Witnessed,
                minted_at: Some(3),
                acquired_at: 3,
            },
        ];
        let boundary_selected = SelectedDecision {
            snapshot: selected.snapshot.clone(),
            subject: boundary,
            opportunity: selected.opportunity.clone(),
            granted: selected.granted.clone(),
        };
        let boundary_rows = boundary_selected.projector_knowledge();
        let boundary_seen: Vec<(&str, bool)> = boundary_rows
            .iter()
            .map(|row| (row["text"].as_str().unwrap(), row["new"].as_bool().unwrap()))
            .collect();
        assert_eq!(
            boundary_seen,
            vec![
                ("Before the act.", false),
                ("At the act.", false),
                ("After the act.", true),
            ]
        );
    }

    /// Verification: a subject that never acted has `last_acted_at: None`, and
    /// every minted row it holds is `new`.
    #[test]
    fn a_subject_that_never_acted_sees_every_row_new() {
        use crate::tests::{auth_principal, command, opportunity_for, owner, speech_world};
        use crate::{
            AuthenticatedCaller, DecisionInvocation, Role, RoleBinding, Statement, SubmitReceipt,
            Target, WorldKernel,
        };

        let directory = tempfile::tempdir().unwrap();
        let mut kernel = WorldKernel::create(
            directory.path().join("world.cc"),
            crate::tests::creation(CommandId::new(), "Never Acted"),
            &auth_principal(owner()),
        )
        .expect("a created world")
        .0;
        let (speech, mut active) = speech_world(&mut kernel);

        for text in ["First line.", "Second line."] {
            let opportunity = opportunity_for(&active, speech.speaker);
            let caller = CallerId::Controller(opportunity.controller_id);
            let receipt = kernel
                .submit(
                    command(
                        &active,
                        CommandId::new(),
                        caller.clone(),
                        CommandBody::ExerciseDecision {
                            opportunity,
                            invocation: DecisionInvocation {
                                affordance: speech.whisper,
                                bindings: vec![RoleBinding {
                                    role: Role("target".into()),
                                    target: Target::Subject(speech.listener),
                                }],
                                proposed: Vec::new(),
                                speech: Some(Statement::new(text).unwrap()),
                                display: None,
                            },
                        },
                    ),
                    &AuthenticatedCaller::fixture(caller),
                )
                .expect("the whisper commits");
            assert!(matches!(receipt, SubmitReceipt::Applied(_)));
            active = kernel.snapshot().unwrap();
        }

        let subject = active
            .subjects
            .iter()
            .find(|subject| subject.id == speech.listener)
            .unwrap()
            .clone();
        assert_eq!(subject.last_acted_at, None);
        let opportunity = opportunity_for(&active, speech.listener);
        let granted: Vec<AffordanceSnapshot> = active
            .affordances
            .iter()
            .filter(|entry| subject.affordances.contains(&entry.id))
            .cloned()
            .collect();
        let selected = SelectedDecision {
            snapshot: active.clone(),
            subject,
            opportunity,
            granted,
        };
        let rows = selected.projector_knowledge();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row["new"], Value::Bool(true));
        }
    }

    /// PA.f44: a row `AcquireKnowledge` lands — a patch, not a minting speech
    /// or display act — after the subject's own last act is new. Before
    /// PA.f44 this row carried no `minted_at` at all, so the old marker
    /// (`minted_at > last_acted_at`, `None` never beats `Some`) could never
    /// flag it, whatever revision it actually landed on.
    #[test]
    fn a_row_acquired_by_a_patch_after_the_last_act_is_new() {
        use crate::tests::{
            FLOOD_STATEMENT, auth_principal, command, operations, opportunity_for, owner,
            speech_world, submit_owner,
        };
        use crate::{
            AuthenticatedCaller, AuthoredSource, DecisionInvocation, Ref, Role, RoleBinding,
            Statement, SubmitReceipt, Target, WorldKernel,
        };

        let directory = tempfile::tempdir().unwrap();
        let mut kernel = WorldKernel::create(
            directory.path().join("world.cc"),
            crate::tests::creation(CommandId::new(), "PatchAfterAct"),
            &auth_principal(owner()),
        )
        .expect("a created world")
        .0;
        let (speech, active) = speech_world(&mut kernel);

        // The listener acts once, so it carries a `last_acted_at`.
        let opportunity = opportunity_for(&active, speech.listener);
        let caller = CallerId::Controller(opportunity.controller_id);
        let receipt = kernel
            .submit(
                command(
                    &active,
                    CommandId::new(),
                    caller.clone(),
                    CommandBody::ExerciseDecision {
                        opportunity,
                        invocation: DecisionInvocation {
                            affordance: speech.whisper,
                            bindings: vec![RoleBinding {
                                role: Role("target".into()),
                                target: Target::Subject(speech.speaker),
                            }],
                            proposed: Vec::new(),
                            speech: Some(Statement::new("I have something to say.").unwrap()),
                            display: None,
                        },
                    },
                ),
                &AuthenticatedCaller::fixture(caller),
            )
            .expect("the whisper commits");
        assert!(matches!(receipt, SubmitReceipt::Applied(_)));
        let after_act = kernel.snapshot().unwrap();

        // A patch, after the act, lands a row the listener never spoke or
        // saw: the sole scenario PA.f44 exists for.
        submit_owner(
            &mut kernel,
            &after_act,
            operations(vec![crate::patch::ComponentOp::AcquireKnowledge {
                subject: Ref::Existing(speech.listener),
                fact: Ref::Existing(speech.flood),
                source: AuthoredSource::Witnessed,
                confidence: Confidence::Believed,
            }]),
        );
        let after_patch = kernel.snapshot().unwrap();

        let subject = after_patch
            .subjects
            .iter()
            .find(|subject| subject.id == speech.listener)
            .unwrap()
            .clone();
        assert!(subject.last_acted_at.is_some());
        let row = subject
            .knowledge
            .iter()
            .find(|row| row.fact == speech.flood)
            .expect("the patch landed the row");
        assert_eq!(row.minted_at, None, "a patch mints no event");
        let opportunity = opportunity_for(&after_patch, speech.listener);
        let granted: Vec<AffordanceSnapshot> = after_patch
            .affordances
            .iter()
            .filter(|entry| subject.affordances.contains(&entry.id))
            .cloned()
            .collect();
        let selected = SelectedDecision {
            snapshot: after_patch,
            subject,
            opportunity,
            granted,
        };
        let rendered = selected
            .projector_knowledge()
            .into_iter()
            .find(|row| row["text"] == Value::String(FLOOD_STATEMENT.into()))
            .expect("the flood row is rendered");
        assert_eq!(rendered["new"], Value::Bool(true));
    }

    /// PA.f44's other boundary: a row `AcquireKnowledge` lands *before* the
    /// subject's own last act is not new, exactly as a row minted by an act
    /// before it is not.
    #[test]
    fn a_row_acquired_by_a_patch_before_the_last_act_is_not_new() {
        use crate::tests::{
            FLOOD_STATEMENT, auth_principal, command, operations, opportunity_for, owner,
            speech_world, submit_owner,
        };
        use crate::{
            AuthenticatedCaller, AuthoredSource, DecisionInvocation, Ref, Role, RoleBinding,
            Statement, SubmitReceipt, Target, WorldKernel,
        };

        let directory = tempfile::tempdir().unwrap();
        let mut kernel = WorldKernel::create(
            directory.path().join("world.cc"),
            crate::tests::creation(CommandId::new(), "PatchBeforeAct"),
            &auth_principal(owner()),
        )
        .expect("a created world")
        .0;
        let (speech, active) = speech_world(&mut kernel);

        // The patch lands first, before the listener has ever acted.
        submit_owner(
            &mut kernel,
            &active,
            operations(vec![crate::patch::ComponentOp::AcquireKnowledge {
                subject: Ref::Existing(speech.listener),
                fact: Ref::Existing(speech.flood),
                source: AuthoredSource::Witnessed,
                confidence: Confidence::Believed,
            }]),
        );
        let after_patch = kernel.snapshot().unwrap();

        // Now the listener acts, so its `last_acted_at` moves past the patch.
        let opportunity = opportunity_for(&after_patch, speech.listener);
        let caller = CallerId::Controller(opportunity.controller_id);
        let receipt = kernel
            .submit(
                command(
                    &after_patch,
                    CommandId::new(),
                    caller.clone(),
                    CommandBody::ExerciseDecision {
                        opportunity,
                        invocation: DecisionInvocation {
                            affordance: speech.whisper,
                            bindings: vec![RoleBinding {
                                role: Role("target".into()),
                                target: Target::Subject(speech.speaker),
                            }],
                            proposed: Vec::new(),
                            speech: Some(Statement::new("I have something to say.").unwrap()),
                            display: None,
                        },
                    },
                ),
                &AuthenticatedCaller::fixture(caller),
            )
            .expect("the whisper commits");
        assert!(matches!(receipt, SubmitReceipt::Applied(_)));
        let after_act = kernel.snapshot().unwrap();

        let subject = after_act
            .subjects
            .iter()
            .find(|subject| subject.id == speech.listener)
            .unwrap()
            .clone();
        assert!(subject.last_acted_at.is_some());
        let opportunity = opportunity_for(&after_act, speech.listener);
        let granted: Vec<AffordanceSnapshot> = after_act
            .affordances
            .iter()
            .filter(|entry| subject.affordances.contains(&entry.id))
            .cloned()
            .collect();
        let selected = SelectedDecision {
            snapshot: after_act,
            subject,
            opportunity,
            granted,
        };
        let rendered = selected
            .projector_knowledge()
            .into_iter()
            .find(|row| row["text"] == Value::String(FLOOD_STATEMENT.into()))
            .expect("the flood row is rendered");
        assert_eq!(rendered["new"], Value::Bool(false));
    }

    /// PA.f44: `acquired_at` is real committed state, not a snapshot-only
    /// derivation, so it must survive a journal reopen exactly as
    /// `minted_at`'s source events do.
    #[test]
    fn the_acquisition_revision_survives_replay() {
        use crate::tests::{auth_principal, operations, owner, speech_world};
        use crate::{AuthoredSource, Ref, WorldKernel};

        let directory = tempfile::tempdir().unwrap();
        let mut kernel = WorldKernel::create(
            directory.path().join("world.cc"),
            crate::tests::creation(CommandId::new(), "AcquisitionReplay"),
            &auth_principal(owner()),
        )
        .expect("a created world")
        .0;
        let (speech, active) = speech_world(&mut kernel);
        crate::tests::submit_owner(
            &mut kernel,
            &active,
            operations(vec![crate::patch::ComponentOp::AcquireKnowledge {
                subject: Ref::Existing(speech.listener),
                fact: Ref::Existing(speech.flood),
                source: AuthoredSource::Witnessed,
                confidence: Confidence::Believed,
            }]),
        );
        let acquired_at = kernel.state.knowledge[&speech.listener][&speech.flood].acquired_at;
        let world_id = kernel.state.world_id;
        drop(kernel);

        let reopened =
            WorldKernel::open(directory.path().join("world.cc"), world_id).expect("it replays");
        assert_eq!(
            reopened.state.knowledge[&speech.listener][&speech.flood].acquired_at,
            acquired_at
        );
    }

    /// Verification: `turn` refuses any mode but `NarrativePersona`, and
    /// `narrate` refuses any mode but `Human` — before either ever reaches the
    /// mailbox.
    #[tokio::test]
    async fn narrate_refuses_a_persona_and_turn_refuses_a_human() {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, _task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let port = ControllerPort::new(mailbox);
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(Vec::new()),
        });
        let lane = PersonaLane::new(
            port,
            capturing,
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();

        let human_opportunity = fixture_opportunity(ControllerMode::Human);
        let error = lane
            .turn(CommandId::new(), &human_opportunity)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ControllerError::NoOpportunity {
                expected: ControllerMode::NarrativePersona
            }
        ));

        let persona_opportunity = fixture_opportunity(ControllerMode::NarrativePersona);
        let error = lane
            .narrate(CommandId::new(), &persona_opportunity, "I wait.")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ControllerError::NoOpportunity {
                expected: ControllerMode::Human
            }
        ));
    }

    /// Cut 4's retirement leaves a retired subject with no controller mode, so
    /// `select` refuses it before any inference runs — for `turn` under its
    /// own opportunity, and for `narrate` even when the caller's opportunity
    /// falsely claims `Human`, proving the refusal is `select`'s and not just
    /// the entry gate's.
    #[tokio::test]
    async fn a_persona_lane_refuses_a_retired_subject() {
        let (_directory, mailbox, _task, snapshot, mara, _secret, _heard) =
            persona_lane_world().await;
        let opportunity = opportunity_for(&snapshot, mara);
        let owner = PrincipalId::new("owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: CommandId::new(),
                    world_id: snapshot.world_id,
                    expected_revision: snapshot.revision,
                    caller: CallerId::Principal(owner.clone()),
                    body: operations(vec![crate::patch::ComponentOp::Retire {
                        subject: Ref::Existing(mara),
                    }]),
                },
                &authenticated,
            )
            .await
            .unwrap();

        let port = ControllerPort::new(mailbox.clone());
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(Vec::new()),
        });
        let lane = PersonaLane::new(
            port,
            capturing,
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();

        let turn_error = lane.turn(CommandId::new(), &opportunity).await.unwrap_err();
        assert!(matches!(
            turn_error,
            ControllerError::NoOpportunity {
                expected: ControllerMode::NarrativePersona
            }
        ));

        let mut as_human = opportunity.clone();
        as_human.controller_mode = ControllerMode::Human;
        let narrate_error = lane
            .narrate(CommandId::new(), &as_human, "I wait.")
            .await
            .unwrap_err();
        assert!(matches!(narrate_error, ControllerError::NoOpportunity { .. }));
    }

    /// PA.f41: `select_one` (shared with `ControllerRunner`) matches on scope
    /// and scope digest alone, then substitutes the caller's own copy of the
    /// opportunity into its result — correct for a persisted run resubmitting
    /// itself, wrong for a lane with no persisted run to preserve. A caller
    /// that forges the world id past that match must be refused before any
    /// inference runs, and the binding `turn` records must never carry it.
    #[tokio::test]
    async fn a_persona_lane_refuses_a_forged_world_id() {
        let (_directory, mailbox, _task, snapshot, mara, _secret, _heard) =
            persona_lane_world().await;
        let opportunity = opportunity_for(&snapshot, mara);
        let mut forged = opportunity.clone();
        forged.world_id = WorldId::issue();

        let port = ControllerPort::new(mailbox.clone());
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(Vec::new()),
        });
        let lane = PersonaLane::new(
            port,
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();

        let error = lane.turn(CommandId::new(), &forged).await.unwrap_err();
        assert!(matches!(error, ControllerError::OpportunityMismatch));
        assert!(
            capturing.prepared.lock().unwrap().is_empty(),
            "a forged world id reached inference"
        );
    }

    /// PA.f41, same mechanism: a forged revision (well past the world's real
    /// one) must be refused rather than land in the `PersonaTurnBinding`.
    #[tokio::test]
    async fn a_persona_lane_refuses_a_forged_revision() {
        let (_directory, mailbox, _task, snapshot, mara, _secret, _heard) =
            persona_lane_world().await;
        let opportunity = opportunity_for(&snapshot, mara);
        let mut forged = opportunity.clone();
        forged.revision = 999_999;

        let port = ControllerPort::new(mailbox.clone());
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(Vec::new()),
        });
        let lane = PersonaLane::new(
            port,
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();

        let error = lane.turn(CommandId::new(), &forged).await.unwrap_err();
        assert!(matches!(error, ControllerError::OpportunityMismatch));
        assert!(
            capturing.prepared.lock().unwrap().is_empty(),
            "a forged revision reached inference"
        );
    }

    /// PA.f41, same mechanism: a forged (emptied) `affordance_ids` must be
    /// refused rather than land in the `PersonaTurnBinding` — the field
    /// `select_scope`'s scope-and-digest match never inspects.
    #[tokio::test]
    async fn a_persona_lane_refuses_forged_affordance_ids() {
        let (_directory, mailbox, _task, snapshot, mara, _secret, _heard) =
            persona_lane_world().await;
        let opportunity = opportunity_for(&snapshot, mara);
        let mut forged = opportunity.clone();
        forged.affordance_ids = Vec::new();

        let port = ControllerPort::new(mailbox.clone());
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(Vec::new()),
        });
        let lane = PersonaLane::new(
            port,
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();

        let error = lane.turn(CommandId::new(), &forged).await.unwrap_err();
        assert!(matches!(error, ControllerError::OpportunityMismatch));
        assert!(
            capturing.prepared.lock().unwrap().is_empty(),
            "forged affordance ids reached inference"
        );
    }

    /// PA-Q2's default plus Cut 6: the stimulus is exactly Cut 0's capture
    /// (session scratchpad `play-cut0/base-stimulus.txt`: one `Told` row, one
    /// `Seen` row, one held fact with no author) with exactly one `"new"`
    /// field added per row. This subject never acted (`last_acted_at` is
    /// `None`), so every row it holds is new (PA.f44) — including the third,
    /// which carries no `minted_at` at all (no minting event ever asserted
    /// it) but still carries `acquired_at`, the field every knowledge writer
    /// sets. Before PA.f44 that row read `"new": false`: a row with no
    /// `minted_at` could never be new, which is exactly the bug — a fact
    /// landed by a patch, a seed, or a ruling would never surface to a
    /// Persona as new.
    #[test]
    fn the_stimulus_equals_cut_zeros_capture_plus_the_marker() {
        let subject_id = SubjectId::issue();
        let speaker_id = SubjectId::issue();
        let controller_id = ControllerId::issue();
        let speak_affordance = AffordanceId::issue();
        let opportunity = DecisionOpportunity {
            world_id: WorldId::issue(),
            revision: 9,
            scope_digest: ScopeDigest::fixture("sha256:base-stimulus"),
            scope: DecisionScope { subject_id },
            controller_id,
            controller_mode: ControllerMode::NarrativePersona,
            affordance_ids: vec![speak_affordance],
        };
        let subject = SubjectSnapshot {
            import_key: None,
            id: subject_id,
            label: "Mara at the rain gate".into(),
            kind: SubjectKind::Person,
            controller_id: Some(controller_id),
            controller_mode: Some(ControllerMode::NarrativePersona),
            human_controller: None,
            affordances: BTreeSet::from([speak_affordance]),
            position: None,
            retired: false,
            components: fixture_components(),
            offices_held: Vec::new(),
            offices_granted: Vec::new(),
            redress: Vec::new(),
            knowledge: vec![
                KnowledgeSnapshot {
                    fact: EntityId::issue(),
                    statement: Statement::new("The lower hinge is flooding.").unwrap(),
                    standing: FactStandingView::Claimed { by: speaker_id },
                    confidence: Confidence::Believed,
                    source: KnowledgeSource::Told {
                        by: speaker_id,
                        via: None,
                    },
                    minted_at: Some(1),
                    acquired_at: 1,
                },
                KnowledgeSnapshot {
                    fact: EntityId::issue(),
                    statement: Statement::new("I set the ledger face down.").unwrap(),
                    standing: FactStandingView::Claimed { by: speaker_id },
                    confidence: Confidence::Believed,
                    source: KnowledgeSource::Seen { by: speaker_id },
                    minted_at: Some(2),
                    acquired_at: 2,
                },
                KnowledgeSnapshot {
                    fact: EntityId::issue(),
                    statement: Statement::new("The rain gate sticks in the cold.").unwrap(),
                    standing: FactStandingView::Canonical,
                    confidence: Confidence::Certain,
                    source: KnowledgeSource::Witnessed,
                    minted_at: None,
                    // No minting event ever asserted this row (declaration-time
                    // seeding, PA.f44) but it still carries `acquired_at`.
                    acquired_at: 0,
                },
            ],
            commitments: Vec::new(),
            pressures: Vec::new(),
            opinions: Vec::new(),
            dependencies: Vec::new(),
            qualified: false,
            material: None,
            last_acted_at: None,
        };
        let speaker = SubjectSnapshot {
            import_key: None,
            id: speaker_id,
            label: "Iris in the tollhouse".into(),
            kind: SubjectKind::Person,
            controller_id: Some(ControllerId::issue()),
            controller_mode: Some(ControllerMode::OperationalAgent),
            human_controller: None,
            affordances: BTreeSet::new(),
            position: None,
            retired: false,
            components: fixture_components(),
            offices_held: Vec::new(),
            offices_granted: Vec::new(),
            redress: Vec::new(),
            knowledge: Vec::new(),
            commitments: Vec::new(),
            pressures: Vec::new(),
            opinions: Vec::new(),
            dependencies: Vec::new(),
            qualified: false,
            material: None,
            last_acted_at: None,
        };
        let snapshot = WorldSnapshot {
            grammar: None,
            era: None,
            lens_weights: crate::tests::stock_weights(),
            world_id: opportunity.world_id,
            revision: opportunity.revision,
            phase: WorldPhase::Active,
            owner: PrincipalId::new("base-stimulus-owner"),
            title: "Base Stimulus".into(),
            brief: String::new(),
            draft_approvals: BTreeSet::new(),
            required_approvers: BTreeSet::new(),
            subjects: vec![subject.clone(), speaker],
            affordances: vec![speak_snapshot(speak_affordance)],
            places: Vec::new(),
            resources: Vec::new(),
            routes: Vec::new(),
            opportunities: vec![opportunity.clone()],
            channels: Vec::new(),
            facts: Vec::new(),
            state_digest: "sha256:base-stimulus-state".into(),
            last_commit_digest: None,
            now: crate::FictionalMinutes::default(),
            boundaries: Vec::new(),
            scale_deficit: Vec::new(),
            hunger: Vec::new(),
        };
        let selected = SelectedDecision {
            snapshot,
            subject,
            opportunity,
            granted: vec![speak_snapshot(speak_affordance)],
        };

        let stimulus = selected.visible_stimulus().unwrap();
        let expected = serde_json::to_string_pretty(&serde_json::json!([
            {
                "by": "Iris in the tollhouse",
                "certainty": "believed",
                "how": "said",
                "new": true,
                "text": "The lower hinge is flooding."
            },
            {
                "by": "Iris in the tollhouse",
                "certainty": "believed",
                "how": "seen_doing",
                "new": true,
                "text": "I set the ledger face down."
            },
            {
                "by": null,
                "certainty": "certain",
                "how": "known",
                "new": true,
                "text": "The rain gate sticks in the cold."
            }
        ]))
        .unwrap();
        assert_eq!(stimulus, expected);
    }

    /// Soul falsification: the typed view carries the acting subject's own place
    /// and the routes incident to it, and no more. Another subject's position
    /// and a route that touches neither endpoint stay out of the surface.
    #[test]
    fn soul_the_typed_view_exposes_only_the_actors_place_and_incident_routes() {
        use crate::{
            AccessKind, Cost, EdgeId, EntityId, PlaceSnapshot, Quantity, ResourceSnapshot,
            RouteSnapshot,
        };

        let actor_id = SubjectId::issue();
        let other_id = SubjectId::issue();
        let actor_controller = ControllerId::issue();
        let other_controller = ControllerId::issue();
        let speak_affordance = AffordanceId::issue();
        // Ordered so the snapshot vectors stay in ID order, as `snapshot` builds
        // them.
        let mut place_ids = [EntityId::issue(), EntityId::issue(), EntityId::issue()];
        place_ids.sort();
        let [yard, road, vault] = place_ids;
        // `EdgeId` has no test allocator; it is transparent over a UUID, so two
        // literals in byte order do the job without touching production source.
        let edge = |value: &str| {
            serde_json::from_value::<EdgeId>(Value::String(value.into())).expect("an edge ID")
        };
        let first_edge = edge("11111111-1111-4111-8111-111111111111");
        let second_edge = edge("22222222-2222-4222-8222-222222222222");

        let opportunity = DecisionOpportunity {
            world_id: WorldId::issue(),
            revision: 12,
            scope_digest: ScopeDigest::fixture("sha256:scope"),
            scope: DecisionScope {
                subject_id: actor_id,
            },
            controller_id: actor_controller,
            controller_mode: ControllerMode::OperationalAgent,
            affordance_ids: vec![speak_affordance],
        };
        let actor = SubjectSnapshot {
            import_key: None,
            id: actor_id,
            label: "The Walker".into(),
            kind: SubjectKind::Person,
            controller_id: Some(actor_controller),
            controller_mode: Some(ControllerMode::OperationalAgent),
            human_controller: None,
            affordances: BTreeSet::from([speak_affordance]),
            position: Some(yard),
            retired: false,
            components: ScopeComponents {
                routes: BTreeMap::from([(first_edge, fixture_route(yard, road))]),
                ..fixture_components()
            },
            offices_held: Vec::new(),
            offices_granted: Vec::new(),
            redress: Vec::new(),
            knowledge: Vec::new(),
            commitments: Vec::new(),
            pressures: Vec::new(),
            opinions: Vec::new(),
            dependencies: Vec::new(),
            qualified: false,
            material: None,
            last_acted_at: None,
        };
        let other = SubjectSnapshot {
            import_key: None,
            id: other_id,
            label: "The Vault Keeper".into(),
            kind: SubjectKind::Person,
            controller_id: Some(other_controller),
            controller_mode: Some(ControllerMode::OperationalAgent),
            human_controller: None,
            affordances: BTreeSet::new(),
            position: Some(vault),
            retired: false,
            components: ScopeComponents {
                routes: BTreeMap::from([(second_edge, fixture_route(road, vault))]),
                ..fixture_components()
            },
            offices_held: Vec::new(),
            offices_granted: Vec::new(),
            redress: Vec::new(),
            knowledge: Vec::new(),
            commitments: Vec::new(),
            pressures: Vec::new(),
            opinions: Vec::new(),
            dependencies: Vec::new(),
            qualified: false,
            material: None,
            last_acted_at: None,
        };
        let named_place = |id, label: &str| PlaceSnapshot {
            id,
            label: label.into(),
            container: None,
            scale: None,
        };
        let named_route = |id, label: &str, from, to| RouteSnapshot {
            id,
            label: label.into(),
            from,
            to,
            access: AccessKind::Public,
            cost: Cost(6),
            open: true,
        };
        let snapshot = WorldSnapshot {
            grammar: None,
            era: None,
            lens_weights: crate::tests::stock_weights(),
            world_id: opportunity.world_id,
            revision: opportunity.revision,
            phase: WorldPhase::Active,
            affordances: vec![speak_snapshot(opportunity.affordance_ids[0])],
            owner: PrincipalId::new("scope-fixture-owner"),
            title: "Kharad".into(),
            brief: String::new(),
            draft_approvals: BTreeSet::new(),
            required_approvers: BTreeSet::new(),
            subjects: vec![actor.clone(), other],
            places: vec![
                named_place(yard, "The Cavity Yard"),
                named_place(road, "The Rhythm Road"),
                named_place(vault, "The Sealed Vault"),
            ],
            resources: Vec::new(),
            routes: vec![
                named_route(first_edge, "The Yard Ramp", yard, road),
                named_route(second_edge, "The Vault Stair", road, vault),
            ],
            opportunities: vec![opportunity.clone()],
            channels: Vec::new(),
            facts: Vec::new(),
            state_digest: "sha256:state".into(),
            last_commit_digest: None,
            now: crate::FictionalMinutes::default(),
            boundaries: Vec::new(),
            scale_deficit: Vec::new(),
            hunger: Vec::new(),
        };
        let selected = SelectedDecision {
            snapshot,
            subject: actor,
            opportunity,
            granted: vec![speak_snapshot(speak_affordance)],
        };

        let view = selected.typed_view().unwrap();
        assert!(view.contains("The Cavity Yard"));
        assert!(view.contains("The Yard Ramp"));
        for leaked in [
            "The Sealed Vault",
            "The Vault Stair",
            "The Vault Keeper",
            encoded_id(&vault).unwrap().as_str(),
        ] {
            assert!(!view.contains(leaked), "the typed view leaked `{leaked}`");
        }

        // A subject standing nowhere gets a null place and no routes at all.
        // `scope_components` derives both together, so the fixture clears both.
        let mut unplaced = selected;
        unplaced.subject.position = None;
        unplaced.subject.components.routes.clear();
        let view = unplaced.typed_view().unwrap();
        assert!(!view.contains("The Cavity Yard"));
        assert!(!view.contains("The Yard Ramp"));

        // Holdings are the acting subject's own, with labels resolved only for
        // what it holds; a dependency carries its target kind and ID and no
        // label at all, because a target's name may be something this subject
        // does not know. A dependency on a closed route appears unmarked.
        let mut custodial = unplaced;
        let tithe = EntityId::issue();
        let hoard = EntityId::issue();
        custodial.snapshot.resources = vec![
            ResourceSnapshot {
                id: tithe,
                label: "The Rhythm Tithe".into(),
            },
            ResourceSnapshot {
                id: hoard,
                label: "The Vault Hoard".into(),
            },
        ];
        custodial.subject.components.holdings = BTreeMap::from([(tithe, Quantity(7))]);
        custodial.subject.components.dependencies =
            BTreeSet::from([DependencyTarget::Route(second_edge)]);
        let view = custodial.typed_view().unwrap();
        assert!(view.contains("The Rhythm Tithe"));
        assert!(view.contains(r#""quantity": 7"#));
        assert!(view.contains(r#""target_kind": "route""#));
        assert!(view.contains(encoded_id(&second_edge).unwrap().as_str()));
        for leaked in ["The Vault Hoard", "The Vault Stair"] {
            assert!(!view.contains(leaked), "the typed view leaked `{leaked}`");
        }

        // The civic blocks are scoped the same way: the subject's own grants,
        // the offices it occupies and the offices it grants, and the forums it
        // may petition. No standing boundary, no label for anything inside a
        // target, and no other subject's jurisdiction.
        let mut civic = custodial;
        let hall = EntityId::issue();
        civic.subject.components.authority = BTreeSet::from([crate::AuthorityGrant {
            kind: crate::AuthorityKindName("levy".into()),
            over: crate::AuthorityTarget::PlaceSubtree(hall),
        }]);
        civic.subject.offices_held = vec![OfficeSnapshot {
            institution: other_id,
            office: crate::OfficeName("warden".into()),
            incumbent: Some(actor_id),
            authority: civic.subject.components.authority.clone(),
        }];
        civic.subject.redress = vec![crate::ForumSnapshot {
            grievance: crate::GrievanceKindName("seizure".into()),
            forum: other_id,
        }];
        let view = civic.typed_view().unwrap();
        assert!(view.contains(r#""kind": "levy""#));
        assert!(view.contains(r#""office": "warden""#));
        assert!(view.contains(r#""grievance": "seizure""#));
        assert!(view.contains(encoded_id(&hall).unwrap().as_str()));
        assert!(!view.contains("standing"));
        assert!(!view.contains("The Sealed Vault"));
    }

    #[test]
    fn controller_tool_schemas_cannot_claim_authority_or_envelopes() {
        let granted = vec![speak_snapshot(AffordanceId::issue())];
        for definition in interpreter_tools()
            .into_iter()
            .chain(catalog_tools("", &granted))
        {
            let schema: Value = serde_json::from_str(&definition.parameters_json).unwrap();
            assert_eq!(schema["additionalProperties"], false);
            let properties = schema["properties"].as_object().unwrap();
            for forbidden in [
                "caller",
                "caller_id",
                "controller_id",
                "world_id",
                "opportunity",
                "revision",
                "expected_revision",
                "affordance_id",
                "command_id",
            ] {
                assert!(!properties.contains_key(forbidden));
            }
        }
        assert_eq!(
            catalog_tools("", &granted)
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec![SPEAK_KIND, RECORD_NEED_TOOL, FINISH_WITHOUT_PROPOSAL_TOOL]
        );
        let interpreter_speak = interpreter_tools()
            .into_iter()
            .find(|tool| tool.name == INTERPRETER_SPEAK_TOOL)
            .unwrap();
        let schema: Value = serde_json::from_str(&interpreter_speak.parameters_json).unwrap();
        let properties = schema["properties"].as_object().unwrap();
        assert!(properties.contains_key("source_quote"));
        assert!(!properties.contains_key("text"));
        assert!(
            serde_json::from_str::<InterpreterSpeakCall>(
                r#"{"source_quote":"the","text":"invented"}"#
            )
            .is_err(),
            "Interpreter speech cannot carry text independent of its source quote"
        );
    }

    #[test]
    fn the_generated_tool_catalog_equals_the_granted_catalog() {
        use crate::{
            Affordance, AffordanceKindName, Bounds, ComponentOpKind, EffectSlot, OutcomeBand,
            Quantity, RefKind, Role, RoleSpec,
        };

        let carry = AffordanceSnapshot {
            id: AffordanceId::issue(),
            entry: Affordance {
                kind: AffordanceKindName("carry".into()),
                roles: vec![
                    RoleSpec {
                        role: Role("recipient".into()),
                        kind: RefKind::Subject(None),
                    },
                    RoleSpec {
                        role: Role("resource".into()),
                        kind: RefKind::Entity(crate::EntityKind::Resource),
                    },
                ],
                preconditions: Vec::new(),
                effect_slots: vec![EffectSlot {
                    op_kind: ComponentOpKind::Transfer,
                    roles: vec![
                        Role("recipient".into()),
                        Role("recipient".into()),
                        Role("resource".into()),
                    ],
                    bounds: Bounds::Quantity(Quantity(3)),
                }],
                outcome_bands: vec![OutcomeBand {
                    weight: 1,
                    effects: vec![0],
                }],
                carries_speech: false,
            },
            render_path: None,
        };
        let speak = speak_snapshot(AffordanceId::issue());
        let granted = vec![carry.clone(), speak.clone()];

        // The tool names are exactly the granted entries' kind names plus the
        // two turn-enders, in that order.
        assert_eq!(
            catalog_tools("", &granted)
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "carry",
                SPEAK_KIND,
                RECORD_NEED_TOOL,
                FINISH_WITHOUT_PROPOSAL_TOOL
            ]
        );

        // Each tool requires exactly its roles, its bounded slots, and `text`
        // where the entry carries speech, and each bounded slot states its own
        // ceiling.
        let tools = catalog_tools("", &granted);
        let schema_of = |name: &str| -> Value {
            serde_json::from_str(
                &tools
                    .iter()
                    .find(|tool| tool.name == name)
                    .expect("a generated tool")
                    .parameters_json,
            )
            .unwrap()
        };
        let carry_schema = schema_of("carry");
        assert_eq!(
            carry_schema["required"],
            json!(["recipient", "resource", "slot_0_qty"])
        );
        assert_eq!(
            carry_schema["properties"]["slot_0_qty"]["maximum"],
            json!(3)
        );
        assert_eq!(
            carry_schema["properties"]["slot_0_qty"]["minimum"],
            json!(1)
        );
        assert_eq!(schema_of(SPEAK_KIND)["required"], json!(["text"]));

        // The three model-facing surfaces name the same entries in the same
        // order, so none of them can drift from the kernel's grant.
        assert_eq!(
            catalog_signatures("", &granted),
            "carry(recipient, resource, slot_0_qty), speak(text), record_need(detail), finish_without_proposal()"
        );
        assert_eq!(
            catalog_permissions(&granted),
            json!({"carry": true, "speak": true})
        );

        // A subject granted nothing gets no world tools, only the turn-enders.
        assert_eq!(
            catalog_tools("", &[])
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec![RECORD_NEED_TOOL, FINISH_WITHOUT_PROPOSAL_TOOL]
        );

        // No generated schema carries an affordance id or an authority envelope.
        for tool in catalog_tools("", &granted) {
            let schema: Value = serde_json::from_str(&tool.parameters_json).unwrap();
            let properties = schema["properties"].as_object().unwrap();
            for forbidden in [
                "affordance",
                "affordance_id",
                "opportunity",
                "revision",
                "world_id",
                "controller_id",
                "caller",
                "command_id",
            ] {
                assert!(!properties.contains_key(forbidden));
            }
            assert!(
                !tool
                    .parameters_json
                    .contains(&encoded_id(&carry.id).unwrap())
            );
            assert!(
                !tool
                    .parameters_json
                    .contains(&encoded_id(&speak.id).unwrap())
            );
        }
    }

    #[test]
    fn provider_request_and_conversation_ids_are_deterministic_from_the_eve_command() {
        let command_id = CommandId::new();
        let first = persona_request(command_id, "persona-model", "prompt".into()).unwrap();
        let replay = persona_request(command_id, "persona-model", "prompt".into()).unwrap();
        assert_eq!(first, replay);
        assert_eq!(
            conversation_id(command_id, InferencePurpose::Interpreter, 0).unwrap(),
            conversation_id(command_id, InferencePurpose::Interpreter, 0).unwrap()
        );
        assert_ne!(
            conversation_id(command_id, InferencePurpose::Interpreter, 0).unwrap(),
            conversation_id(command_id, InferencePurpose::Interpreter, 1).unwrap()
        );
        let round_zero = interpreter_request(
            command_id,
            0,
            "interpreter-model",
            vec![InputItem::UserText {
                text: "prompt".into(),
            }],
        )
        .unwrap();
        let round_one = interpreter_request(
            command_id,
            1,
            "interpreter-model",
            vec![InputItem::UserText {
                text: "prompt".into(),
            }],
        )
        .unwrap();
        assert!(round_zero.provider.validate().is_ok());
        assert!(round_one.provider.validate().is_ok());
        assert_ne!(round_zero, round_one);
    }

    struct RecordingPort {
        outputs: Mutex<Vec<Result<InferenceOutput, InferenceFault>>>,
        persisted_before_interpreter: Arc<AtomicBool>,
    }

    #[async_trait]
    impl InferencePort for RecordingPort {
        fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, request)
        }

        async fn infer(
            &self,
            _request: PreparedInference,
        ) -> Result<InferenceOutput, InferenceFault> {
            assert!(self.persisted_before_interpreter.load(Ordering::SeqCst));
            self.outputs.lock().unwrap().remove(0)
        }
    }

    struct ExactReplayPort {
        expected: PreparedInference,
        output: Mutex<Option<Result<InferenceOutput, InferenceFault>>>,
        seen: AtomicBool,
    }

    #[async_trait]
    impl InferencePort for ExactReplayPort {
        fn prepare(&self, _request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            Err(InferenceFault::new(
                "exact replay unexpectedly attempted to prepare a new invocation",
            ))
        }

        async fn infer(
            &self,
            request: PreparedInference,
        ) -> Result<InferenceOutput, InferenceFault> {
            assert_eq!(request, self.expected);
            assert!(!self.seen.swap(true, Ordering::SeqCst));
            self.output.lock().unwrap().take().unwrap()
        }
    }

    /// The digest-bound components a fixture subject carries. A literal rather
    /// than a constructor on `ScopeComponents`: the kernel derives these from
    /// state and owes no test builder.
    /// The Projector carries the life the seed authored, by label: the acting
    /// subject's own place, routes, holdings, promises with their
    /// counterparties, and pressure on self. It carries no id, key, digest, or
    /// revision, and nothing of a bystander's state.
    #[test]
    fn a_seeded_person_sees_its_own_life_and_no_ids() {
        use crate::patch::{CommitmentKey, CommitmentKind, PressureMagnitude, PressureSource};
        use crate::{
            AccessKind, CommitmentSnapshot, Cost, EdgeId, EntityId, FictionalMinutes,
            PlaceSnapshot, PressureSnapshot, Quantity, ResourceSnapshot, RouteSnapshot,
        };

        let actor_id = SubjectId::issue();
        let creditor_id = SubjectId::issue();
        let bystander_id = SubjectId::issue();
        let actor_controller = ControllerId::issue();
        let speak_affordance = AffordanceId::issue();
        let mut place_ids = [EntityId::issue(), EntityId::issue()];
        place_ids.sort();
        let [cistern, gate_road] = place_ids;
        let water = EntityId::issue();
        let steps = serde_json::from_value::<EdgeId>(Value::String(
            "33333333-3333-4333-8333-333333333333".into(),
        ))
        .unwrap();
        let key = CommitmentKey {
            command: CommandId::new(),
            index: 0,
        };
        let subject = |id, label: &str, position, components, commitments, pressures| SubjectSnapshot {
            import_key: None,
            id,
            label: label.into(),
            kind: SubjectKind::Person,
            controller_id: Some(actor_controller),
            controller_mode: Some(ControllerMode::NarrativePersona),
            human_controller: None,
            affordances: BTreeSet::from([speak_affordance]),
            position,
            retired: false,
            components,
            offices_held: Vec::new(),
            offices_granted: Vec::new(),
            redress: Vec::new(),
            knowledge: Vec::new(),
            commitments,
            pressures,
            opinions: Vec::new(),
            dependencies: Vec::new(),
            qualified: true,
            material: None,
            last_acted_at: None,
        };
        let actor = subject(
            actor_id,
            "Tamsin Oru",
            Some(cistern),
            ScopeComponents {
                routes: BTreeMap::from([(steps, fixture_route(cistern, gate_road))]),
                holdings: BTreeMap::from([(water, Quantity(12))]),
                ..fixture_components()
            },
            vec![CommitmentSnapshot {
                key,
                kind: CommitmentKind::Obligation,
                counterparty: Some(creditor_id),
                due: FictionalMinutes(120),
                period: None,
                statement: Statement::new("Water for the gate road, carried by hand.").unwrap(),
                past_due: false,
            }],
            vec![PressureSnapshot {
                source: PressureSource::Commitment {
                    subject: actor_id,
                    key,
                },
                magnitude: PressureMagnitude(3),
            }],
        );
        let mut actor = actor;
        actor.material = Some(crate::PersonaMaterial {
            values: vec![Statement::new("A debt paid late is paid twice.").unwrap()],
            voice: Statement::new("Short sentences, never a wasted one.").unwrap(),
            memories: vec![Statement::new("The gate froze the winter the ferry sank.").unwrap()],
            reads: BTreeMap::from([(
                creditor_id,
                Statement::new("Counts every jar twice.").unwrap(),
            )]),
        });
        // The creditor stands in the same place; the bystander does not.
        let creditor = subject(
            creditor_id,
            "Old Hesk the gatekeeper",
            Some(cistern),
            fixture_components(),
            Vec::new(),
            Vec::new(),
        );
        let bystander = subject(
            bystander_id,
            "The Yard Bystander",
            Some(gate_road),
            ScopeComponents {
                holdings: BTreeMap::from([(water, Quantity(99))]),
                ..fixture_components()
            },
            Vec::new(),
            Vec::new(),
        );
        let opportunity = DecisionOpportunity {
            world_id: WorldId::issue(),
            revision: 7,
            scope_digest: ScopeDigest::fixture("sha256:projector-must-not-see-this-digest"),
            scope: DecisionScope {
                subject_id: actor_id,
            },
            controller_id: actor_controller,
            controller_mode: ControllerMode::NarrativePersona,
            affordance_ids: vec![speak_affordance],
        };
        let snapshot = WorldSnapshot {
            grammar: None,
            era: None,
            lens_weights: crate::tests::stock_weights(),
            world_id: opportunity.world_id,
            revision: opportunity.revision,
            phase: WorldPhase::Active,
            owner: PrincipalId::new("projector-fixture-owner"),
            title: "Low Sere".into(),
            brief: String::new(),
            draft_approvals: BTreeSet::new(),
            required_approvers: BTreeSet::new(),
            subjects: vec![actor.clone(), creditor, bystander],
            affordances: vec![speak_snapshot(speak_affordance)],
            places: vec![
                PlaceSnapshot {
                    id: cistern,
                    label: "The Sere Cistern".into(),
                    container: None,
                    scale: None,
                },
                PlaceSnapshot {
                    id: gate_road,
                    label: "The Gate Road".into(),
                    container: None,
                    scale: None,
                },
            ],
            resources: vec![ResourceSnapshot {
                id: water,
                label: "cistern water".into(),
            }],
            routes: vec![RouteSnapshot {
                id: steps,
                label: "the cistern steps".into(),
                from: cistern,
                to: gate_road,
                access: AccessKind::Public,
                cost: Cost(2),
                open: true,
            }],
            opportunities: vec![opportunity.clone()],
            channels: Vec::new(),
            facts: Vec::new(),
            state_digest: "sha256:projector-must-not-see-this-digest".into(),
            last_commit_digest: Some("sha256:projector-must-not-see-the-commit".into()),
            now: FictionalMinutes(60),
            boundaries: Vec::new(),
            scale_deficit: Vec::new(),
            hunger: Vec::new(),
        };
        let selected = SelectedDecision {
            snapshot,
            subject: actor,
            opportunity,
            granted: vec![speak_snapshot(speak_affordance)],
        };
        let context = selected.projector_context().unwrap();

        for expected in [
            "\"place\": \"The Sere Cistern\"",
            "the cistern steps",
            "The Gate Road",
            "cistern water",
            "\"quantity\": 12",
            "\"kind\": \"obligation\"",
            "Old Hesk the gatekeeper",
            "\"promise\": \"Water for the gate road, carried by hand.\"",
            "\"due_in_minutes\": 60",
            "own promise past due",
            "\"magnitude\": 3",
            "\"voice\": \"Short sentences, never a wasted one.\"",
            "A debt paid late is paid twice.",
            "The gate froze the winter the ferry sank.",
            "\"read\": \"Counts every jar twice.\"",
        ] {
            assert!(
                context.contains(expected),
                "the Projector was not shown {expected}\n{context}"
            );
        }
        let present = serde_json::from_str::<Value>(&context).unwrap()["present"].clone();
        assert_eq!(present, json!(["Old Hesk the gatekeeper"]), "{context}");
        let identity = selected.persona_identity();
        assert!(identity.starts_with("Tamsin Oru\nHow you speak: Short sentences"));
        assert!(identity.contains("- A debt paid late is paid twice."));
        assert!(!identity.contains("Counts every jar twice."), "reads are not identity");
        for forbidden in [
            encoded_id(&actor_id).unwrap(),
            encoded_id(&creditor_id).unwrap(),
            encoded_id(&bystander_id).unwrap(),
            encoded_id(&cistern).unwrap(),
            encoded_id(&water).unwrap(),
            encoded_id(&key.command).unwrap(),
            "The Yard Bystander".into(),
            "99".into(),
            "revision".into(),
            "projector-must-not-see".into(),
        ] {
            assert!(
                !context.contains(&forbidden),
                "Projector surface leaked `{forbidden}`\n{context}"
            );
        }
    }

    fn fixture_components() -> ScopeComponents {
        ScopeComponents {
            position: None,
            routes: BTreeMap::new(),
            holdings: BTreeMap::new(),
            dependencies: BTreeSet::new(),
            authority: BTreeSet::new(),
            delegated: BTreeMap::new(),
            knows: BTreeSet::new(),
            controls: BTreeMap::new(),
            commitments: BTreeMap::new(),
        }
    }

    fn fixture_route(from: EntityId, to: EntityId) -> crate::patch::EdgeRecord {
        crate::patch::EdgeRecord::Route {
            label: "a fixture route".into(),
            from,
            to,
            access: crate::AccessKind::Public,
            cost: crate::Cost(6),
            open: true,
        }
    }

    fn fixture_opportunity(mode: ControllerMode) -> DecisionOpportunity {
        DecisionOpportunity {
            world_id: WorldId::issue(),
            revision: 7,
            scope_digest: ScopeDigest::fixture("sha256:fixture-state"),
            scope: DecisionScope {
                subject_id: SubjectId::issue(),
            },
            controller_id: ControllerId::issue(),
            controller_mode: mode,
            affordance_ids: vec![AffordanceId::issue()],
        }
    }

    fn operational_in_flight(
        command_id: CommandId,
        opportunity: &DecisionOpportunity,
        agent_prompt: &str,
        model: &str,
        completed: Vec<InferenceOutput>,
    ) -> ControllerWork {
        let granted = vec![speak_snapshot(opportunity.affordance_ids[0])];
        let OperationalLoopEvaluation::Continue { conversation } =
            evaluate_operational_loop(agent_prompt, &granted, &completed).unwrap()
        else {
            panic!("operational fixture unexpectedly finalized")
        };
        let request =
            operational_request(command_id, completed.len(), model, &granted, conversation)
                .unwrap();
        ControllerWork::Operational(OperationalCheckpoint::AgentInFlight {
            command_id,
            agent_prompt: agent_prompt.into(),
            opportunity: opportunity.clone(),
            granted,
            completed,
            invocation: PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, request).unwrap(),
        })
    }

    fn fixture_persona_turn(opportunity: &DecisionOpportunity, source_prose: &str) -> PersonaTurn {
        PersonaTurn::record(
            PersonaTurnBinding {
                world_id: encoded_id(&opportunity.world_id).unwrap(),
                controller_id: encoded_id(&opportunity.controller_id).unwrap(),
                opportunity_digest: opportunity.digest().unwrap(),
                world_revision: opportunity.revision,
                scope_digest: opportunity.scope_digest.as_str().to_owned(),
                projector_receipt_digest: "sha256:projector".into(),
                persona_inference_receipt_digest: "sha256:persona".into(),
                interrupted_from: None,
            },
            source_prose,
        )
    }

    /// A tool-call event as the SDK port would report one.
    fn oracle_call(call_id: &str, name: &str, arguments: &str) -> InferenceEvent {
        InferenceEvent::ToolCall {
            call_id: call_id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    fn oracle_round(calls: &[(&str, &str, &str)], receipt: &str) -> InferenceOutput {
        InferenceOutput {
            events: calls
                .iter()
                .map(|(id, name, arguments)| oracle_call(id, name, arguments))
                .collect(),
            receipt_digest: format!("sha256:{receipt}"),
            usage: None,
        }
    }

    fn tool_results(conversation: &[InputItem]) -> Vec<String> {
        conversation
            .iter()
            .filter_map(|item| match item {
                InputItem::ToolResult { output, .. } => Some(output.clone()),
                _ => None,
            })
            .collect()
    }

    /// A quote the kernel would refuse as speech is a translation gap at
    /// capture, never an infrastructure fault at invocation: on the second SDK
    /// road run a mis-spanned utterance failed the canonical-text rule inside

    /// The display tool is `speak`'s twin, and both take a turn's address as
    /// spans: an utterance split by narration is cited span by span and joins
    /// in prose order; several visible acts join into one display; a span
    /// overlapping one already captured is the one ambiguity; a padded quote
    /// is a gap and not a capture; and the whole lowers into one invocation
    /// carrying one utterance and one display.
    #[test]
    fn a_turns_address_is_its_spans_in_prose_order() {
        let opportunity = fixture_opportunity(ControllerMode::NarrativePersona);
        let source = "I fold my arms. \"So,\" I say, \"does the grate open from a wheel?\" I don't look up.";
        let turn = fixture_persona_turn(&opportunity, source);
        let quote = |words: &str| json!({ "source_quote": words }).to_string();

        let mut fold = InterpreterFold::new(turn.clone());
        // Cited out of prose order on purpose.
        for (tool, words) in [
            (INTERPRETER_DISPLAY_TOOL, "I don't look up."),
            (INTERPRETER_SPEAK_TOOL, "does the grate open from a wheel?"),
            (INTERPRETER_SPEAK_TOOL, "So,"),
            (INTERPRETER_DISPLAY_TOOL, "I fold my arms."),
        ] {
            assert_eq!(interpreter_tool_result(&mut fold, tool, &quote(words)), "Accepted");
        }
        // The same words again, and a span inside words already captured.
        interpreter_tool_result(&mut fold, INTERPRETER_SPEAK_TOOL, &quote("So,"));
        interpreter_tool_result(&mut fold, INTERPRETER_DISPLAY_TOOL, &quote("fold my arms"));
        assert_eq!(fold.speech.len(), 2);
        assert_eq!(fold.display.len(), 2);
        let report = fold
            .accumulator
            .finalize(InterpretationFinalization::InterpreterFinished);
        assert_eq!(report.proposals().len(), 4);
        assert_eq!(report.gaps().len(), 2);
        assert!(report.gaps().iter().all(|gap| gap.kind() == TranslationGapKind::Ambiguity));
        assert!(report.spans_are_exact());

        let capture = narrative_capture(&report, Vec::new());
        assert_eq!(
            capture.utterance(source).unwrap().as_deref(),
            Some("So, does the grate open from a wheel?")
        );
        assert_eq!(
            capture.visible_act(source).unwrap().as_deref(),
            Some("I fold my arms. I don't look up.")
        );
        let granted = [speak_snapshot(opportunity.affordance_ids[0])];
        let invocation = speak_invocation(
            &granted,
            capture.utterance(source).unwrap(),
            capture.visible_act(source).unwrap(),
        )
        .unwrap();
        assert_eq!(
            invocation.speech.as_ref().map(Statement::as_str),
            Some("So, does the grate open from a wheel?")
        );
        assert_eq!(
            invocation.display.as_ref().map(Statement::as_str),
            Some("I fold my arms. I don't look up.")
        );
        // A silent turn lowers to the same entry with no utterance.
        let silent = speak_invocation(&granted, None, Some("I fold my arms.".into())).unwrap();
        assert!(silent.speech.is_none() && silent.display.is_some());

        // A padded display quote is a gap bound to its span, not a capture.
        let mut fold = InterpreterFold::new(turn.clone());
        interpreter_tool_result(&mut fold, INTERPRETER_DISPLAY_TOOL, &quote(" I fold my arms."));
        assert!(fold.display.is_empty());
        let report = fold
            .accumulator
            .finalize(InterpretationFinalization::InterpreterFinished);
        assert!(report.proposals().is_empty());
        assert_eq!(report.gaps().len(), 1);
    }

    /// `speak_invocation` and quarantined the whole cell.
    #[test]
    fn a_non_canonical_or_absent_quote_is_a_gap_not_a_quarantine() {
        let opportunity = fixture_opportunity(ControllerMode::NarrativePersona);
        let source = "I say, \"The rain has teeth tonight.\"  Then I wait.";
        let turn = fixture_persona_turn(&opportunity, source);
        for quote in ["", " teeth tonight.", "The rain has no teeth."] {
            let mut fold = InterpreterFold::new(turn.clone());
            let answer = interpreter_tool_result(
                &mut fold,
                INTERPRETER_SPEAK_TOOL,
                &json!({ "source_quote": quote }).to_string(),
            );
            // A padded quote sits in the prose, so its gap binds to that exact
            // span and the feedback is `Accepted`; an absent or empty one
            // binds to the whole source. Neither is a captured proposal.
            assert!(fold.speech.is_empty(), "{quote:?} was captured: {answer}");
            let report = fold
                .accumulator
                .finalize(InterpretationFinalization::InterpreterFinished);
            assert!(report.proposals().is_empty());
            assert_eq!(report.gaps().len(), 1, "{quote:?}");
            assert!(report.spans_are_exact());
        }
        // And the words as spoken are captured whole, bound to where they sit.
        let mut fold = InterpreterFold::new(turn.clone());
        let answer = interpreter_tool_result(
            &mut fold,
            INTERPRETER_SPEAK_TOOL,
            &json!({ "source_quote": "The rain has teeth tonight." }).to_string(),
        );
        assert_eq!(answer, "Accepted");
        let report = fold
            .accumulator
            .finalize(InterpretationFinalization::InterpreterFinished);
        let captured = &report.proposals()[0];
        assert_eq!(captured.source().verbatim(), "The rain has teeth tonight.");
        assert_eq!(captured.source().start_byte(), source.find("The rain").unwrap());
    }

    /// Spec test 1, interpreter lane. The string the oracle hands the model is
    /// the string the evaluator recomputes for the same call, in order.
    #[test]
    fn the_interpreter_oracle_answers_what_its_evaluator_recomputes() {
        let opportunity = fixture_opportunity(ControllerMode::NarrativePersona);
        let source = "I say, \"The rain has teeth tonight.\"";
        let turn = fixture_persona_turn(&opportunity, source);
        let speech = "The rain has teeth tonight.";
        let span = json!({ "source_quote": speech }).to_string();
        let calls: Vec<(&str, &str, &str)> = vec![
            ("call-0", INTERPRETER_SPEAK_TOOL, span.as_str()),
            // The same words a second time: an overlap, so the fold's
            // ambiguity path is exercised.
            ("call-1", INTERPRETER_SPEAK_TOOL, span.as_str()),
            ("call-2", INTERPRETER_RECORD_GAP_TOOL, "not json at all"),
            ("call-3", "speek", "{}"),
        ];
        let mut oracle = InterpreterOracle::new(&turn, &[]);
        let answers: Vec<String> = calls
            .iter()
            .map(|(_, name, arguments)| oracle.answer(name, arguments).unwrap())
            .collect();
        let output = oracle_round(&calls, "interpreter-oracle");
        let InterpreterLoopEvaluation::Continue { conversation } =
            evaluate_interpreter_loop(&turn, "Translate the prose.", &[output]).unwrap()
        else {
            panic!("a non-terminal interpreter round finalized")
        };
        assert_eq!(answers, tool_results(&conversation));
    }

    /// Spec test 1, operational lane, plus spec test 2's replay: an oracle
    /// seeded from a completed round continues the same fold, and its
    /// `terminal_choice` resets at the round boundary while `needs` does not.
    #[test]
    fn the_operational_oracle_answers_what_its_evaluator_recomputes() {
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let granted = vec![speak_snapshot(opportunity.affordance_ids[0])];
        let speak = granted[0].entry.kind.0.clone();
        let first: Vec<(&str, &str, &str)> = vec![
            ("call-0", RECORD_NEED_TOOL, r#"{"detail":"no route"}"#),
            ("call-1", RECORD_NEED_TOOL, "not json at all"),
            // A granted tool whose arguments do not decode: a need, not a
            // terminal choice, so the round stays open.
            ("call-2", speak.as_str(), "not json at all"),
            ("call-3", "speek", "{}"),
        ];
        let mut oracle = OperationalOracle::new(&granted, &[]);
        let answers: Vec<String> = first
            .iter()
            .map(|(_, name, arguments)| oracle.answer(name, arguments).unwrap())
            .collect();
        let round_zero = oracle_round(&first, "operational-oracle");
        let OperationalLoopEvaluation::Continue { conversation } =
            evaluate_operational_loop("Hold the bridge.", &granted, &[round_zero.clone()]).unwrap()
        else {
            panic!("a non-terminal operational round finalized")
        };
        assert_eq!(answers, tool_results(&conversation));

        // Round one, from an oracle constructed over round zero.
        let second: Vec<(&str, &str, &str)> = vec![
            ("call-4", RECORD_NEED_TOOL, r#"{"detail":"still no route"}"#),
            ("call-5", "speek", "{}"),
        ];
        let mut resumed = OperationalOracle::new(&granted, &[round_zero.clone()]);
        let resumed_answers: Vec<String> = second
            .iter()
            .map(|(_, name, arguments)| resumed.answer(name, arguments).unwrap())
            .collect();
        let round_one = oracle_round(&second, "operational-oracle-one");
        let OperationalLoopEvaluation::Continue { conversation } =
            evaluate_operational_loop("Hold the bridge.", &granted, &[round_zero, round_one])
                .unwrap()
        else {
            panic!("a non-terminal operational round finalized")
        };
        assert_eq!(
            resumed_answers,
            tool_results(&conversation)[first.len()..].to_vec()
        );

        // The one string a terminal choice owns, and the one the lane has no
        // string for at all.
        let mut terminal = OperationalOracle::new(&granted, &[]);
        let speech = json!({ "text": "Hold the bridge." }).to_string();
        assert_eq!(
            terminal.answer(&speak, &speech).unwrap(),
            "invocation captured"
        );
        assert_eq!(
            terminal.answer(&speak, &speech).unwrap(),
            "one terminal choice is already captured"
        );
        assert!(matches!(
            terminal.answer(FINISH_WITHOUT_PROPOSAL_TOOL, "{}"),
            Err(ControllerError::ProviderContract { .. })
        ));
    }

    /// Spec test 1, grouped lane. Two handles, and a tool that names none.
    #[test]
    fn the_grouped_oracle_answers_what_its_evaluator_recomputes() {
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let constituents = vec![
            ConstituentWork {
                subject: opportunity.scope.subject_id,
                opportunity: opportunity.clone(),
                granted: vec![speak_snapshot(opportunity.affordance_ids[0])],
                command_id: CommandId::new(),
            },
            ConstituentWork {
                subject: opportunity.scope.subject_id,
                opportunity: opportunity.clone(),
                granted: vec![speak_snapshot(opportunity.affordance_ids[0])],
                command_id: CommandId::new(),
            },
        ];
        let speak = constituents[0].granted[0].entry.kind.0.clone();
        let handle_one = format!("c0__{speak}");
        let calls: Vec<(&str, &str, &str)> = vec![
            ("call-0", "c99__carry", "{}"),
            ("call-1", "c0__record_need", r#"{"detail":"no route"}"#),
            ("call-2", "c1__record_need", "not json at all"),
            ("call-3", handle_one.as_str(), "not json at all"),
            ("call-4", "c1__notgranted", "{}"),
        ];
        let mut oracle = GroupedOracle::new(&constituents, &[]);
        let answers: Vec<String> = calls
            .iter()
            .map(|(_, name, arguments)| oracle.answer(name, arguments).unwrap())
            .collect();
        let output = oracle_round(&calls, "grouped-oracle");
        let GroupedLoopEvaluation::Continue { conversation } =
            evaluate_grouped_loop("Decide together.", &constituents, &[output]).unwrap()
        else {
            panic!("a non-terminal grouped round finalized")
        };
        assert_eq!(answers, tool_results(&conversation));
    }

    /// Spec test 4, and the reachable half of spec test 3: two ports that
    /// prepare under the same identity produce the same `PreparedInference`,
    /// and it satisfies the checkpoint's own identity check.
    #[test]
    fn both_ports_prepare_the_same_invocation() {
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let granted = vec![speak_snapshot(opportunity.affordance_ids[0])];
        let command_id = CommandId::new();
        let build = || {
            operational_request(
                command_id,
                0,
                "claude-opus-5",
                &granted,
                vec![InputItem::UserText {
                    text: "Hold the bridge.".into(),
                }],
            )
            .unwrap()
        };
        let expiry = 4_102_444_800_000;
        let connector_side = PreparedInference::prepare("ghostlight-runtime", expiry, build()).unwrap();
        let sdk_side = PreparedInference::prepare("ghostlight-runtime", expiry, build()).unwrap();
        assert_eq!(connector_side, sdk_side);
        assert!(prepared_matches_request(&sdk_side, &build(), command_id, 0));
    }

    /// Soul: every request builder, prepared exactly as `SdkInferencePort`
    /// prepares one, satisfies `prepared_matches_request` — and the
    /// content-addressed request id is the same value the connector's own
    /// preparation produces, so a checkpoint written under one transport is
    /// still the same identity under the other.
    #[test]
    fn soul_an_sdk_prepared_request_passes_every_builder_identity() {
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let granted = vec![speak_snapshot(opportunity.affordance_ids[0])];
        let constituents = vec![ConstituentWork {
            subject: opportunity.scope.subject_id,
            opportunity: opportunity.clone(),
            granted: granted.clone(),
            command_id: CommandId::new(),
        }];
        let command_id = CommandId::new();
        let prompt = || {
            vec![InputItem::UserText {
                text: "Hold the bridge.".into(),
            }]
        };
        let model = "claude-opus-5";
        assert!(
            canonical_model(model),
            "the SDK-routed model is not a canonical controller model"
        );
        let builders: Vec<(InferencePurpose, usize, Box<dyn Fn() -> InferenceRequest>)> = vec![
            (
                InferencePurpose::Projector,
                0,
                Box::new(move || {
                    projector_request(command_id, model, "Render it.".into()).unwrap()
                }),
            ),
            (
                InferencePurpose::Persona,
                0,
                Box::new(move || persona_request(command_id, model, "Speak.".into()).unwrap()),
            ),
            (
                InferencePurpose::Interpreter,
                0,
                Box::new(move || interpreter_request(command_id, 0, model, prompt()).unwrap()),
            ),
            (
                InferencePurpose::OperationalAgent,
                1,
                Box::new({
                    let granted = granted.clone();
                    move || operational_request(command_id, 1, model, &granted, prompt()).unwrap()
                }),
            ),
            (
                InferencePurpose::GroupedAgent,
                2,
                Box::new({
                    let constituents = constituents.clone();
                    move || grouped_request(command_id, 2, model, &constituents, prompt()).unwrap()
                }),
            ),
        ];
        // The two clock stamps the two ports would make. Identity must not
        // depend on either of them.
        for (purpose, round, build) in builders {
            let sdk_side = PreparedInference::prepare("ghostlight-sdk-runtime", 4_102_444_800_000, build())
                .expect("the SDK-shaped preparation builds");
            let connector_side =
                PreparedInference::prepare("ghostlight-sdk-runtime", 4_000_000_000_000, build())
                    .expect("the connector-shaped preparation builds");
            assert_eq!(sdk_side.purpose, purpose);
            assert!(
                prepared_matches_request(&sdk_side, &build(), command_id, round),
                "{purpose:?} did not match its own request"
            );
            assert_eq!(
                sdk_side.invocation.request.request_id,
                connector_side.invocation.request.request_id,
                "{purpose:?}'s content-addressed id moved between transports"
            );
            assert_eq!(
                sdk_side.invocation.native_request_sha256,
                connector_side.invocation.native_request_sha256
            );
            assert_eq!(
                sdk_side.invocation.provider_request_sha256,
                connector_side.invocation.provider_request_sha256
            );
            assert_ne!(
                sdk_side.invocation.expires_at_unix_ms,
                connector_side.invocation.expires_at_unix_ms
            );
        }
    }

    /// Soul: a checkpoint carrying an SDK-prepared invocation still validates.
    /// `integrity_is_valid` names no transport, and this is the one variant
    /// whose fixture already exists, so the claim is pinned where it is
    /// cheapest to falsify.
    #[test]
    fn soul_a_checkpoint_carrying_an_sdk_prepared_invocation_is_valid() {
        let opportunity = fixture_opportunity(ControllerMode::NarrativePersona);
        let turn = fixture_persona_turn(&opportunity, "I say, \"Hold.\"");
        let command_id = CommandId::new();
        let InterpreterLoopEvaluation::Continue { conversation } =
            evaluate_interpreter_loop(&turn, "Translate.", &[]).unwrap()
        else {
            panic!("an empty interpreter transcript finalized")
        };
        let request = interpreter_request(command_id, 0, "claude-opus-5", conversation).unwrap();
        let work = ControllerWork::Narrative(NarrativeCheckpoint::InterpreterInFlight {
            command_id,
            turn: turn.clone(),
            interpreter_prompt: "Translate.".into(),
            components: fixture_components(),
            interruption: None,
            opportunity: opportunity.clone(),
            granted: vec![speak_snapshot(opportunity.affordance_ids[0])],
            completed: Vec::new(),
            invocation: PreparedInference::prepare("ghostlight-sdk-runtime", 4_102_444_800_000, request)
                .unwrap(),
        });
        assert!(
            work.integrity_is_valid(),
            "an SDK-prepared invocation failed a checkpoint's own identity check"
        );
    }

    /// A tool argument long enough that nothing on either path can be carrying
    /// it in a fixed buffer, and shaped so it cannot decode for any lane.
    fn oversized_arguments() -> String {
        format!("{{\"detail\":\"{}\"", "\u{e9}bris ".repeat(4_096))
    }

    /// Soul, interpreter lane. Every adversarial call the transport can carry —
    /// a decode failure, a duplicate state-changing call, an unknown tool name,
    /// and an argument far past any plausible buffer — is answered by the oracle
    /// with exactly the string the evaluator recomputes for the same transcript,
    /// call for call and in order.
    #[test]
    fn soul_the_interpreter_oracle_equals_its_evaluator_under_adversarial_calls() {
        let opportunity = fixture_opportunity(ControllerMode::NarrativePersona);
        let source = "I say, \"The rain has teeth tonight.\"";
        let turn = fixture_persona_turn(&opportunity, source);
        let speech = "The rain has teeth tonight.";
        let span = json!({ "source_quote": speech }).to_string();
        // A quote the prose does not contain: the capture is refused as a gap,
        // which is a real answer and not a decode failure.
        let past_end = json!({ "source_quote": "The rain has no teeth." }).to_string();
        let oversized = oversized_arguments();
        let calls: Vec<(&str, &str, &str)> = vec![
            ("call-0", INTERPRETER_SPEAK_TOOL, span.as_str()),
            // The duplicate: the same span is already captured, so this one
            // is an overlap gap under a different string.
            ("call-1", INTERPRETER_SPEAK_TOOL, span.as_str()),
            ("call-2", INTERPRETER_SPEAK_TOOL, past_end.as_str()),
            ("call-3", INTERPRETER_RECORD_GAP_TOOL, "not json at all"),
            ("call-4", INTERPRETER_RECORD_GAP_TOOL, oversized.as_str()),
            ("call-5", "speek", "{}"),
            ("call-6", INTERPRETER_SPEAK_TOOL, "{\"source_quote\":7}"),
        ];
        let mut oracle = InterpreterOracle::new(&turn, &[]);
        assert_eq!(oracle.remaining_rounds() as usize, TOOL_STEP_BUDGET);
        let answers: Vec<String> = calls
            .iter()
            .map(|(_, name, arguments)| oracle.answer(name, arguments).unwrap())
            .collect();
        let output = oracle_round(&calls, "soul-interpreter");
        let InterpreterLoopEvaluation::Continue { conversation } =
            evaluate_interpreter_loop(&turn, "Translate the prose.", &[output.clone()]).unwrap()
        else {
            panic!("a non-terminal interpreter round finalized")
        };
        assert_eq!(answers, tool_results(&conversation));

        // Terminality and the remaining budget agree: the evaluator still has
        // rounds left, and the oracle seeded from the same evidence reports
        // exactly the rounds the evaluator would still allow.
        let seeded = InterpreterOracle::new(&turn, &[output.clone()]);
        assert_eq!(seeded.remaining_rounds() as usize, TOOL_STEP_BUDGET - 1);

        // The one call the evaluator treats as terminal is terminal for the
        // oracle's budget too: a round carrying it finalizes.
        let finishing = vec![("call-7", FINISH_INTERPRETATION_TOOL, "{}")];
        let InterpreterLoopEvaluation::Complete { .. } = evaluate_interpreter_loop(
            &turn,
            "Translate the prose.",
            &[output, oracle_round(&finishing, "soul-interpreter-end")],
        )
        .unwrap() else {
            panic!("a finished interpretation stayed open")
        };
    }

    /// Soul, operational lane. The lane's one round-local reset is the only
    /// thing the oracle could get wrong, so it is checked in both directions:
    /// a duplicate terminal inside one round is a gap, the same call opening a
    /// fresh round is a capture, and the transcript the oracle refuses is the
    /// transcript the evaluator refuses.
    #[test]
    fn soul_the_operational_oracle_equals_its_evaluator_under_adversarial_calls() {
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let granted = vec![speak_snapshot(opportunity.affordance_ids[0])];
        let speak = granted[0].entry.kind.0.clone();
        let oversized = oversized_arguments();
        let calls: Vec<(&str, &str, &str)> = vec![
            ("call-0", RECORD_NEED_TOOL, r#"{"detail":"no route"}"#),
            ("call-1", RECORD_NEED_TOOL, "not json at all"),
            ("call-2", RECORD_NEED_TOOL, oversized.as_str()),
            // A granted tool whose arguments do not decode is a need, so the
            // round is still open after it.
            ("call-3", speak.as_str(), "not json at all"),
            ("call-4", "speek", "{}"),
        ];
        let mut oracle = OperationalOracle::new(&granted, &[]);
        assert_eq!(oracle.remaining_rounds() as usize, TOOL_STEP_BUDGET);
        let answers: Vec<String> = calls
            .iter()
            .map(|(_, name, arguments)| oracle.answer(name, arguments).unwrap())
            .collect();
        let round_zero = oracle_round(&calls, "soul-operational");
        let OperationalLoopEvaluation::Continue { conversation } =
            evaluate_operational_loop("Hold the bridge.", &granted, &[round_zero.clone()]).unwrap()
        else {
            panic!("a non-terminal operational round finalized")
        };
        assert_eq!(answers, tool_results(&conversation));

        // The duplicate terminal, and the same call in a new round. One fold,
        // two round boundaries, two different strings.
        let speech = json!({ "text": "Hold the bridge." }).to_string();
        let mut inside = OperationalOracle::new(&granted, &[]);
        assert_eq!(
            inside.answer(&speak, &speech).unwrap(),
            "invocation captured"
        );
        assert_eq!(
            inside.answer(&speak, &speech).unwrap(),
            "one terminal choice is already captured"
        );
        let terminal_round =
            oracle_round(&[("call-5", speak.as_str(), speech.as_str())], "soul-op-t");
        let mut across =
            OperationalOracle::new(&granted, &[round_zero.clone(), terminal_round.clone()]);
        assert_eq!(
            across.answer(&speak, &speech).unwrap(),
            "invocation captured",
            "the round boundary did not clear the terminal choice"
        );
        assert_eq!(across.remaining_rounds() as usize, TOOL_STEP_BUDGET - 2);

        // A call after a terminal that contradicts it: the oracle refuses, and
        // so does the evaluator re-deriving the same transcript. The port's
        // abort therefore fires on exactly the transcripts re-derivation would
        // have hard-errored on.
        let mut contradicted = OperationalOracle::new(&granted, &[]);
        contradicted.answer(&speak, &speech).unwrap();
        assert!(matches!(
            contradicted.answer(FINISH_WITHOUT_PROPOSAL_TOOL, "{}"),
            Err(ControllerError::ProviderContract { .. })
        ));
        let contradicting_round = oracle_round(
            &[
                ("call-6", speak.as_str(), speech.as_str()),
                ("call-7", FINISH_WITHOUT_PROPOSAL_TOOL, "{}"),
            ],
            "soul-op-contradiction",
        );
        assert!(matches!(
            evaluate_operational_loop("Hold the bridge.", &granted, &[contradicting_round]),
            Err(ControllerError::ProviderContract { .. })
        ));
    }

    /// Soul, grouped lane. Two handles, so a terminal for one leaves the round
    /// open and the whole adversarial sequence — including a call after that
    /// handle's terminal — stays observable through the evaluator's own
    /// conversation.
    #[test]
    fn soul_the_grouped_oracle_equals_its_evaluator_under_adversarial_calls() {
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let constituents = vec![
            ConstituentWork {
                subject: opportunity.scope.subject_id,
                opportunity: opportunity.clone(),
                granted: vec![speak_snapshot(opportunity.affordance_ids[0])],
                command_id: CommandId::new(),
            },
            ConstituentWork {
                subject: opportunity.scope.subject_id,
                opportunity: opportunity.clone(),
                granted: vec![speak_snapshot(opportunity.affordance_ids[0])],
                command_id: CommandId::new(),
            },
        ];
        let speak = constituents[0].granted[0].entry.kind.0.clone();
        let handle_zero = format!("c0__{speak}");
        let speech = json!({ "text": "Hold the bridge." }).to_string();
        let oversized = oversized_arguments();
        let calls: Vec<(&str, &str, &str)> = vec![
            ("call-0", "c99__carry", "{}"),
            ("call-1", "c0__record_need", r#"{"detail":"no route"}"#),
            ("call-2", "c1__record_need", "not json at all"),
            ("call-3", "c1__record_need", oversized.as_str()),
            // Handle zero takes its terminal, then keeps calling.
            ("call-4", handle_zero.as_str(), speech.as_str()),
            ("call-5", handle_zero.as_str(), speech.as_str()),
            ("call-6", "c0__finish_without_proposal", "{}"),
            ("call-7", "c1__notgranted", "{}"),
        ];
        let mut oracle = GroupedOracle::new(&constituents, &[]);
        assert_eq!(oracle.remaining_rounds() as usize, CELL_TOOL_STEP_BUDGET);
        // The one call with no answer at all, taken on a throwaway oracle so
        // the ordered comparison below is not disturbed.
        let mut refusing = GroupedOracle::new(&constituents, &[]);
        for (_, name, arguments) in &calls[..6] {
            refusing.answer(name, arguments).unwrap();
        }
        assert!(matches!(
            refusing.answer("c0__finish_without_proposal", "{}"),
            Err(ControllerError::ProviderContract { .. })
        ));
        let open: Vec<(&str, &str, &str)> = calls
            .iter()
            .filter(|(id, _, _)| *id != "call-6")
            .copied()
            .collect();
        let answers: Vec<String> = open
            .iter()
            .map(|(_, name, arguments)| oracle.answer(name, arguments).unwrap())
            .collect();
        let round_zero = oracle_round(&open, "soul-grouped");
        let GroupedLoopEvaluation::Continue { conversation } =
            evaluate_grouped_loop("Decide together.", &constituents, &[round_zero.clone()])
                .unwrap()
        else {
            panic!("a grouped round with one handle still open finalized")
        };
        assert_eq!(answers, tool_results(&conversation));

        // And the evaluator refuses the transcript the oracle refuses.
        let contradicting = oracle_round(
            &[
                ("call-8", handle_zero.as_str(), speech.as_str()),
                ("call-9", "c0__finish_without_proposal", "{}"),
            ],
            "soul-grouped-contradiction",
        );
        assert!(matches!(
            evaluate_grouped_loop("Decide together.", &constituents, &[contradicting]),
            Err(ControllerError::ProviderContract { .. })
        ));

        // Seeding: the fold carries across rounds and the budget shrinks with
        // it, so `maxTurns` can never exceed what the evaluator would allow.
        let seeded = GroupedOracle::new(&constituents, &[round_zero.clone(), round_zero]);
        assert_eq!(
            seeded.remaining_rounds() as usize,
            CELL_TOOL_STEP_BUDGET - 2
        );
    }

    /// Soul: the arguments the SDK path can hand an evaluator are the stripped
    /// ones the SDK's own validation produced, and the connector path refuses
    /// what that validation quietly admits. Both strings are recorded here so
    /// the divergence is a fact rather than a guess (see the sidecar's
    /// `soul-zod-liability.test.ts` for the other half of the chain).
    #[test]
    fn soul_a_property_outside_the_schema_is_a_need_on_the_connector_path() {
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let granted = vec![speak_snapshot(opportunity.affordance_ids[0])];
        let mut fold = OperationalFold::new();
        // What a model writes, and what the connector's decoder does with it.
        assert_eq!(
            operational_tool_result(
                &granted,
                &mut fold,
                RECORD_NEED_TOOL,
                r#"{"detail":"no route","extra":true}"#,
            )
            .unwrap(),
            "arguments recorded as a need",
        );
        // What the SDK's validation hands the oracle for the same call.
        assert_eq!(
            operational_tool_result(
                &granted,
                &mut fold,
                RECORD_NEED_TOOL,
                r#"{"detail":"no route"}"#,
            )
            .unwrap(),
            "need recorded",
        );
    }

    fn narrative_interpreter_in_flight(
        command_id: CommandId,
        opportunity: &DecisionOpportunity,
        turn: &PersonaTurn,
        interpreter_prompt: &str,
        model: &str,
        completed: Vec<InferenceOutput>,
    ) -> ControllerWork {
        let InterpreterLoopEvaluation::Continue { conversation } =
            evaluate_interpreter_loop(turn, interpreter_prompt, &completed).unwrap()
        else {
            panic!("Interpreter fixture unexpectedly finalized")
        };
        let request =
            interpreter_request(command_id, completed.len(), model, conversation).unwrap();
        ControllerWork::Narrative(NarrativeCheckpoint::InterpreterInFlight {
            command_id,
            turn: turn.clone(),
            interpreter_prompt: interpreter_prompt.into(),
            components: fixture_components(),
            interruption: None,
            opportunity: opportunity.clone(),
            granted: vec![speak_snapshot(opportunity.affordance_ids[0])],
            completed,
            invocation: PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, request).unwrap(),
        })
    }

    struct RecordingWorkStore {
        persisted: Arc<AtomicBool>,
        work: Mutex<BTreeMap<CommandId, ControllerWork>>,
    }

    #[async_trait]
    impl ControllerWorkStore for RecordingWorkStore {
        async fn lookup(
            &self,
            command_id: CommandId,
        ) -> Result<ControllerWorkLookup, ControllerWorkStoreError> {
            Ok(self
                .work
                .lock()
                .unwrap()
                .get(&command_id)
                .cloned()
                .map(ControllerWorkLookup::Confirmed)
                .unwrap_or(ControllerWorkLookup::Missing))
        }

        async fn persist(
            &self,
            work: &ControllerWork,
        ) -> Result<ControllerWorkWrite, ControllerWorkStoreError> {
            if !work.integrity_is_valid() {
                return Err(ControllerWorkStoreError::new("invalid controller work"));
            }
            let command_id = work.command_id();
            let mut stored = self.work.lock().unwrap();
            if let Some(existing) = stored.get(&command_id) {
                if existing == work {
                    return Ok(ControllerWorkWrite::AlreadyPresent);
                }
                if existing.lane() != work.lane() {
                    return Err(ControllerWorkStoreError::CommandModeConflict);
                }
                if !valid_controller_work_progression(existing, work) {
                    return Err(ControllerWorkStoreError::new(
                        "controller checkpoint progression conflict",
                    ));
                }
            } else if !work.is_initial() {
                return Err(ControllerWorkStoreError::new(
                    "controller work skipped its durable pre-inference boundary",
                ));
            }
            stored.insert(command_id, work.clone());
            self.persisted.store(true, Ordering::SeqCst);
            Ok(ControllerWorkWrite::Applied)
        }

        async fn custody_probe(&self) -> Result<ControllerWorkCustody, ControllerWorkStoreError> {
            let stored = self.work.lock().unwrap();
            let count = |lane: WorkLane| stored.values().filter(|work| work.lane() == lane).count();
            Ok(ControllerWorkCustody::Owned {
                narrative_commands: count(WorkLane::Narrative),
                operational_commands: count(WorkLane::Operational),
                elaboration_commands: count(WorkLane::Elaboration),
                seed_commands: count(WorkLane::Seed),
            })
        }

        /// In map order: this store keeps no write time.
        async fn elaboration_in_flight(
            &self,
        ) -> Result<Vec<(CommandId, ElaboratorSession)>, ControllerWorkStoreError> {
            Ok(self
                .work
                .lock()
                .unwrap()
                .values()
                .filter_map(in_flight_elaboration)
                .collect())
        }
    }

    async fn active_mailbox(
        controller: NewController,
    ) -> (
        tempfile::TempDir,
        WorldMailbox,
        tokio::task::JoinHandle<()>,
        SubjectSnapshot,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let creation = mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights: crate::tests::stock_weights(),
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Controller Fixture".into(),
                    brief: String::new(),
                    patch: WorldPatch {
                        declarations: vec![
                            Declaration::Entity(EntityDeclaration {
                                handle: DraftHandle::new("commons"),
                                label: "The Commons".into(),
                                kind: EntityKind::Place,
                                container: None,
                                scale: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("subject"),
                                label: "Subject".into(),
                                kind: SubjectKind::Person,
                                controller,
                                affordances: kernel_speak_grant(),
                                // Speech needs a room to fill.
                                position: Some(Ref::Draft(DraftHandle::new("commons"))),
                                import_key: None,
                            }),
                        ],
                        operations: Vec::new(),
                        evidence: Vec::new(),
                    },
                    scale_intent: WorldScaleIntentRef::default(),
                    grammar: None,
                    era: None,
                    detail_profile: None,
                },
                &authenticated,
            )
            .await
            .unwrap();
        let mut snapshot = mailbox.snapshot().await.unwrap();
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: creation.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);
        let subject = snapshot.subjects[0].clone();
        (directory, mailbox, task, subject)
    }

    fn output(
        events: Vec<InferenceEvent>,
        receipt: &str,
    ) -> Result<InferenceOutput, InferenceFault> {
        Ok(InferenceOutput {
            events,
            receipt_digest: format!("sha256:{receipt}"),
            usage: None,
        })
    }

    fn models() -> ControllerModels {
        ControllerModels {
            projector: "projector".into(),
            persona: "persona".into(),
            interpreter: "interpreter".into(),
            operational_agent: "operator".into(),
            elaborator: "elaborator".into(),
        }
    }

    #[tokio::test]
    async fn narrative_turn_is_persisted_before_total_interpretation_and_shared_submit() {
        let (_directory, mailbox, task, _subject) =
            active_mailbox(NewController::NarrativePersona).await;
        let persisted = Arc::new(AtomicBool::new(false));
        let source = "I say, \"The rain has teeth tonight.\"";
        let speech = "The rain has teeth tonight.";
        let start = source.find(speech).unwrap();
        let port = Arc::new(RecordingPort {
            outputs: Mutex::new(vec![
                output(
                    vec![InferenceEvent::Text("Cold rain needles the bridge.".into())],
                    "projector",
                ),
                output(vec![InferenceEvent::Text(source.into())], "persona"),
                output(
                    vec![
                        InferenceEvent::ToolCall {
                            call_id: "call_bad_span".into(),
                            name: INTERPRETER_SPEAK_TOOL.into(),
                            arguments: json!({ "source_quote": "words the prose never says" })
                                .to_string(),
                        },
                        InferenceEvent::ToolCall {
                            call_id: "call_speak".into(),
                            name: INTERPRETER_SPEAK_TOOL.into(),
                            arguments: json!({ "source_quote": speech }).to_string(),
                        },
                        InferenceEvent::ToolCall {
                            call_id: "call_finish".into(),
                            name: FINISH_INTERPRETATION_TOOL.into(),
                            arguments: "{}".into(),
                        },
                    ],
                    "interpreter",
                ),
            ]),
            persisted_before_interpreter: persisted.clone(),
        });
        let store = Arc::new(RecordingWorkStore {
            persisted,
            work: Mutex::new(BTreeMap::new()),
        });
        let runner = ControllerRunner::open(mailbox.clone(), port, store, models())
            .expect("the fixture ports open");
        let opportunity = mailbox.snapshot().await.unwrap().opportunities[0].clone();
        let command_id = CommandId::new();
        let run = runner
            .run_narrative(command_id, &opportunity)
            .await
            .unwrap();
        let NarrativeRun::Completed(decision) = run else {
            panic!("turn remained pending")
        };
        assert_eq!(
            decision.capture.speech,
            vec![SourceRange {
                start_byte: start,
                end_byte: start + speech.len(),
            }]
        );
        assert_eq!(decision.capture.gaps.len(), 1);
        assert_eq!(decision.turn.source_prose(), source);
        assert!(matches!(
            decision.submission,
            SubmissionDisposition::Completed(_)
        ));
        // The same scope at a later revision is the same binding, so a caller
        // holding a fresher snapshot resumes this run instead of failing.
        let later_opportunity = mailbox.snapshot().await.unwrap().opportunities[0].clone();
        assert_ne!(later_opportunity.revision, opportunity.revision);
        let NarrativeRun::Completed(resumed) = runner
            .run_narrative(command_id, &later_opportunity)
            .await
            .unwrap()
        else {
            panic!("a later view of the same scope did not resume the run")
        };
        assert!(matches!(
            resumed.submission,
            SubmissionDisposition::PreviouslyConfirmed(_)
        ));
        let NarrativeRun::Completed(replayed) = runner
            .run_narrative(command_id, &opportunity)
            .await
            .unwrap()
        else {
            panic!("terminal narrative work was not lookup-first")
        };
        assert!(matches!(
            replayed.submission,
            SubmissionDisposition::PreviouslyConfirmed(_)
        ));
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 1);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn operational_agent_uses_the_same_world_submission_without_exposed_authority() {
        let (_directory, mailbox, task, _subject) =
            active_mailbox(NewController::OperationalAgent).await;
        let persisted = Arc::new(AtomicBool::new(false));
        let port = Arc::new(RecordingPort {
            outputs: Mutex::new(vec![output(
                vec![
                    InferenceEvent::ToolCall {
                        call_id: "need".into(),
                        name: RECORD_NEED_TOOL.into(),
                        arguments: json!({"detail":"No wind reading is available."}).to_string(),
                    },
                    InferenceEvent::ToolCall {
                        call_id: "speak".into(),
                        name: INTERPRETER_SPEAK_TOOL.into(),
                        arguments: json!({"text":"Close the western span."}).to_string(),
                    },
                ],
                "operational",
            )]),
            persisted_before_interpreter: persisted.clone(),
        });
        let store = Arc::new(RecordingWorkStore {
            persisted,
            work: Mutex::new(BTreeMap::new()),
        });
        let runner = ControllerRunner::open(mailbox.clone(), port, store, models())
            .expect("the fixture ports open");
        let opportunity = mailbox.snapshot().await.unwrap().opportunities[0].clone();
        let command_id = CommandId::new();
        let run = runner
            .run_operational(command_id, &opportunity)
            .await
            .unwrap();
        let OperationalRun::Completed(decision) = run else {
            panic!("operational work remained pending")
        };
        assert_eq!(decision.capture.needs.len(), 1);
        assert!(matches!(
            decision.submission,
            SubmissionDisposition::Completed(_)
        ));
        let OperationalRun::Completed(replayed) = runner
            .run_operational(command_id, &opportunity)
            .await
            .unwrap()
        else {
            panic!("terminal operational work was not lookup-first")
        };
        assert!(matches!(
            replayed.submission,
            SubmissionDisposition::PreviouslyConfirmed(_)
        ));
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 1);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn narrative_no_proposal_commits_an_exact_world_decline_and_replays() {
        let (_directory, mailbox, task, _subject) =
            active_mailbox(NewController::NarrativePersona).await;
        let persisted = Arc::new(AtomicBool::new(false));
        let source = "I listen to the rain and let the question pass.";
        let port = Arc::new(RecordingPort {
            outputs: Mutex::new(vec![
                output(
                    vec![InferenceEvent::Text(
                        "Rain ticks against the bridge rail.".into(),
                    )],
                    "decline-projector",
                ),
                output(vec![InferenceEvent::Text(source.into())], "decline-persona"),
                output(
                    vec![
                        InferenceEvent::ToolCall {
                            call_id: "gap".into(),
                            name: INTERPRETER_RECORD_GAP_TOOL.into(),
                            arguments: json!({
                                "kind":"unresolved",
                                "source_quote":source,
                                "detail":"The prose expresses no supported world action."
                            })
                            .to_string(),
                        },
                        InferenceEvent::ToolCall {
                            call_id: "finish".into(),
                            name: FINISH_INTERPRETATION_TOOL.into(),
                            arguments: "{}".into(),
                        },
                    ],
                    "decline-interpreter",
                ),
            ]),
            persisted_before_interpreter: persisted.clone(),
        });
        let store = Arc::new(RecordingWorkStore {
            persisted,
            work: Mutex::new(BTreeMap::new()),
        });
        let runner = ControllerRunner::open(mailbox.clone(), port, store, models())
            .expect("the fixture ports open");
        let opportunity = mailbox.snapshot().await.unwrap().opportunities[0].clone();
        let command_id = CommandId::new();
        let NarrativeRun::Completed(decision) = runner
            .run_narrative(command_id, &opportunity)
            .await
            .unwrap()
        else {
            panic!("narrative decline remained pending")
        };
        assert!(!decision.capture.addresses());
        assert_eq!(decision.capture.gaps.len(), 1);
        let applied = match decision.submission {
            SubmissionDisposition::NoProposal(SubmitReceipt::Applied(receipt)) => receipt,
            other => panic!("narrative decline was not canonically applied: {other:?}"),
        };
        assert_eq!(applied.resulting_revision, opportunity.revision + 1);
        let after = mailbox.snapshot().await.unwrap();
        assert_eq!(after.revision, opportunity.revision + 1);
        assert!(mailbox.operator_log().await.unwrap().is_empty());
        let refreshed = after.opportunities[0].clone();
        assert_ne!(refreshed, opportunity);
        assert_eq!(refreshed.scope_digest, opportunity.scope_digest);
        // A digest the world does not derive selects nothing: the scope is
        // still offered, at a digest this caller did not see.
        let mut forged = opportunity.clone();
        forged.scope_digest = ScopeDigest::fixture("sha256:not-this-scope");
        assert!(matches!(
            runner.run_narrative(CommandId::new(), &forged).await,
            Err(ControllerError::ScopeMoved)
        ));
        let NarrativeRun::Completed(resumed) =
            runner.run_narrative(command_id, &refreshed).await.unwrap()
        else {
            panic!("a later view of the same scope did not resume the run")
        };
        assert!(matches!(
            resumed.submission,
            SubmissionDisposition::NoProposal(SubmitReceipt::AlreadyApplied(ref receipt))
                if receipt == &applied
        ));

        let NarrativeRun::Completed(replayed) = runner
            .run_narrative(command_id, &opportunity)
            .await
            .unwrap()
        else {
            panic!("persisted narrative decline did not replay")
        };
        assert!(matches!(
            replayed.submission,
            SubmissionDisposition::NoProposal(SubmitReceipt::AlreadyApplied(ref receipt))
                if receipt == &applied
        ));
        assert_eq!(mailbox.snapshot().await.unwrap(), after);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn operational_no_proposal_commits_an_exact_world_decline_and_replays() {
        let (_directory, mailbox, task, _subject) =
            active_mailbox(NewController::OperationalAgent).await;
        let persisted = Arc::new(AtomicBool::new(false));
        let port = Arc::new(RecordingPort {
            outputs: Mutex::new(vec![output(
                vec![
                    InferenceEvent::ToolCall {
                        call_id: "need".into(),
                        name: RECORD_NEED_TOOL.into(),
                        arguments: json!({"detail":"No current intervention is warranted."})
                            .to_string(),
                    },
                    InferenceEvent::ToolCall {
                        call_id: "finish".into(),
                        name: FINISH_WITHOUT_PROPOSAL_TOOL.into(),
                        arguments: "{}".into(),
                    },
                ],
                "decline-operational",
            )]),
            persisted_before_interpreter: persisted.clone(),
        });
        let store = Arc::new(RecordingWorkStore {
            persisted,
            work: Mutex::new(BTreeMap::new()),
        });
        let runner = ControllerRunner::open(mailbox.clone(), port, store, models())
            .expect("the fixture ports open");
        let opportunity = mailbox.snapshot().await.unwrap().opportunities[0].clone();
        let command_id = CommandId::new();
        let OperationalRun::Completed(decision) = runner
            .run_operational(command_id, &opportunity)
            .await
            .unwrap()
        else {
            panic!("operational decline remained pending")
        };
        assert!(decision.capture.proposal.is_none());
        assert_eq!(decision.capture.needs.len(), 1);
        let applied = match decision.submission {
            SubmissionDisposition::NoProposal(SubmitReceipt::Applied(receipt)) => receipt,
            other => panic!("operational decline was not canonically applied: {other:?}"),
        };
        assert_eq!(applied.resulting_revision, opportunity.revision + 1);
        let after = mailbox.snapshot().await.unwrap();
        assert_eq!(after.revision, opportunity.revision + 1);
        assert!(mailbox.operator_log().await.unwrap().is_empty());

        let OperationalRun::Completed(replayed) = runner
            .run_operational(command_id, &opportunity)
            .await
            .unwrap()
        else {
            panic!("persisted operational decline did not replay")
        };
        assert!(matches!(
            replayed.submission,
            SubmissionDisposition::NoProposal(SubmitReceipt::AlreadyApplied(ref receipt))
                if receipt == &applied
        ));
        assert_eq!(mailbox.snapshot().await.unwrap(), after);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn controller_work_reopens_and_replays_the_exact_connector_invocation() {
        let (directory, mailbox, task, _subject) =
            active_mailbox(NewController::NarrativePersona).await;
        let path = directory.path().join("controller-work.cc");
        let store = Arc::new(CultCacheControllerWorkStore::open(&path).unwrap());
        let source = "I say, \"The rain has teeth tonight.\"";
        let speech = "The rain has teeth tonight.";
        let start = source.find(speech).unwrap();
        let persisted = Arc::new(AtomicBool::new(true));
        let runner = ControllerRunner::open(
            mailbox.clone(),
            Arc::new(RecordingPort {
                outputs: Mutex::new(vec![
                    output(
                        vec![InferenceEvent::Text("Cold rain needles the bridge.".into())],
                        "reopen-projector",
                    ),
                    output(vec![InferenceEvent::Text(source.into())], "reopen-persona"),
                    Err(InferenceFault::retryable("connector transport interrupted")),
                ]),
                persisted_before_interpreter: persisted.clone(),
            }),
            store.clone(),
            models(),
        )
        .expect("the fixture ports open");
        let opportunity = mailbox.snapshot().await.unwrap().opportunities[0].clone();
        let command_id = CommandId::new();
        let NarrativeRun::Pending(first_pending) = runner
            .run_narrative(command_id, &opportunity)
            .await
            .unwrap()
        else {
            panic!("interrupted Interpreter unexpectedly completed")
        };
        assert_eq!(
            first_pending.reason(),
            ControllerPendingReason::InferenceRetryable
        );
        assert_eq!(first_pending.mode(), ControllerMode::NarrativePersona);
        assert_eq!(first_pending.persona_prose(), Some(source));
        let pending = first_pending.work;
        let NarrativeCheckpoint::InterpreterInFlight {
            invocation: exact_invocation,
            ..
        } = &pending
        else {
            panic!("interrupted Interpreter lost its persisted Persona turn")
        };
        let exact_invocation = exact_invocation.clone();
        assert!(pending.integrity_is_valid());

        drop(runner);
        drop(store);
        let reopened = Arc::new(CultCacheControllerWorkStore::open(&path).unwrap());
        let ControllerWorkLookup::Confirmed(ControllerWork::Narrative(reopened_pending)) =
            reopened.lookup(command_id).await.unwrap()
        else {
            panic!("exact command was not recovered")
        };
        assert_eq!(reopened_pending, pending);
        let NarrativeCheckpoint::InterpreterInFlight {
            invocation: reopened_invocation,
            ..
        } = &reopened_pending
        else {
            panic!("reopened command changed checkpoint")
        };
        assert_eq!(reopened_invocation, &exact_invocation);

        let replay_port = Arc::new(ExactReplayPort {
            expected: exact_invocation,
            output: Mutex::new(Some(output(
                vec![
                    InferenceEvent::ToolCall {
                        call_id: "bad-span".into(),
                        name: INTERPRETER_SPEAK_TOOL.into(),
                        arguments: json!({ "source_quote": "words the prose never says" })
                            .to_string(),
                    },
                    InferenceEvent::ToolCall {
                        call_id: "exact-span".into(),
                        name: INTERPRETER_SPEAK_TOOL.into(),
                        arguments: json!({ "source_quote": speech }).to_string(),
                    },
                    InferenceEvent::ToolCall {
                        call_id: "finish".into(),
                        name: FINISH_INTERPRETATION_TOOL.into(),
                        arguments: "{}".into(),
                    },
                ],
                "replayed-interpreter",
            ))),
            seen: AtomicBool::new(false),
        });
        let recovery_runner = ControllerRunner::open(
            mailbox.clone(),
            replay_port.clone(),
            reopened.clone(),
            models(),
        )
        .expect("the fixture ports open");
        let NarrativeRun::Completed(decision) = recovery_runner
            .run_narrative(command_id, &opportunity)
            .await
            .unwrap()
        else {
            panic!("completed connector replay did not continue")
        };
        assert!(replay_port.seen.load(Ordering::SeqCst));
        assert_eq!(decision.turn.source_prose(), source);
        assert_eq!(
            decision.capture.speech,
            vec![SourceRange {
                start_byte: start,
                end_byte: start + speech.len(),
            }]
        );
        assert_eq!(decision.capture.gaps.len(), 1);
        assert!(matches!(
            decision.submission,
            SubmissionDisposition::Completed(_)
        ));
        let captured = decision.capture.clone();

        drop(recovery_runner);
        drop(reopened);
        let reopened_terminal = CultCacheControllerWorkStore::open(&path).unwrap();
        let ControllerWorkLookup::Confirmed(ControllerWork::Narrative(terminal)) =
            reopened_terminal.lookup(command_id).await.unwrap()
        else {
            panic!("terminal command was not recovered")
        };
        let NarrativeCheckpoint::ReadyToSubmit {
            turn,
            interpreter_prompt,
            completed,
            ..
        } = &terminal
        else {
            panic!("terminal command changed checkpoint")
        };
        assert_eq!(
            derive_narrative_capture(turn, interpreter_prompt, completed).unwrap(),
            captured
        );
        let log = mailbox.operator_log().await.unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].speech.as_ref().map(Statement::as_str), Some(speech));

        drop(reopened_terminal);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a local model server on GHOSTLIGHT_LOCAL_ENDPOINT, or a connector at GHOSTLIGHT_ACCEPTANCE_CONNECTOR with its key as the systemd credential `connector-key`"]
    async fn real_local_model_cognition_modes_commit_speech() {
        // The connector, when named, replaces the local server: the key reaches
        // the process only as the credential file systemd mounts, never as a value.
        let connector_endpoint: Option<SocketAddr> = std::env::var("GHOSTLIGHT_ACCEPTANCE_CONNECTOR")
            .ok()
            .map(|endpoint| endpoint.parse().expect("GHOSTLIGHT_ACCEPTANCE_CONNECTOR must be a socket address"));
        let local_endpoint: Option<SocketAddr> = match connector_endpoint {
            Some(_) => None,
            None => Some(
                std::env::var("GHOSTLIGHT_LOCAL_ENDPOINT")
                    .expect("GHOSTLIGHT_LOCAL_ENDPOINT is required")
                    .parse()
                    .expect("GHOSTLIGHT_LOCAL_ENDPOINT must be a socket address"),
            ),
        };
        let local_model_prefix = std::env::var("GHOSTLIGHT_LOCAL_MODEL_PREFIX")
            .unwrap_or_else(|_| DEFAULT_LOCAL_MODEL_PREFIX.to_owned());
        let runtime_id = std::env::var("GHOSTLIGHT_ACCEPTANCE_RUNTIME_ID")
            .expect("GHOSTLIGHT_ACCEPTANCE_RUNTIME_ID is required");
        let models = ControllerModels {
            projector: std::env::var("GHOSTLIGHT_CONTROLLER_PROJECTOR_MODEL")
                .expect("GHOSTLIGHT_CONTROLLER_PROJECTOR_MODEL is required"),
            persona: std::env::var("GHOSTLIGHT_CONTROLLER_PERSONA_MODEL")
                .expect("GHOSTLIGHT_CONTROLLER_PERSONA_MODEL is required"),
            interpreter: std::env::var("GHOSTLIGHT_CONTROLLER_INTERPRETER_MODEL")
                .expect("GHOSTLIGHT_CONTROLLER_INTERPRETER_MODEL is required"),
            operational_agent: std::env::var("GHOSTLIGHT_CONTROLLER_OPERATIONAL_MODEL")
                .expect("GHOSTLIGHT_CONTROLLER_OPERATIONAL_MODEL is required"),
            elaborator: std::env::var("GHOSTLIGHT_CONTROLLER_ELABORATOR_MODEL")
                .expect("GHOSTLIGHT_CONTROLLER_ELABORATOR_MODEL is required"),
        };
        let persona_log = std::env::var_os("GHOSTLIGHT_ACCEPTANCE_PERSONA_PROSE_LOG")
            .expect("GHOSTLIGHT_ACCEPTANCE_PERSONA_PROSE_LOG is required");

        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("acceptance-owner");
        let human = PrincipalId::new("acceptance-roll-caller");
        let owner_caller = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let human_caller = AuthenticatedCaller::fixture(CallerId::Principal(human.clone()));
        let creation = mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights: crate::tests::stock_weights(),
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Midnight Roll Call".into(),
                    brief: String::new(),
                    patch: WorldPatch {
                        declarations: vec![
                            Declaration::Entity(EntityDeclaration {
                                handle: DraftHandle::new("roll-hall"),
                                label: "The Roll Hall".into(),
                                kind: EntityKind::Place,
                                container: None,
                                scale: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("roll-caller"),
                                label: "Iris, the midnight roll caller".into(),
                                kind: SubjectKind::Person,
                                controller: NewController::Human {
                                    principal: human.clone(),
                                },
                                affordances: kernel_speak_grant(),
                                position: Some(Ref::Draft(DraftHandle::new("roll-hall"))),
                                import_key: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("watch-officer"),
                                label: "Mara, a watch officer who answers direct roll calls aloud in one short sentence".into(),
                                kind: SubjectKind::Person,
                                controller: NewController::NarrativePersona,
                                affordances: kernel_speak_grant(),
                                position: Some(Ref::Draft(DraftHandle::new("roll-hall"))),
                                import_key: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("signal-council"),
                                label: "The Signal Council, which answers direct roll calls aloud with one short operational sentence".into(),
                                kind: SubjectKind::Institution,
                                controller: NewController::OperationalAgent,
                                affordances: kernel_speak_grant(),
                                position: Some(Ref::Draft(DraftHandle::new("roll-hall"))),
                                import_key: None,
                            }),
                        ],
                        operations: Vec::new(),
                        evidence: Vec::new(),
                    },
                    scale_intent: WorldScaleIntentRef::default(),
                    grammar: None,
                    era: None,
                    detail_profile: None,
                },
                &owner_caller,
            )
            .await
            .unwrap();

        let mut snapshot = mailbox.snapshot().await.unwrap();
        mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: CommandId::new(),
                    world_id: creation.world_id,
                    expected_revision: snapshot.revision,
                    caller: CallerId::Principal(owner.clone()),
                    body: CommandBody::ApproveDraft,
                },
                &owner_caller,
            )
            .await
            .unwrap();
        snapshot = mailbox.snapshot().await.unwrap();
        mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: CommandId::new(),
                    world_id: creation.world_id,
                    expected_revision: snapshot.revision,
                    caller: CallerId::Principal(human.clone()),
                    body: CommandBody::ApproveDraft,
                },
                &human_caller,
            )
            .await
            .unwrap();
        snapshot = mailbox.snapshot().await.unwrap();
        mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: CommandId::new(),
                    world_id: creation.world_id,
                    expected_revision: snapshot.revision,
                    caller: CallerId::Principal(owner.clone()),
                    body: CommandBody::ActivateWorld,
                },
                &owner_caller,
            )
            .await
            .unwrap();

        snapshot = mailbox.snapshot().await.unwrap();
        assert!(snapshot.phase == WorldPhase::Active);
        let human_subject = snapshot
            .subjects
            .iter()
            .find(|subject| subject.human_controller.as_ref() == Some(&human))
            .cloned()
            .unwrap();
        let human_opportunity = snapshot
            .opportunities
            .iter()
            .find(|opportunity| Some(opportunity.controller_id) == human_subject.controller_id)
            .cloned()
            .unwrap();
        let human_speak = *snapshot
            .affordances
            .iter()
            .find(|entry| {
                entry.entry.kind.0 == SPEAK_KIND && human_subject.affordances.contains(&entry.id)
            })
            .map(|entry| &entry.id)
            .unwrap();
        let seed = "Mara and the Signal Council, answer the midnight roll call aloud now. Each of you, say in one short sentence that you hear me.";
        let seed_command = CommandId::new();
        let seed_receipt = mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: seed_command,
                    world_id: creation.world_id,
                    expected_revision: snapshot.revision,
                    caller: CallerId::Principal(human.clone()),
                    body: CommandBody::ExerciseDecision {
                        opportunity: human_opportunity,
                        invocation: DecisionInvocation {
                            affordance: human_speak,
                            bindings: Vec::new(),
                            proposed: Vec::new(),
                            speech: Some(Statement::new(seed).unwrap()),
                            display: None,
                        },
                    },
                },
                &human_caller,
            )
            .await
            .unwrap();
        assert!(matches!(seed_receipt, SubmitReceipt::Applied(_)));

        let connector = connector_endpoint.map(|endpoint| ConnectorBinding {
            endpoint,
            key_path: PathBuf::from(
                std::env::var_os("CREDENTIALS_DIRECTORY")
                    .expect("a connector run needs the systemd credential directory"),
            )
            .join("connector-key"),
            caller_runtime_id: runtime_id.clone(),
        });
        let local = local_endpoint.map(|endpoint| LocalBinding {
            endpoint,
            model_prefix: local_model_prefix,
            caller_runtime_id: runtime_id,
        });
        let inference = open_inference(connector, None, local, None, &models.each()).unwrap();
        let work = open_controller_work(directory.path().join("controller-work.cc")).unwrap();
        let runner = ControllerRunner::open(mailbox.clone(), inference, work, models).unwrap();

        snapshot = mailbox.snapshot().await.unwrap();
        let log = mailbox.operator_log().await.unwrap();
        assert!(log.len() == 1);
        let seeded_text = log[0].speech.as_ref().unwrap();
        assert!(seeded_text.as_str().as_bytes() == seed.as_bytes());
        let narrative_subject = snapshot
            .subjects
            .iter()
            .find(|subject| subject.controller_mode == Some(ControllerMode::NarrativePersona))
            .cloned()
            .unwrap();
        let narrative_opportunity = snapshot
            .opportunities
            .iter()
            .find(|opportunity| Some(opportunity.controller_id) == narrative_subject.controller_id)
            .cloned()
            .unwrap();
        let narrative_command = CommandId::new();
        let narrative_run = match runner
            .run_narrative(narrative_command, &narrative_opportunity)
            .await
        {
            Ok(run) => run,
            Err(_) => panic!("NarrativePersona acceptance returned an error"),
        };
        let NarrativeRun::Completed(narrative_decision) = narrative_run else {
            panic!("NarrativePersona acceptance did not complete")
        };
        let narrative_receipt = match narrative_decision.submission() {
            SubmissionDisposition::Completed(SubmitReceipt::Applied(receipt)) => receipt,
            _ => panic!("NarrativePersona acceptance did not apply one world command"),
        };
        assert!(narrative_receipt.command_id == narrative_command);
        assert!(narrative_decision.persona_turn().receipt_is_valid());
        assert!(
            !narrative_decision
                .persona_turn()
                .binding()
                .projector_receipt_digest
                .is_empty()
        );
        assert!(
            !narrative_decision
                .persona_turn()
                .binding()
                .persona_inference_receipt_digest
                .is_empty()
        );
        assert!(
            narrative_decision
                .persona_turn()
                .binding()
                .opportunity_digest
                == narrative_opportunity.digest().unwrap()
        );
        assert!(
            narrative_decision.persona_turn().binding().world_revision
                == narrative_opportunity.revision
        );
        assert!(
            narrative_decision.persona_turn().binding().scope_digest
                == narrative_opportunity.scope_digest.as_str()
        );
        let persona_prose = narrative_decision.persona_turn().source_prose().to_owned();
        assert!(!persona_prose.trim().is_empty());
        assert!(persona_prose.len() <= 65_536);
        assert!(!narrative_decision.capture().inference_receipts.is_empty());
        let narrative_span = narrative_decision.capture().speech[0].clone();
        let narrative_speech = persona_prose
            .get(narrative_span.start_byte..narrative_span.end_byte)
            .unwrap()
            .to_owned();
        assert!(!narrative_speech.trim().is_empty());
        let ControllerWorkLookup::Confirmed(ControllerWork::Narrative(
            NarrativeCheckpoint::ReadyToSubmit {
                completed: persisted_interpreter_outputs,
                ..
            },
        )) = runner.work.lookup(narrative_command).await.unwrap()
        else {
            panic!("NarrativePersona acceptance evidence was not durable")
        };
        let interpreter_speak = persisted_interpreter_outputs
            .iter()
            .flat_map(|output| output.events.iter())
            .filter_map(|event| match event {
                InferenceEvent::ToolCall {
                    name, arguments, ..
                } if name == INTERPRETER_SPEAK_TOOL => {
                    serde_json::from_str::<InterpreterSpeakCall>(arguments).ok()
                }
                InferenceEvent::Text(_) | InferenceEvent::ToolCall { .. } => None,
            })
            .find(|call| call.source_quote == narrative_speech)
            .unwrap();
        assert!(interpreter_speak.source_quote == narrative_speech);

        snapshot = mailbox.snapshot().await.unwrap();
        let log = mailbox.operator_log().await.unwrap();
        assert!(log.len() == 2);
        assert!(snapshot.revision == narrative_opportunity.revision + 1);
        let narrative_event = log
            .iter()
            .find(|event| event.speaker == narrative_subject.id)
            .unwrap();
        let committed_narrative_speech = narrative_event.speech.as_ref().unwrap();
        assert!(committed_narrative_speech.as_str().as_bytes() == narrative_speech.as_bytes());

        let operational_subject = snapshot
            .subjects
            .iter()
            .find(|subject| subject.controller_mode == Some(ControllerMode::OperationalAgent))
            .cloned()
            .unwrap();
        let operational_opportunity = snapshot
            .opportunities
            .iter()
            .find(|opportunity| {
                Some(opportunity.controller_id) == operational_subject.controller_id
            })
            .cloned()
            .unwrap();
        let operational_command = CommandId::new();
        let operational_run = match runner
            .run_operational(operational_command, &operational_opportunity)
            .await
        {
            Ok(run) => run,
            Err(_) => panic!("OperationalAgent acceptance returned an error"),
        };
        let OperationalRun::Completed(operational_decision) = operational_run else {
            panic!("OperationalAgent acceptance did not complete")
        };
        let operational_receipt = match operational_decision.submission() {
            SubmissionDisposition::Completed(SubmitReceipt::Applied(receipt)) => receipt,
            _ => panic!("OperationalAgent acceptance did not apply one world command"),
        };
        assert!(operational_receipt.command_id == operational_command);
        assert!(!operational_decision.capture().inference_receipts.is_empty());
        let operational_speech = operational_decision
            .capture()
            .proposal
            .as_ref()
            .and_then(|invocation| invocation.speech.as_ref())
            .unwrap()
            .as_str()
            .to_owned();
        assert!(!operational_speech.trim().is_empty());
        let ControllerWorkLookup::Confirmed(ControllerWork::Operational(
            OperationalCheckpoint::ReadyToSubmit {
                completed: persisted_agent_outputs,
                ..
            },
        )) = runner.work.lookup(operational_command).await.unwrap()
        else {
            panic!("OperationalAgent acceptance evidence was not durable")
        };
        let operational_speak = persisted_agent_outputs
            .iter()
            .flat_map(|output| output.events.iter())
            .find_map(|event| match event {
                InferenceEvent::ToolCall {
                    name, arguments, ..
                } if name == SPEAK_KIND => {
                    serde_json::from_str::<OperationalSpeakCall>(arguments).ok()
                }
                InferenceEvent::Text(_) | InferenceEvent::ToolCall { .. } => None,
            })
            .unwrap();
        assert!(operational_speak.text.as_bytes() == operational_speech.as_bytes());

        snapshot = mailbox.snapshot().await.unwrap();
        let log = mailbox.operator_log().await.unwrap();
        assert!(log.len() == 3);
        assert!(snapshot.revision == operational_opportunity.revision + 1);
        let operational_event = log
            .iter()
            .find(|event| event.speaker == operational_subject.id)
            .unwrap();
        let committed_operational_speech = operational_event.speech.as_ref().unwrap();
        assert!(committed_operational_speech.as_str().as_bytes() == operational_speech.as_bytes());

        drop(runner);
        drop(mailbox);
        task.await.unwrap();

        let mut persona_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(persona_log)
            .unwrap();
        std::io::Write::write_all(&mut persona_file, persona_prose.as_bytes()).unwrap();
        persona_file.sync_all().unwrap();
    }

    // ---- Soul: the elaboration runner, which nothing drove -------------

    /// A scripted provider for the authoring lane. It records the exact
    /// prepared invocations it was asked to run, so the repaired round's prompt
    /// can be read back out of the wire rather than out of the checkpoint.
    struct ElaborationScript {
        outputs: Mutex<Vec<Result<InferenceOutput, InferenceFault>>>,
        seen: Mutex<Vec<PreparedInference>>,
    }

    #[async_trait]
    impl InferencePort for ElaborationScript {
        fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, request)
        }

        async fn infer(
            &self,
            request: PreparedInference,
        ) -> Result<InferenceOutput, InferenceFault> {
            self.seen.lock().unwrap().push(request);
            let mut outputs = self.outputs.lock().unwrap();
            assert!(!outputs.is_empty(), "the script ran out of rounds");
            outputs.remove(0)
        }
    }

    fn tool_round(
        calls: Vec<(&str, Value)>,
        receipt: &str,
    ) -> Result<InferenceOutput, InferenceFault> {
        output(
            calls
                .into_iter()
                .enumerate()
                .map(|(index, (name, arguments))| InferenceEvent::ToolCall {
                    call_id: format!("call-{index}"),
                    name: name.to_owned(),
                    arguments: arguments.to_string(),
                })
                .collect(),
            receipt,
        )
    }

    /// An Active world with one dead end: a road nothing has grown into, one
    /// route away from an inhabited commons.
    async fn elaboration_mailbox() -> (
        tempfile::TempDir,
        WorldMailbox,
        tokio::task::JoinHandle<()>,
        EntityId,
        EntityId,
    ) {
        let (directory, mailbox, task, commons, roads) =
            dead_end_mailbox(crate::tests::stock_weights(), &["The Unwalked Road"]).await;
        (directory, mailbox, task, commons, roads[0])
    }

    /// An Active world under the given lens weights, with one dead end per
    /// label: each a place inside an inhabited commons, reached by its own
    /// route and holding nothing. The roads come back in label order. No
    /// jurisdiction root is declared, so a sweep reaches only the uncovered
    /// residual; tests of one session's step use `step_in` on the commons.
    async fn dead_end_mailbox(
        lens_weights: LensWeights,
        dead_ends: &[&str],
    ) -> (
        tempfile::TempDir,
        WorldMailbox,
        tokio::task::JoinHandle<()>,
        EntityId,
        Vec<EntityId>,
    ) {
        dead_end_world(lens_weights, dead_ends, Roots::None, 0).await
    }

    /// Where a dead-end world's jurisdiction roots are.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Roots {
        None,
        /// The commons, holding the whole target.
        Commons,
        /// The commons and a ward inside it, half each. The dead ends stand in
        /// the ward, so each boundary is covered by both roots.
        Nested,
    }

    /// The same world, with its roots declared and `persons` persons wanted.
    /// With roots, the one subject holds a goal and so qualifies: a root's
    /// deficit row exists only while its target or its qualified count is
    /// nonzero, and a sweep visits only the jurisdictions that have a row. The
    /// subject stands in the ward when there is one, so it counts toward both
    /// roots. Under `Commons` the deficit is `persons - 1`.
    async fn dead_end_world(
        lens_weights: LensWeights,
        dead_ends: &[&str],
        roots: Roots,
        persons: u32,
    ) -> (
        tempfile::TempDir,
        WorldMailbox,
        tokio::task::JoinHandle<()>,
        EntityId,
        Vec<EntityId>,
    ) {
        dead_end_world_in(WorldPhase::Active, lens_weights, dead_ends, roots, persons).await
    }

    /// The same world, left in `phase`: Draft stops before approval.
    async fn dead_end_world_in(
        phase: WorldPhase,
        lens_weights: LensWeights,
        dead_ends: &[&str],
        roots: Roots,
        persons: u32,
    ) -> (
        tempfile::TempDir,
        WorldMailbox,
        tokio::task::JoinHandle<()>,
        EntityId,
        Vec<EntityId>,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let mut declarations = vec![Declaration::Entity(EntityDeclaration {
            handle: DraftHandle::new("commons"),
            label: "The Commons".into(),
            kind: EntityKind::Place,
            container: None,
            scale: None,
        })];
        let road_container = if roots == Roots::Nested {
            declarations.push(Declaration::Entity(EntityDeclaration {
                handle: DraftHandle::new("ward"),
                label: "The Ward".into(),
                kind: EntityKind::Place,
                container: Some(Ref::Draft(DraftHandle::new("commons"))),
                scale: None,
            }));
            "ward"
        } else {
            "commons"
        };
        for (index, label) in dead_ends.iter().enumerate() {
            // The first dead end keeps the single-road fixture's own handles
            // and route label.
            let suffix = if index == 0 { String::new() } else { format!("_{index}") };
            let road = DraftHandle::new(&format!("road{suffix}"));
            declarations.push(Declaration::Entity(EntityDeclaration {
                handle: road.clone(),
                label: (*label).into(),
                kind: EntityKind::Place,
                container: Some(Ref::Draft(DraftHandle::new(road_container))),
                scale: None,
            }));
            declarations.push(Declaration::Route(crate::RouteDeclaration {
                handle: DraftHandle::new(&format!("lane{suffix}")),
                label: format!("The Long Lane{suffix}"),
                from: Ref::Draft(DraftHandle::new("commons")),
                to: Ref::Draft(road),
                access: crate::AccessKind::Public,
                cost: Cost(1),
            }));
        }
        declarations.push(Declaration::Subject(SubjectDeclaration {
            handle: DraftHandle::new("subject"),
            label: "Subject".into(),
            kind: SubjectKind::Person,
            controller: NewController::NarrativePersona,
            affordances: kernel_speak_grant(),
            position: Some(Ref::Draft(DraftHandle::new(road_container))),
            import_key: None,
        }));
        let operations = if roots == Roots::None {
            Vec::new()
        } else {
            vec![crate::patch::ComponentOp::CreateCommitment {
                subject: Ref::Draft(DraftHandle::new("subject")),
                counterparty: None,
                kind: CommitmentKind::Goal,
                due: crate::FictionalMinutes(600),
                period: None,
                checks: Vec::new(),
                statement: Statement::new("Keep the commons lamps lit.").unwrap(),
            }]
        };
        let creation = mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights,
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Elaboration Fixture".into(),
                    brief: String::new(),
                    patch: WorldPatch {
                        declarations,
                        operations,
                        evidence: Vec::new(),
                    },
                    scale_intent: match roots {
                        Roots::None => WorldScaleIntentRef::default(),
                        Roots::Commons => WorldScaleIntentRef {
                            targets: BTreeMap::from([(SubjectKind::Person, persons)]),
                            jurisdictions: BTreeMap::from([(DraftHandle::new("commons"), 1000)]),
                        },
                        Roots::Nested => WorldScaleIntentRef {
                            targets: BTreeMap::from([(SubjectKind::Person, persons)]),
                            jurisdictions: BTreeMap::from([
                                (DraftHandle::new("commons"), 500),
                                (DraftHandle::new("ward"), 500),
                            ]),
                        },
                    },
                    grammar: None,
                    era: None,
                    detail_profile: None,
                },
                &authenticated,
            )
            .await
            .unwrap();
        let mut snapshot = mailbox.snapshot().await.unwrap();
        let lifecycle = if phase == WorldPhase::Active {
            vec![CommandBody::ApproveDraft, CommandBody::ActivateWorld]
        } else {
            Vec::new()
        };
        for body in lifecycle {
            mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: creation.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, phase);
        let place = |label: &str| {
            snapshot
                .places
                .iter()
                .find(|entry| entry.label == label)
                .expect("the declared place")
                .id
        };
        let commons = place("The Commons");
        let roads = dead_ends.iter().map(|label| place(label)).collect();
        assert_eq!(
            snapshot.boundaries.len(),
            dead_ends.len(),
            "one boundary per dead end, and no other"
        );
        (directory, mailbox, task, commons, roads)
    }

    /// Spec test 20, which the pass wired and did not write. Round one submits a
    /// draft the kernel refuses; the complete mismatch set is persisted against
    /// the same command id; a **fresh** runner over the same store resumes,
    /// renders those mismatches into the round-two prompt, and the repaired
    /// draft commits under the same identity.
    #[tokio::test]
    async fn soul_an_elaboration_session_resumes_and_repairs_from_its_mismatch_set() {
        let (_directory, mailbox, task, commons, road) = elaboration_mailbox().await;
        let jurisdiction = JurisdictionKey::PlaceSubtree(commons);
        let road_id = serde_json::to_value(road).unwrap();
        let store = Arc::new(RecordingWorkStore {
            persisted: Arc::new(AtomicBool::new(false)),
            work: Mutex::new(BTreeMap::new()),
        });
        let script = Arc::new(ElaborationScript {
            outputs: Mutex::new(vec![
                // Round one: a shed whose container is a handle nothing
                // declares, then a submit.
                tool_round(
                    vec![
                        (
                            "declare_place",
                            json!({
                                "handle": "shed",
                                "label": "The Roadside Shed",
                                "container": {"ref": "draft", "value": "nowhere"},
                            }),
                        ),
                        ("submit", json!({})),
                    ],
                    "elaboration-round-zero",
                ),
                // Round two: the same shed, repaired onto the answered place.
                tool_round(
                    vec![
                        (
                            "declare_place",
                            json!({
                                "handle": "shed",
                                "label": "The Roadside Shed",
                                "container": {"ref": "existing", "value": road_id},
                            }),
                        ),
                        ("submit", json!({})),
                    ],
                    "elaboration-round-one",
                ),
            ]),
            seen: Mutex::new(Vec::new()),
        });

        let first = ElaborationRunner::new(
            ElaborationPort::new(mailbox.clone()),
            script.clone(),
            Arc::new(NullEvidenceSource),
            store.clone(),
            models().elaborator,
        );
        let outcome = first.step_in(jurisdiction).await.unwrap();
        assert_eq!(
            outcome,
            Some(crate::elaboration::ElaborationOutcome::Rejected)
        );
        drop(first);

        // The kernel's complete set is what the checkpoint carries, under the
        // same command id, and it is not empty.
        // The refusal keeps the round that earned it and follows it as the
        // next user turn, so the sites it names are calls the model can see.
        let (command_id, mismatches, resumed_input) = {
            let stored = store.work.lock().unwrap();
            assert_eq!(stored.len(), 1, "one session, one row");
            let ControllerWork::Elaboration(ElaborationCheckpoint::ElaboratorInFlight {
                command_id,
                refusals,
                completed,
                invocation,
                ..
            }) = stored.values().next().unwrap().clone()
            else {
                panic!("the rejection did not reopen the session for repair");
            };
            assert_eq!(completed.len(), 1, "the refused round was not kept");
            assert_eq!(refusals.len(), 1, "one refusal reopens the session");
            assert_eq!(refusals[0].after_round, 1);
            assert!(!refusals[0].mismatches.is_empty(), "the repair set is empty");
            (
                command_id,
                refusals[0].mismatches.clone(),
                serde_json::to_string(&invocation.invocation.request.input).unwrap(),
            )
        };
        assert!(
            resumed_input.contains("The world refused the patch you submitted"),
            "{resumed_input}"
        );
        for mismatch in &mismatches {
            let rendered = serde_json::to_string(&serde_json::to_string(mismatch).unwrap()).unwrap();
            let rendered = rendered.trim_matches('"');
            assert!(
                resumed_input.contains(rendered),
                "the round-two conversation dropped {rendered}"
            );
        }

        // A fresh runner over the same store, holding nothing from the first.
        let second = ElaborationRunner::new(
            ElaborationPort::new(mailbox.clone()),
            script.clone(),
            Arc::new(NullEvidenceSource),
            store.clone(),
            models().elaborator,
        );
        let outcome = second.step_in(jurisdiction).await.unwrap();
        assert_eq!(
            outcome,
            Some(crate::elaboration::ElaborationOutcome::Committed)
        );

        // One identity across the whole session, and the answered boundary is
        // no longer derived because the commit made the predicate stop holding.
        {
            let stored = store.work.lock().unwrap();
            assert_eq!(stored.len(), 1);
            assert_eq!(stored.values().next().unwrap().command_id(), command_id);
        }
        let snapshot = mailbox.snapshot().await.unwrap();
        assert!(snapshot.boundaries.is_empty(), "the boundary survived");
        assert!(
            snapshot
                .places
                .iter()
                .any(|place| place.label == "The Roadside Shed")
        );

        // The wire agrees with the checkpoint: the second invocation carried
        // the refused round and the refusal turn after it.
        let seen = script.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "two rounds, two invocations");
        let second_wire = serde_json::to_string(&seen[1]).unwrap();
        assert!(second_wire.contains("The world refused the patch you submitted"));
        assert!(second_wire.contains("The Roadside Shed"), "the refused round left the wire");

        drop(second);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Round one declares a shed inside a handle nothing declares and submits,
    /// which the kernel refuses; round two declares the same shed on the road
    /// and submits, which commits.
    fn shed_script(road: EntityId) -> Arc<ElaborationScript> {
        let road_id = serde_json::to_value(road).unwrap();
        let shed = |container: Value| {
            vec![
                (
                    "declare_place",
                    json!({
                        "handle": "shed",
                        "label": "The Roadside Shed",
                        "container": container,
                    }),
                ),
                ("submit", json!({})),
            ]
        };
        Arc::new(ElaborationScript {
            outputs: Mutex::new(vec![
                tool_round(
                    shed(json!({"ref": "draft", "value": "nowhere"})),
                    "elaboration-round-zero",
                ),
                tool_round(
                    shed(json!({"ref": "existing", "value": road_id})),
                    "elaboration-round-one",
                ),
            ]),
            seen: Mutex::new(Vec::new()),
        })
    }

    /// A model that has nothing to add, for as many rounds as a session has.
    fn idle_script() -> Arc<ElaborationScript> {
        Arc::new(ElaborationScript {
            outputs: Mutex::new(
                (0..crate::elaboration::ELABORATION_ROUND_BUDGET)
                    .map(|round| {
                        output(
                            vec![InferenceEvent::Text("nothing to add".into())],
                            &format!("idle-{round}"),
                        )
                    })
                    .collect(),
            ),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn elaboration_runner(
        mailbox: &WorldMailbox,
        script: Arc<ElaborationScript>,
        store: Arc<dyn ControllerWorkStore>,
    ) -> ElaborationRunner {
        ElaborationRunner::new(
            ElaborationPort::new(mailbox.clone()),
            script,
            Arc::new(NullEvidenceSource),
            store,
            models().elaborator,
        )
    }

    /// The session a checkpoint carries, whatever its stage.
    fn recorded_session(work: &ControllerWork) -> ElaboratorSession {
        let ControllerWork::Elaboration(
            ElaborationCheckpoint::ElaboratorInFlight { session, .. }
            | ElaborationCheckpoint::ReadyToSubmit { session, .. }
            | ElaborationCheckpoint::NoPatch { session, .. },
        ) = work
        else {
            panic!("not an elaboration checkpoint: {work:?}");
        };
        session.clone()
    }

    /// Every stock lens named, the given one at one and the rest at zero.
    fn only(lens: Lens) -> LensWeights {
        LensWeights::new(
            Lens::ALL
                .into_iter()
                .map(|each| (each, u32::from(each == lens)))
                .collect(),
        )
    }

    fn owner_command(snapshot: &WorldSnapshot, body: CommandBody) -> CommandEnvelope {
        CommandEnvelope {
            id: CommandId::new(),
            world_id: snapshot.world_id,
            expected_revision: snapshot.revision,
            caller: CallerId::Principal(PrincipalId::new("owner")),
            body,
        }
    }

    fn owner_caller() -> AuthenticatedCaller {
        AuthenticatedCaller::fixture(CallerId::Principal(PrincipalId::new("owner")))
    }

    /// A real refused-and-reopened elaboration checkpoint: round one refused,
    /// its refusal recorded, the repair invocation prepared. Taken from a run,
    /// not assembled by hand.
    async fn refused_checkpoint() -> ElaborationCheckpoint {
        let (_directory, mailbox, task, commons, road) = elaboration_mailbox().await;
        let store = fresh_store();
        let runner = elaboration_runner(&mailbox, shed_script(road), store.clone());
        assert_eq!(
            runner
                .step_in(JurisdictionKey::PlaceSubtree(commons))
                .await
                .unwrap(),
            Some(crate::elaboration::ElaborationOutcome::Rejected)
        );
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
        let stored = store.work.lock().unwrap();
        let ControllerWork::Elaboration(
            checkpoint @ ElaborationCheckpoint::ElaboratorInFlight { .. },
        ) = stored.values().next().unwrap().clone()
        else {
            panic!("the refusal did not reopen the session");
        };
        checkpoint
    }

    /// Pushes one raw row into a fresh store file under the given row type and
    /// schema, then opens it.
    fn open_with_raw_row(
        directory: &tempfile::TempDir,
        name: &str,
        checkpoint: &ElaborationCheckpoint,
        row_type: &str,
        schema: &str,
    ) -> Result<CultCacheControllerWorkStore, ControllerWorkStoreError> {
        let path = directory.path().join(name);
        {
            let mut store = OwnedRedbMessagePackBackingStore::new(&path).unwrap();
            store
                .push(&CultCacheEnvelope {
                    key: store_key(checkpoint.command_id()).unwrap(),
                    r#type: row_type.into(),
                    payload: rmp_serde::to_vec_named(&ControllerWork::Elaboration(
                        checkpoint.clone(),
                    ))
                    .unwrap(),
                    stored_at: Utc::now().to_rfc3339(),
                    schema_id: Some(schema.into()),
                })
                .unwrap();
        }
        CultCacheControllerWorkStore::open(&path)
    }

    /// The same in-flight checkpoint with its session's text replaced and its
    /// invocation prepared under `request_text`.
    fn with_texts(
        checkpoint: &ElaborationCheckpoint,
        stored_text: &str,
        request_text: &str,
    ) -> ElaborationCheckpoint {
        let ElaborationCheckpoint::ElaboratorInFlight {
            command_id,
            session,
            agent_prompt,
            refusals,
            completed,
            invocation,
        } = checkpoint.clone()
        else {
            panic!("not in flight");
        };
        let request = crate::elaboration::elaboration_request(
            command_id,
            completed.len(),
            &invocation.invocation.request.model,
            request_text,
            invocation.invocation.request.input.clone(),
        )
        .unwrap();
        ElaborationCheckpoint::ElaboratorInFlight {
            command_id,
            session: ElaboratorSession {
                instructions: stored_text.into(),
                ..session
            },
            agent_prompt,
            refusals,
            completed,
            invocation: PreparedInference::prepare(
                "ghostlight-controller-test",
                4_102_444_800_000,
                request,
            )
            .unwrap(),
        }
    }

    /// Probe 3's boundary half, kept. A refused boundary session is persisted;
    /// an unrelated commit moves the world's last commit digest; a fresh runner
    /// over the reopened store resumes the same row, repairs from the refusal it
    /// earned, and commits under the same command id. The world moving is not
    /// the answer moving, so the row is adopted rather than reported
    /// `Superseded`.
    #[tokio::test]
    async fn a_boundary_session_resumes_after_an_unrelated_commit() {
        let (directory, mailbox, task, commons, road) = elaboration_mailbox().await;
        let jurisdiction = JurisdictionKey::PlaceSubtree(commons);
        let path = directory.path().join("controller-work.cc");
        let script = shed_script(road);

        let store = Arc::new(CultCacheControllerWorkStore::open(&path).unwrap());
        let first = elaboration_runner(&mailbox, script.clone(), store.clone());
        assert_eq!(
            first.step_in(jurisdiction).await.unwrap(),
            Some(crate::elaboration::ElaborationOutcome::Rejected)
        );
        drop(first);
        drop(store);
        let before = mailbox.snapshot().await.unwrap().last_commit_digest;
        mailbox
            .submit_clock(CommandId::new(), TickMinutes::new(60).unwrap())
            .await
            .unwrap();
        assert_ne!(
            mailbox.snapshot().await.unwrap().last_commit_digest,
            before,
            "the unrelated commit did not move the ancestry"
        );

        let store = Arc::new(CultCacheControllerWorkStore::open(&path).unwrap());
        let (command_id, recorded) = {
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 1);
            let (id, work) = journal.work.iter().next().unwrap();
            (*id, recorded_session(work))
        };
        assert_eq!(Some(recorded.ancestry.clone()), before);
        let second = elaboration_runner(&mailbox, script.clone(), store.clone());
        assert_eq!(
            second.step_in(jurisdiction).await.unwrap(),
            Some(crate::elaboration::ElaborationOutcome::Committed),
            "the world moving superseded the boundary's session"
        );
        {
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 1, "the resume opened a second row");
            let work = journal.work.get(&command_id).expect("the same command id");
            assert_eq!(recorded_session(work), recorded, "the resume rewrote the session");
        }
        let seen = script.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "the resume repeated or skipped an inference");
        let second_wire = serde_json::to_string(&seen[1].invocation.request.input).unwrap();
        assert!(
            second_wire.contains("The world refused the patch you submitted"),
            "the resumed round lost the refusal it earned"
        );
        assert!(mailbox.snapshot().await.unwrap().boundaries.is_empty());

        drop(seen);
        drop(second);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Adoption reads the row only when the row answers this answer. A store
    /// row found under this world's derived id, but whose session names another
    /// world, or another jurisdiction of this world, is not adopted: the step is
    /// `Superseded`, no inference runs, and the row is left as it was. The rows
    /// are a real refused session with one identity field moved to another real
    /// value.
    #[tokio::test]
    async fn a_row_for_the_same_answer_under_another_world_or_jurisdiction_is_not_adopted() {
        let (_other_directory, other_mailbox, other_task, _, _) = elaboration_mailbox().await;
        let other_world = other_mailbox.snapshot().await.unwrap().world_id;
        drop(other_mailbox);
        other_task.await.unwrap();

        let (_directory, mailbox, task, commons, road) = elaboration_mailbox().await;
        let jurisdiction = JurisdictionKey::PlaceSubtree(commons);
        let store = fresh_store();
        let script = shed_script(road);
        let first = elaboration_runner(&mailbox, script.clone(), store.clone());
        assert_eq!(
            first.step_in(jurisdiction).await.unwrap(),
            Some(crate::elaboration::ElaborationOutcome::Rejected)
        );
        drop(first);
        let (command_id, row) = {
            let stored = store.work.lock().unwrap();
            let (id, work) = stored.iter().next().unwrap();
            (*id, work.clone())
        };
        let moved = |change: &dyn Fn(&mut ElaboratorSession)| {
            let ControllerWork::Elaboration(ElaborationCheckpoint::ElaboratorInFlight {
                command_id,
                mut session,
                agent_prompt,
                refusals,
                completed,
                invocation,
            }) = row.clone()
            else {
                panic!("the refusal did not reopen the session");
            };
            change(&mut session);
            ControllerWork::Elaboration(ElaborationCheckpoint::ElaboratorInFlight {
                command_id,
                session,
                agent_prompt,
                refusals,
                completed,
                invocation,
            })
        };
        for (what, forged) in [
            ("world", moved(&|session| session.world_id = other_world)),
            (
                "jurisdiction",
                moved(&|session| session.jurisdiction = JurisdictionKey::PlaceSubtree(road)),
            ),
        ] {
            store.work.lock().unwrap().insert(command_id, forged.clone());
            let runner = elaboration_runner(&mailbox, script.clone(), store.clone());
            assert_eq!(
                runner.step_in(jurisdiction).await.unwrap(),
                Some(crate::elaboration::ElaborationOutcome::Superseded),
                "a row under another {what} was adopted"
            );
            drop(runner);
            assert_eq!(script.seen.lock().unwrap().len(), 1, "{what}: an inference ran");
            assert_eq!(store.work.lock().unwrap().get(&command_id), Some(&forged));
        }

        // The row as the session wrote it is adopted and repaired.
        store.work.lock().unwrap().insert(command_id, row);
        let runner = elaboration_runner(&mailbox, script.clone(), store.clone());
        assert_eq!(
            runner.step_in(jurisdiction).await.unwrap(),
            Some(crate::elaboration::ElaborationOutcome::Committed)
        );
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A session records the lens it drew and keeps it. The world draws only
    /// Patina; round one is refused and persisted; the owner then moves every
    /// weight to Numen, which is also a commit, so the ancestry moves too; the
    /// store is reopened and a fresh runner resumes the same row and commits
    /// under the same command id, with the lens, text and ancestry the row
    /// recorded, and the repair invocation still carries Patina's text and the
    /// refusal. The world's second dead end then starts a new session, which
    /// draws from the weights as they now are.
    #[tokio::test]
    async fn a_resumed_session_keeps_its_recorded_lens_when_the_weights_change() {
        let (directory, mailbox, task, commons, roads) = dead_end_mailbox(
            only(Lens::Patina),
            &["The Unwalked Road", "The Far Road"],
        )
        .await;
        let jurisdiction = JurisdictionKey::PlaceSubtree(commons);
        let path = directory.path().join("controller-work.cc");
        let snapshot = mailbox.snapshot().await.unwrap();
        let answered = match snapshot.boundaries.first() {
            Some(CausalBoundary::UnelaboratedDestination { place, .. }) => *place,
            other => panic!("the first boundary is not a dead end: {other:?}"),
        };
        assert!(roads.contains(&answered));
        let script = shed_script(answered);

        let store = Arc::new(CultCacheControllerWorkStore::open(&path).unwrap());
        let first = elaboration_runner(&mailbox, script.clone(), store.clone());
        assert_eq!(
            first.step_in(jurisdiction).await.unwrap(),
            Some(crate::elaboration::ElaborationOutcome::Rejected)
        );
        drop(first);
        let (command_id, recorded) = {
            let journal = store.journal.lock().unwrap();
            let (id, work) = journal.work.iter().next().unwrap();
            (*id, recorded_session(work))
        };
        assert_eq!(recorded.lens, Lens::Patina);
        assert_eq!(recorded.instructions, Lens::Patina.instructions());
        drop(store);

        let before = mailbox.snapshot().await.unwrap();
        mailbox
            .submit_fixture(
                owner_command(
                    &before,
                    CommandBody::SetLensWeights {
                        weights: only(Lens::Numen),
                    },
                ),
                &owner_caller(),
            )
            .await
            .unwrap();
        let after = mailbox.snapshot().await.unwrap();
        assert_eq!(after.lens_weights, only(Lens::Numen));
        assert_ne!(after.last_commit_digest, before.last_commit_digest);

        let store = Arc::new(CultCacheControllerWorkStore::open(&path).unwrap());
        let second = elaboration_runner(&mailbox, script.clone(), store.clone());
        assert_eq!(
            second.step_in(jurisdiction).await.unwrap(),
            Some(crate::elaboration::ElaborationOutcome::Committed)
        );
        drop(second);
        {
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 1, "the resume opened a second row");
            let work = journal.work.get(&command_id).expect("the same command id");
            let resumed = recorded_session(work);
            assert_eq!(resumed.lens, Lens::Patina, "the resume redrew the lens");
            assert_eq!(resumed.instructions, Lens::Patina.instructions());
            assert_eq!(resumed, recorded);
        }
        {
            let seen = script.seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            for invocation in seen.iter() {
                assert_eq!(
                    invocation.invocation.request.instructions,
                    Lens::Patina.instructions()
                );
            }
            let repair = serde_json::to_string(&seen[1].invocation.request.input).unwrap();
            assert!(repair.contains("The world refused the patch you submitted"));
        }

        // The remaining dead end is a different answer and a new session.
        let remaining = mailbox.snapshot().await.unwrap();
        assert_eq!(remaining.boundaries.len(), 1, "the answered dead end survived");
        let idle = idle_script();
        let third = elaboration_runner(&mailbox, idle.clone(), store.clone());
        third.step_in(jurisdiction).await.unwrap();
        drop(third);
        {
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 2);
            let (_, work) = journal
                .work
                .iter()
                .find(|(id, _)| **id != command_id)
                .unwrap();
            let fresh = recorded_session(work);
            assert_eq!(fresh.lens, Lens::Numen);
            assert_eq!(fresh.instructions, Lens::Numen.instructions());
        }
        assert_eq!(
            idle.seen.lock().unwrap()[0].invocation.request.instructions,
            Lens::Numen.instructions()
        );

        drop(store);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The call site draws from the session's own command id. Under the stock
    /// weights, where every lens can be drawn, each of several fresh worlds runs
    /// one refused round; the lens its row records is the draw over that world
    /// and the id the row is keyed by, and its text is that lens's. The premise
    /// is asserted: in every world some other id draws another lens, so a call
    /// site that drew from an unrelated id would record a different lens in
    /// most worlds and this test would see it (an unrelated random id agrees
    /// with the session's in all eight worlds about once in 8^8 runs).
    #[tokio::test]
    async fn a_fresh_session_draws_its_lens_from_its_own_command_id() {
        for _ in 0..8 {
            let (_directory, mailbox, task, commons, road) = elaboration_mailbox().await;
            let snapshot = mailbox.snapshot().await.unwrap();
            assert!(
                Lens::ALL
                    .into_iter()
                    .all(|lens| snapshot.lens_weights.get(lens) > 0),
                "the fixture's weights force the draw"
            );
            let store = fresh_store();
            let runner = elaboration_runner(&mailbox, shed_script(road), store.clone());
            assert_eq!(
                runner
                    .step_in(JurisdictionKey::PlaceSubtree(commons))
                    .await
                    .unwrap(),
                Some(crate::elaboration::ElaborationOutcome::Rejected)
            );
            drop(runner);
            let (command_id, recorded) = {
                let stored = store.work.lock().unwrap();
                assert_eq!(stored.len(), 1);
                let (id, work) = stored.iter().next().unwrap();
                (*id, recorded_session(work))
            };
            let expected =
                crate::lens::draw(&snapshot.lens_weights, snapshot.world_id, command_id).unwrap();
            assert!(
                (0..64u64).any(|index| {
                    let other =
                        CommandId::parse_uuid(&format!("00000000-0000-4000-8000-{index:012x}"))
                            .unwrap();
                    other != command_id
                        && crate::lens::draw(&snapshot.lens_weights, snapshot.world_id, other)
                            .unwrap()
                            != expected
                }),
                "no other id draws another lens in this world"
            );
            assert_eq!(recorded.lens, expected, "the session drew from another id");
            assert_eq!(recorded.instructions, expected.instructions());
            drop(mailbox);
            task.await.unwrap();
        }
    }

    /// Row to row, a session is whole: from a persisted in-flight checkpoint,
    /// a next checkpoint that differs only in the lens (always another lens
    /// than the recorded one), only in the text (with
    /// its invocation prepared under that text, so integrity passes and the
    /// refusal is progression's), or only in the ancestry is refused by the
    /// real store as an illegal transition. The unchanged checkpoint is
    /// accepted as already present, so the refusals are not an inert harness.
    #[tokio::test]
    async fn a_checkpoint_that_changes_the_lens_or_its_text_is_an_illegal_transition() {
        let checkpoint = refused_checkpoint().await;
        let directory = tempfile::tempdir().unwrap();
        let store = CultCacheControllerWorkStore::open(directory.path().join("work.cc")).unwrap();
        let ElaborationCheckpoint::ElaboratorInFlight {
            command_id,
            session,
            agent_prompt,
            invocation,
            ..
        } = checkpoint.clone()
        else {
            unreachable!();
        };
        // The row enters the store through its initial stage, as a session's
        // does: no rounds, and the round-zero invocation over the prompt alone.
        let request = crate::elaboration::elaboration_request(
            command_id,
            0,
            &invocation.invocation.request.model,
            &session.instructions,
            vec![InputItem::UserText {
                text: agent_prompt.clone(),
            }],
        )
        .unwrap();
        let initial = ElaborationCheckpoint::ElaboratorInFlight {
            command_id,
            session,
            agent_prompt,
            refusals: Vec::new(),
            completed: Vec::new(),
            invocation: PreparedInference::prepare(
                "ghostlight-controller-test",
                4_102_444_800_000,
                request,
            )
            .unwrap(),
        };
        assert!(initial.integrity_is_valid());
        for work in [&initial, &checkpoint] {
            store
                .persist(&ControllerWork::Elaboration(work.clone()))
                .await
                .expect("the session's own rows progress");
        }
        assert_eq!(
            store
                .persist(&ControllerWork::Elaboration(checkpoint.clone()))
                .await
                .unwrap(),
            ControllerWorkWrite::AlreadyPresent
        );

        let rewrite = |change: &dyn Fn(&mut ElaboratorSession)| {
            let ElaborationCheckpoint::ElaboratorInFlight {
                command_id,
                mut session,
                agent_prompt,
                refusals,
                completed,
                invocation,
            } = checkpoint.clone()
            else {
                unreachable!();
            };
            change(&mut session);
            ElaborationCheckpoint::ElaboratorInFlight {
                command_id,
                session,
                agent_prompt,
                refusals,
                completed,
                invocation,
            }
        };
        // Another lens than the one the fixture drew, whichever that was: the
        // fixture draws under uniform weights, so no fixed lens is safe.
        let lens = rewrite(&|session| {
            session.lens = if session.lens == Lens::Numen {
                Lens::Patina
            } else {
                Lens::Numen
            }
        });
        let text = with_texts(
            &checkpoint,
            "text a later build wrote",
            "text a later build wrote",
        );
        let ancestry = rewrite(&|session| session.ancestry = "sha256:a later commit".into());
        for (what, next) in [("lens", lens), ("text", text), ("ancestry", ancestry)] {
            assert!(next.integrity_is_valid(), "the {what} rewrite fails integrity");
            assert_ne!(next, checkpoint);
            let result = store.persist(&ControllerWork::Elaboration(next)).await;
            let Err(ControllerWorkStoreError::Fault { detail }) = &result else {
                panic!("a checkpoint that changed the {what} was accepted: {result:?}");
            };
            assert!(
                detail.contains("attempted an illegal checkpoint transition"),
                "{what}: {detail}"
            );
        }
        let journal = store.journal.lock().unwrap();
        assert_eq!(
            journal.work.get(&command_id),
            Some(&ControllerWork::Elaboration(checkpoint))
        );
    }

    /// Integrity binds the stored invocation to the stored text. A row whose
    /// session says one text and whose invocation was prepared under another
    /// fails its checkpoint binding at open. A row whose two texts agree on a
    /// string no current lens authors opens: that is the trade ruling L1-Q7 (a)
    /// makes, stated as a test, so a lens-text edit strands no store.
    #[tokio::test]
    async fn a_row_whose_text_and_invocation_disagree_is_refused_at_open() {
        let checkpoint = refused_checkpoint().await;
        let directory = tempfile::tempdir().unwrap();

        let disagree = with_texts(&checkpoint, "STORED TEXT A", "REQUEST TEXT B");
        let Err(ControllerWorkStoreError::Fault { detail }) = open_with_raw_row(
            &directory,
            "disagree.cc",
            &disagree,
            CONTROLLER_WORK_ROW,
            CONTROLLER_WORK_SCHEMA,
        ) else {
            panic!("a row whose text and invocation disagree opened");
        };
        assert!(detail.contains("failed its checkpoint binding"), "{detail}");

        let agree = with_texts(&checkpoint, "STORED TEXT A", "STORED TEXT A");
        assert!(
            Lens::ALL
                .into_iter()
                .all(|lens| lens.instructions() != "STORED TEXT A")
        );
        let store = open_with_raw_row(
            &directory,
            "agree.cc",
            &agree,
            CONTROLLER_WORK_ROW,
            CONTROLLER_WORK_SCHEMA,
        )
        .expect("a row whose texts agree opens whatever the code now authors");
        assert_eq!(
            store.lookup(agree.command_id()).await.unwrap(),
            ControllerWorkLookup::Confirmed(ControllerWork::Elaboration(agree))
        );
    }

    /// A session resumes with the text it stored, not the text its lens authors
    /// now (ruling L1-Q7 (a)): a lens-text edit in code neither breaks nor alters
    /// an in-flight session. A real refused row is rewritten as a later build
    /// would find it, its stored text no longer the recorded lens's current text
    /// and its invocation prepared under the stored text; the store is reopened
    /// and a fresh runner resumes it. Every inference after the resume carries
    /// the stored text, and the session commits under the same command id with
    /// that text still recorded. This pins resume only; nothing here ties the
    /// stored text to the recorded lens.
    #[tokio::test]
    async fn a_resumed_session_keeps_its_stored_text_when_the_lens_text_changes() {
        const STORED: &str = "STORED TEXT an earlier build authored";
        let (directory, mailbox, task, commons, road) = elaboration_mailbox().await;
        let jurisdiction = JurisdictionKey::PlaceSubtree(commons);
        let script = shed_script(road);
        let recording = fresh_store();
        let first = elaboration_runner(&mailbox, script.clone(), recording.clone());
        assert_eq!(
            first.step_in(jurisdiction).await.unwrap(),
            Some(crate::elaboration::ElaborationOutcome::Rejected)
        );
        drop(first);
        let refused = {
            let stored = recording.work.lock().unwrap();
            let ControllerWork::Elaboration(
                checkpoint @ ElaborationCheckpoint::ElaboratorInFlight { .. },
            ) = stored.values().next().unwrap().clone()
            else {
                panic!("the refusal did not reopen the session");
            };
            checkpoint
        };
        let lens = recorded_session(&ControllerWork::Elaboration(refused.clone())).lens;
        assert_ne!(lens.instructions(), STORED);
        let earlier = with_texts(&refused, STORED, STORED);
        assert!(earlier.integrity_is_valid());
        let command_id = earlier.command_id();

        let store = Arc::new(
            open_with_raw_row(
                &directory,
                "controller-work.cc",
                &earlier,
                CONTROLLER_WORK_ROW,
                CONTROLLER_WORK_SCHEMA,
            )
            .expect("the earlier build's row opens"),
        );
        let resumed_from = script.seen.lock().unwrap().len();
        let second = elaboration_runner(&mailbox, script.clone(), store.clone());
        assert_eq!(
            second.step_in(jurisdiction).await.unwrap(),
            Some(crate::elaboration::ElaborationOutcome::Committed)
        );
        drop(second);
        {
            let seen = script.seen.lock().unwrap();
            assert!(seen.len() > resumed_from, "the resume ran no inference");
            for invocation in &seen[resumed_from..] {
                assert_eq!(
                    invocation.invocation.request.instructions, STORED,
                    "the resume rebuilt the text from the lens"
                );
            }
        }
        {
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 1, "the resume opened a second row");
            let work = journal.work.get(&command_id).expect("the same command id");
            let session = recorded_session(work);
            assert_eq!(session.lens, lens);
            assert_eq!(session.instructions, STORED);
        }
        assert!(mailbox.snapshot().await.unwrap().boundaries.is_empty());

        drop(store);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A real lensed in-flight payload under the previous row version is
    /// refused at open and not migrated; the same payload under the current
    /// version opens, so the refusal is the version's.
    #[tokio::test]
    async fn a_controller_work_row_from_v18_is_refused_at_open() {
        let checkpoint = refused_checkpoint().await;
        let directory = tempfile::tempdir().unwrap();
        let Err(error) = open_with_raw_row(
            &directory,
            "v18.cc",
            &checkpoint,
            "controller_work.v18",
            "ghostlight.controller_work.v18",
        ) else {
            panic!("a v18 row was accepted by the {CONTROLLER_WORK_ROW} store");
        };
        assert!(matches!(error, ControllerWorkStoreError::Fault { .. }));
        open_with_raw_row(
            &directory,
            "current.cc",
            &checkpoint,
            CONTROLLER_WORK_ROW,
            CONTROLLER_WORK_SCHEMA,
        )
        .expect("the same payload under the current version opens");
    }

    /// The kernel's refusal of round one's patch, captured before L1 (Cut 0,
    /// `base-mismatches.json`).
    const BASE_MISMATCHES: &str = r#"[{"mismatch":"unresolved_draft","site":{"site":"declaration","at":"shed"},"referent":"nowhere","expected":{"namespace":"entity","kind":"place"}}]"#;

    /// A lens never gates admission. For each stock lens, a world that draws
    /// only that lens runs the same two rounds: round one is refused with the
    /// mismatch set captured before lenses existed, and round two commits. The
    /// eight prompts are byte-equal, because the prompt carries no lens text;
    /// the eight instructions are each lens's own and share the one sentence
    /// before the lens clause.
    #[tokio::test]
    async fn soul_the_same_patch_admits_the_same_under_every_lens() {
        let mut prompts = BTreeSet::new();
        let mut texts = BTreeSet::new();
        for lens in Lens::ALL {
            let (_directory, mailbox, task, commons, roads) =
                dead_end_mailbox(only(lens), &["The Unwalked Road"]).await;
            let jurisdiction = JurisdictionKey::PlaceSubtree(commons);
            let store = fresh_store();
            let script = shed_script(roads[0]);
            let first = elaboration_runner(&mailbox, script.clone(), store.clone());
            assert_eq!(
                first.step_in(jurisdiction).await.unwrap(),
                Some(crate::elaboration::ElaborationOutcome::Rejected),
                "{lens:?}"
            );
            drop(first);
            {
                let stored = store.work.lock().unwrap();
                let ControllerWork::Elaboration(ElaborationCheckpoint::ElaboratorInFlight {
                    session,
                    agent_prompt,
                    refusals,
                    ..
                }) = stored.values().next().unwrap()
                else {
                    panic!("{lens:?}: the refusal did not reopen the session");
                };
                assert_eq!(
                    serde_json::to_string(&refusals[0].mismatches).unwrap(),
                    BASE_MISMATCHES,
                    "{lens:?} changed what the kernel refused"
                );
                assert_eq!(session.lens, lens);
                assert_eq!(session.instructions, lens.instructions());
                // The world structure prints this world's ids and their order,
                // which differ between the eight worlds; the rest must not.
                let before = agent_prompt.split("Standing structure").next().unwrap();
                let after = agent_prompt.rsplit("Tools:").next().unwrap();
                prompts.insert(format!("{before}{after}"));
                texts.insert(session.instructions.clone());
            }
            let second = elaboration_runner(&mailbox, script.clone(), store.clone());
            assert_eq!(
                second.step_in(jurisdiction).await.unwrap(),
                Some(crate::elaboration::ElaborationOutcome::Committed),
                "{lens:?} changed what the kernel admits"
            );
            drop(second);
            assert!(mailbox.snapshot().await.unwrap().boundaries.is_empty());
            drop(mailbox);
            task.await.unwrap();
        }
        assert_eq!(prompts.len(), 1, "a lens reached the prompt");
        assert_eq!(texts.len(), 8, "two lenses share a text");
        let shared = |text: &str| text.split(" Lens: ").next().unwrap().to_owned();
        let sentences: BTreeSet<String> = texts.iter().map(|text| shared(text)).collect();
        assert_eq!(sentences.len(), 1, "the lenses differ outside their clause");
    }

    /// The catalog takes no lens, by signature: both renderings are
    /// zero-argument functions. The `Tools:` line of a lensed session's prompt
    /// is `patch_tool_signatures()` byte for byte, and the tools on its wire
    /// are `patch_tools()`.
    #[tokio::test]
    async fn the_catalog_takes_no_lens() {
        let _: fn() -> String = crate::patch::patch_tool_signatures;
        let _: fn() -> Vec<ToolDefinition> = crate::patch::patch_tools;
        let (_directory, mailbox, task, commons, _roads) =
            dead_end_mailbox(only(Lens::Numen), &["The Unwalked Road"]).await;
        let store = fresh_store();
        let idle = idle_script();
        let runner = elaboration_runner(&mailbox, idle.clone(), store.clone());
        runner
            .step_in(JurisdictionKey::PlaceSubtree(commons))
            .await
            .unwrap();
        drop(runner);
        let seen = idle.seen.lock().unwrap();
        let first = &seen[0].invocation.request;
        assert_eq!(first.instructions, Lens::Numen.instructions());
        assert_eq!(first.tools, crate::patch::patch_tools());
        let Some(InputItem::UserText { text }) = first.input.first() else {
            panic!("the first turn is not the prompt");
        };
        let tools = text
            .lines()
            .find_map(|line| line.strip_prefix("Tools: "))
            .expect("the prompt names its tools");
        assert_eq!(tools, crate::patch::patch_tool_signatures());
        drop(seen);
        drop(mailbox);
        task.await.unwrap();
    }

    // ---- Cut 4: concurrent sessions over a claim set ------------------------

    /// A port for sweep tests. `respond` decides each call's output from the
    /// call's index and the prepared request. When `gated`, every call first
    /// announces itself on `entered` and then waits inside `infer` for a permit
    /// on `release`, so a test decides when sessions leave the provider
    /// boundary. It records the most calls in flight at once, and, when given
    /// the pool, how many of its permits were free while each call was in
    /// flight.
    struct SweepPort {
        respond: Box<dyn Fn(usize, &PreparedInference) -> Result<InferenceOutput, InferenceFault> + Send + Sync>,
        gated: bool,
        entered: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
        pool: Option<Arc<tokio::sync::Semaphore>>,
        in_flight: std::sync::atomic::AtomicUsize,
        high_water: std::sync::atomic::AtomicUsize,
        free_while_inferring: Mutex<Vec<usize>>,
        seen: Mutex<Vec<PreparedInference>>,
    }

    impl SweepPort {
        fn new(
            respond: impl Fn(usize, &PreparedInference) -> Result<InferenceOutput, InferenceFault>
            + Send
            + Sync
            + 'static,
        ) -> Self {
            Self {
                respond: Box::new(respond),
                gated: false,
                entered: tokio::sync::Semaphore::new(0),
                release: tokio::sync::Semaphore::new(0),
                pool: None,
                in_flight: std::sync::atomic::AtomicUsize::new(0),
                high_water: std::sync::atomic::AtomicUsize::new(0),
                free_while_inferring: Mutex::new(Vec::new()),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> usize {
            self.seen.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl InferencePort for SweepPort {
        fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, request)
        }

        async fn infer(
            &self,
            request: PreparedInference,
        ) -> Result<InferenceOutput, InferenceFault> {
            let call = {
                let mut seen = self.seen.lock().unwrap();
                seen.push(request.clone());
                seen.len() - 1
            };
            let in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.high_water.fetch_max(in_flight, Ordering::SeqCst);
            if let Some(pool) = &self.pool {
                self.free_while_inferring
                    .lock()
                    .unwrap()
                    .push(pool.available_permits());
            }
            if self.gated {
                self.entered.add_permits(1);
                self.release.acquire().await.unwrap().forget();
            }
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            (self.respond)(call, &request)
        }
    }

    /// Counts the in-flight listings a runner reads and announces each one.
    struct ListingProbe {
        inner: Arc<dyn ControllerWorkStore>,
        listings: std::sync::atomic::AtomicUsize,
        listed: tokio::sync::Semaphore,
    }

    impl ListingProbe {
        fn over(inner: Arc<dyn ControllerWorkStore>) -> Arc<Self> {
            Arc::new(Self {
                inner,
                listings: std::sync::atomic::AtomicUsize::new(0),
                listed: tokio::sync::Semaphore::new(0),
            })
        }
    }

    #[async_trait]
    impl ControllerWorkStore for ListingProbe {
        async fn lookup(
            &self,
            command_id: CommandId,
        ) -> Result<ControllerWorkLookup, ControllerWorkStoreError> {
            self.inner.lookup(command_id).await
        }

        async fn persist(
            &self,
            work: &ControllerWork,
        ) -> Result<ControllerWorkWrite, ControllerWorkStoreError> {
            self.inner.persist(work).await
        }

        async fn custody_probe(&self) -> Result<ControllerWorkCustody, ControllerWorkStoreError> {
            self.inner.custody_probe().await
        }

        async fn elaboration_in_flight(
            &self,
        ) -> Result<Vec<(CommandId, ElaboratorSession)>, ControllerWorkStoreError> {
            let listed = self.inner.elaboration_in_flight().await;
            self.listings.fetch_add(1, Ordering::SeqCst);
            self.listed.add_permits(1);
            listed
        }
    }

    fn sweep_runner(
        mailbox: &WorldMailbox,
        port: Arc<dyn InferencePort>,
        store: Arc<dyn ControllerWorkStore>,
    ) -> ElaborationRunner {
        ElaborationRunner::new(
            ElaborationPort::new(mailbox.clone()),
            port,
            Arc::new(NullEvidenceSource),
            store,
            models().elaborator,
        )
    }

    fn pool(size: usize) -> Arc<tokio::sync::Semaphore> {
        Arc::new(tokio::sync::Semaphore::new(size))
    }

    /// The first user turn of a prepared request: the session's prompt.
    fn prompt_of(request: &PreparedInference) -> String {
        match request.invocation.request.input.first() {
            Some(InputItem::UserText { text }) => text.clone(),
            other => panic!("the first turn is not the prompt: {other:?}"),
        }
    }

    /// The prompt's `Answer:` line alone: the world structure the prompt also
    /// prints names every road, so a script choosing by road reads this line.
    fn answer_of(request: &PreparedInference) -> String {
        prompt_of(request)
            .lines()
            .find(|line| line.starts_with("Answer:"))
            .expect("the prompt carries its answer")
            .to_owned()
    }

    fn wire_of(request: &PreparedInference) -> String {
        serde_json::to_string(&request.invocation.request.input).unwrap()
    }

    const REFUSAL_TURN: &str = "The world refused the patch you submitted";

    /// A shed declared inside `container`, then a submit.
    fn shed_round(container: Value, label: &str, receipt: &str) -> Result<InferenceOutput, InferenceFault> {
        tool_round(
            vec![
                (
                    "declare_place",
                    json!({"handle": "shed", "label": label, "container": container}),
                ),
                ("submit", json!({})),
            ],
            receipt,
        )
    }

    /// A shed inside a handle nothing declares, which the kernel refuses.
    fn refused_round(call: usize) -> Result<InferenceOutput, InferenceFault> {
        shed_round(
            json!({"ref": "draft", "value": "nowhere"}),
            "The Roadside Shed",
            &format!("refused-{call}"),
        )
    }

    fn idle_round(call: usize) -> Result<InferenceOutput, InferenceFault> {
        output(
            vec![InferenceEvent::Text("nothing to add".into())],
            &format!("idle-{call}"),
        )
    }

    /// Answers each dead end named in `roads` with a shed on that road, and
    /// commits it.
    fn shed_on_the_named_road(
        roads: Vec<(&'static str, EntityId)>,
    ) -> impl Fn(usize, &PreparedInference) -> Result<InferenceOutput, InferenceFault> {
        move |call, request| {
            let prompt = answer_of(request);
            let (label, road) = roads
                .iter()
                .find(|(label, _)| prompt.contains(label))
                .expect("the prompt names one of the roads");
            shed_round(
                json!({"ref": "existing", "value": serde_json::to_value(road).unwrap()}),
                &format!("The Shed on {label}"),
                &format!("shed-{call}"),
            )
        }
    }

    fn place_labelled(snapshot: &WorldSnapshot, label: &str) -> Option<EntityId> {
        snapshot
            .places
            .iter()
            .find(|place| place.label == label)
            .map(|place| place.id)
    }

    fn speak_of(snapshot: &WorldSnapshot) -> AffordanceId {
        snapshot
            .affordances
            .iter()
            .find(|entry| entry.entry.kind.0 == "speak")
            .expect("the kernel Speak entry")
            .id
    }

    fn elaboration_commands(custody: ControllerWorkCustody) -> usize {
        let ControllerWorkCustody::Owned {
            elaboration_commands,
            ..
        } = custody
        else {
            panic!("custody is uncertain: {custody:?}");
        };
        elaboration_commands
    }

    fn row_payload(store: &CultCacheControllerWorkStore, command_id: CommandId) -> Option<Vec<u8>> {
        let key = store_key(command_id).unwrap();
        store
            .journal
            .lock()
            .unwrap()
            .rows
            .iter()
            .find(|row| row.key == key)
            .map(|row| row.payload.clone())
    }

    /// Two dead ends, two distinct entries, a pool of two. Both sessions are
    /// held inside the provider boundary at once, and while they are the pool
    /// has no permit free; released, each commits its own shed under its own
    /// command id, row and provider request id. The store's in-flight listing
    /// was read once for the whole sweep.
    #[tokio::test]
    async fn distinct_entries_run_at_once_under_the_ceiling() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let permits = pool(2);
        let mut port = SweepPort::new(shed_on_the_named_road(vec![
            ("The Unwalked Road", roads[0]),
            ("The Far Road", roads[1]),
        ]));
        port.gated = true;
        port.pool = Some(permits.clone());
        let port = Arc::new(port);
        let recording = fresh_store();
        let store = ListingProbe::over(recording.clone());
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        let sweep = tokio::spawn({
            let permits = permits.clone();
            async move { runner.sweep(permits, usize::MAX, &Focus::default()).await }
        });

        port.entered.acquire_many(2).await.unwrap().forget();
        assert_eq!(port.in_flight.load(Ordering::SeqCst), 2, "two sessions were not in flight at once");
        assert_eq!(permits.available_permits(), 0);
        port.release.add_permits(2);
        sweep.await.unwrap().unwrap();

        assert_eq!(port.high_water.load(Ordering::SeqCst), 2);
        assert_eq!(*port.free_while_inferring.lock().unwrap(), vec![0, 0]);
        assert_eq!(store.listings.load(Ordering::SeqCst), 1, "the listing was not read once per sweep");
        let stored = recording.work.lock().unwrap();
        assert_eq!(stored.len(), 2, "two entries, two rows");
        assert!(stored.values().all(|work| matches!(
            work,
            ControllerWork::Elaboration(ElaborationCheckpoint::ReadyToSubmit { .. })
        )));
        let request_ids: BTreeSet<String> = port
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.invocation.request.request_id.clone())
            .collect();
        assert_eq!(request_ids.len(), 2, "two sessions shared a provider request id");
        drop(stored);
        let snapshot = mailbox.snapshot().await.unwrap();
        assert!(snapshot.boundaries.is_empty(), "a dead end was not answered");
        for label in ["The Shed on The Unwalked Road", "The Shed on The Far Road"] {
            assert!(place_labelled(&snapshot, label).is_some(), "{label} was not committed");
        }
        drop(mailbox);
        task.await.unwrap();
    }

    /// The caller's session bound: two entries and a pool that could run both,
    /// but a sweep asked for one session starts one, and the next sweep answers
    /// the other.
    #[tokio::test]
    async fn a_sweep_starts_no_more_sessions_than_it_was_given() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let port = Arc::new(SweepPort::new(shed_on_the_named_road(vec![
            ("The Unwalked Road", roads[0]),
            ("The Far Road", roads[1]),
        ])));
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        runner.sweep(pool(2), 1, &Focus::default()).await.unwrap();
        assert_eq!(port.calls(), 1, "a bound of one started more than one session");
        runner.sweep(pool(2), 1, &Focus::default()).await.unwrap();
        assert_eq!(port.calls(), 2, "the second sweep answers the entry the first left");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The boundary a dead end at `road` raises, and the commons' deficit, as
    /// the claim order names them.
    fn boundary_at(road: EntityId) -> impl Fn(&PatchAnswer) -> bool {
        move |answer| {
            matches!(answer, PatchAnswer::Boundary(CausalBoundary::UnelaboratedDestination { place, .. }) if *place == road)
        }
    }

    fn is_deficit(answer: &PatchAnswer) -> bool {
        matches!(answer, PatchAnswer::Deficit(_))
    }

    /// The claim order with the places of `focus` in focus: in-focus answers
    /// first, each class in the kernel's order. Boundaries sit at their dead
    /// ends, the deficit at the commons its root names.
    #[tokio::test]
    async fn the_claim_order_puts_what_the_focus_holds_first_and_keeps_order_within_a_class() {
        let (_directory, mailbox, task, commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            3,
        )
        .await;
        let snapshot = mailbox.snapshot().await.unwrap();
        let unfocused = crate::elaboration::claim_order(&snapshot, &Focus::default());
        assert_eq!(unfocused.len(), 3, "two boundaries and the commons' deficit");
        let (first, second) = if boundary_at(roads[0])(&unfocused[0]) { (roads[0], roads[1]) } else { (roads[1], roads[0]) };
        let at = |road| unfocused.iter().find(|answer| boundary_at(road)(answer)).unwrap().clone();
        let deficit = unfocused.iter().find(|answer| is_deficit(answer)).unwrap().clone();
        assert_eq!(
            unfocused,
            vec![at(first), at(second), deficit.clone()],
            "an empty focus keeps the kernel's order: boundaries in derivation order (by id, not road order), then the deficit"
        );

        // The dead end the player's exit leads to is claimed first, ahead of the
        // boundary the kernel lists before it; the commons is one open route from
        // it, so its deficit is in focus too and the other road waits.
        let focus = Focus { places: vec![second], nodes: Vec::new() };
        assert_eq!(
            crate::elaboration::claim_order(&snapshot, &focus),
            vec![at(second), deficit.clone(), at(first)]
        );
        // The same from the first road: the deficit comes before the road
        // the kernel lists after it.
        let focus = Focus { places: vec![first], nodes: Vec::new() };
        assert_eq!(
            crate::elaboration::claim_order(&snapshot, &focus),
            vec![at(first), deficit.clone(), at(second)]
        );
        // A place with a focus place around it is in focus with all it holds.
        let focus = Focus { places: vec![commons], nodes: Vec::new() };
        assert_eq!(crate::elaboration::claim_order(&snapshot, &focus), unfocused);
        drop(mailbox);
        task.await.unwrap();
    }

    /// What "in focus" reads: a place inside a focus place, or one open route
    /// from it in either direction, and nothing else. The world is edited so
    /// that each reading stands alone.
    #[tokio::test]
    async fn a_place_is_in_focus_by_containment_or_by_one_open_route_and_no_other_way() {
        let (_directory, mailbox, task, commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            3,
        )
        .await;
        let world = mailbox.snapshot().await.unwrap();
        let (first, second) = (roads[0], roads[1]);
        let held = |snapshot: &WorldSnapshot, focus: EntityId, place: EntityId| {
            crate::elaboration::in_focus(snapshot, &Focus { places: vec![focus], nodes: Vec::new() }, place)
        };

        // Containment alone: no routes, and the second road stands outside.
        let mut contained = world.clone();
        contained.routes.clear();
        contained.places.iter_mut().find(|place| place.id == second).unwrap().container = None;
        assert!(held(&contained, commons, first), "a place inside a focus place is in focus");
        assert!(held(&contained, commons, commons), "a focus place is in focus");
        assert!(!held(&contained, commons, second));
        assert!(!held(&contained, first, commons), "what contains a focus place is not in focus");

        // An open route alone, read forward: nothing is inside anything, and
        // the commons' route to the second road is closed.
        let mut routed = world.clone();
        for place in &mut routed.places {
            place.container = None;
        }
        for route in &mut routed.routes {
            route.open = route.to != second;
        }
        assert!(held(&routed, commons, first), "the road one open route away");
        assert!(!held(&routed, commons, second), "a closed route leads nowhere");
        // The same route read backward: from the road, the commons is one open
        // route away.
        assert!(held(&routed, first, commons));
        assert!(!held(&routed, second, commons));
        assert!(!held(&routed, first, second), "two routes away is out");

        // Closed routes carry no focus either way.
        for route in &mut routed.routes {
            route.open = false;
        }
        assert!(!held(&routed, commons, first));
        assert!(!held(&routed, first, commons));
        drop(mailbox);
        task.await.unwrap();
    }

    /// A subject's place is the position it stands in, by its own id: the one
    /// owner the claim order, the jurisdiction cover and the Dungeon's focus
    /// read.
    #[tokio::test]
    async fn a_subjects_place_is_where_it_stands() {
        let (_directory, mailbox, task, commons, _roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road"],
            Roots::None,
            0,
        )
        .await;
        let snapshot = mailbox.snapshot().await.unwrap();
        let subject = snapshot.subjects.first().expect("the fixture's subject").id;
        assert_eq!(snapshot.place_of(subject), Some(commons));
        assert_eq!(snapshot.standing_place(subject), Some("The Commons"));
        let stranger = SubjectId::issue();
        assert_eq!(snapshot.place_of(stranger), None);
        assert_eq!(snapshot.standing_place(stranger), None);
        drop(mailbox);
        task.await.unwrap();
    }

    /// With one session allowed, the sweep spends it on the dead end the focus
    /// names, not the first the kernel lists.
    #[tokio::test]
    async fn a_bounded_sweep_spends_its_one_session_where_the_focus_is() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let port = Arc::new(SweepPort::new(shed_on_the_named_road(vec![
            ("The Unwalked Road", roads[0]),
            ("The Far Road", roads[1]),
        ])));
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        let focus = Focus { places: vec![roads[1]], nodes: Vec::new() };
        runner.sweep(pool(2), 1, &focus).await.unwrap();
        assert_eq!(port.calls(), 1);
        let snapshot = mailbox.snapshot().await.unwrap();
        assert!(place_labelled(&snapshot, "The Shed on The Far Road").is_some(), "the focused dead end was answered");
        assert!(place_labelled(&snapshot, "The Shed on The Unwalked Road").is_none(), "the other waits for the next sweep");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Once the window's allowance refuses a call, the sweep starts no further
    /// session: the refusal is the fault the owning flow stops on, not one
    /// more session's failure.
    #[tokio::test]
    async fn a_sweep_stops_starting_sessions_once_the_allowance_refuses() {
        let (_directory, mailbox, task, _commons, _roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let port = Arc::new(SweepPort::new(|_, _| Err(InferenceFault::budget_exhausted())));
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        let outcome = runner.sweep(pool(1), usize::MAX, &Focus::default()).await;
        assert!(outcome.is_err(), "the refusal ends the sweep");
        assert_eq!(port.calls(), 1, "a second session started after the allowance refused");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Fair claims: whichever entry a bound of one starts first is refused, and
    /// so is its repair. The second sweep starts the entry nobody has tried, not
    /// the refused one again, and commits it.
    #[tokio::test]
    async fn a_refused_entry_is_not_retried_ahead_of_an_untried_one() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let good = shed_on_the_named_road(vec![
            ("The Unwalked Road", roads[0]),
            ("The Far Road", roads[1]),
        ]);
        let port = Arc::new(SweepPort::new(move |call, request| {
            if call == 0 || wire_of(request).contains(REFUSAL_TURN) {
                refused_round(call)
            } else {
                good(call, request)
            }
        }));
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        let first = runner.sweep(pool(2), 1, &Focus::default()).await.unwrap();
        assert_eq!((first.started, first.rejected), (1, 1));
        let second = runner.sweep(pool(2), 1, &Focus::default()).await.unwrap();
        assert_eq!((second.started, second.committed), (1, 1), "{second:?}");
        let snapshot = mailbox.snapshot().await.unwrap();
        assert_eq!(snapshot.boundaries.len(), 1, "one entry answered, one still refused");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Focus is the outer key of the claim order: the entry the kernel refused
    /// at the place the player is looking at is retried ahead of untried demand
    /// elsewhere, where without a focus the untried entry goes first.
    #[tokio::test]
    async fn a_refused_entry_in_focus_goes_ahead_of_untried_demand_out_of_focus() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let good = shed_on_the_named_road(vec![
            ("The Unwalked Road", roads[0]),
            ("The Far Road", roads[1]),
        ]);
        let port = Arc::new(SweepPort::new(move |call, request| {
            if call == 0 || wire_of(request).contains(REFUSAL_TURN) {
                refused_round(call)
            } else {
                good(call, request)
            }
        }));
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        let first = runner.sweep(pool(2), 1, &Focus::default()).await.unwrap();
        assert_eq!((first.started, first.rejected), (1, 1));
        let order = crate::elaboration::claim_order(&mailbox.snapshot().await.unwrap(), &Focus::default());
        let tried = if boundary_at(roads[0])(&order[0]) { roads[0] } else { roads[1] };
        let focus = Focus { places: vec![tried], nodes: Vec::new() };
        let second = runner.sweep(pool(2), 1, &focus).await.unwrap();
        assert_eq!(
            (second.started, second.rejected, second.committed),
            (1, 1, 0),
            "the tried entry at the focus was retried, not the untried one elsewhere: {second:?}"
        );
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A patch the resolver admits but that leaves its boundary standing is
    /// refused with no site. The session is repaired like any refusal, and the
    /// repair turn says what the answer needs; it does not fail the session.
    #[tokio::test]
    async fn a_patch_that_leaves_its_boundary_standing_is_repaired_with_what_it_needs() {
        let (_directory, mailbox, task, commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road"],
            Roots::Commons,
            0,
        )
        .await;
        let good = shed_on_the_named_road(vec![("The Unwalked Road", roads[0])]);
        let port = Arc::new(SweepPort::new(move |call, request| {
            if call == 0 {
                // Admissible, and nowhere near the dead end.
                shed_round(
                    json!({"ref": "existing", "value": serde_json::to_value(commons).unwrap()}),
                    "The Shed Elsewhere",
                    "elsewhere",
                )
            } else {
                good(call, request)
            }
        }));
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        let first = runner.sweep(pool(1), 1, &Focus::default()).await.unwrap();
        assert_eq!((first.rejected, first.failed.len()), (1, 0), "{first:?}");
        let second = runner.sweep(pool(1), 1, &Focus::default()).await.unwrap();
        assert_eq!(second.committed, 1, "{second:?}");
        let repair = wire_of(&port.seen.lock().unwrap()[1]);
        assert!(repair.contains(REFUSAL_TURN) && repair.contains("dead end"), "{repair}");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The one elaboration row a store holds, whatever its stage.
    fn store_row(store: &Arc<RecordingWorkStore>) -> ElaborationCheckpoint {
        let stored = store.work.lock().unwrap();
        let ControllerWork::Elaboration(checkpoint) = stored.values().next().unwrap().clone() else {
            panic!("not an elaboration row");
        };
        checkpoint
    }

    /// A missing-structure session's first prompt names the promise, who holds
    /// it, who it is owed to, and what answers it.
    #[tokio::test]
    async fn a_missing_structure_prompt_names_the_promise_and_what_answers_it() {
        let (_directory, mailbox, task, snapshot) =
            unpositioned_debtor_world(WorldScaleIntentRef::default()).await;
        let debtor = snapshot.subjects.iter().find_map(|subject| {
            subject.commitments.iter().find(|held| held.counterparty.is_some()).map(|held| (subject, held))
        });
        let (holder, held) = debtor.expect("the fixture's debtor holds a promise");
        let port = Arc::new(SweepPort::new(|call, _| idle_round(call)));
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
        let prompt = prompt_of(&port.seen.lock().unwrap()[0]);
        let promise = prompt.lines().find(|line| line.starts_with("Promise:")).expect("a Promise line");
        assert!(promise.contains(&holder.label), "{promise}");
        assert!(promise.contains(held.statement.as_str()), "{promise}");
        assert!(promise.contains("grant_authority") && promise.contains("open_forum"), "{promise}");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The same ending in the seed lane: the third refusal stores the session
    /// as a valid row without a patch, and a further step runs no inference.
    #[tokio::test]
    async fn a_seed_session_the_world_keeps_refusing_is_abandoned() {
        let forged = |receipt: &str| {
            tool_round(
                vec![
                    (
                        "declare_fact",
                        json!({
                            "handle": "dry",
                            "label": "The Dry Season",
                            "statement": "The sere runs dry nine months a year.",
                            "standing": {"standing": "canonical", "evidence": "Public/Places/Nowhere.md"},
                        }),
                    ),
                    ("submit", json!({})),
                ],
                receipt,
            )
        };
        let fixture = seed_mailbox(6).await;
        let store = fresh_store();
        let script = seed_script(vec![forged("r0"), forged("r1"), forged("r2")]);
        let runner = seed_runner(&fixture, script.clone(), store.clone(), Arc::new(NullEvidenceSource));
        for _ in 0..crate::elaboration::MAX_REFUSALS {
            assert_eq!(runner.step().await.unwrap(), SeedOutcome::Rejected);
        }
        assert_eq!(runner.step().await.unwrap(), SeedOutcome::NoPatch);
        let seen = script.seen.lock().unwrap().len();
        let stored = store.work.lock().unwrap();
        let ControllerWork::Seed(row @ SeedCheckpoint::NoPatch { refusals, .. }) =
            stored.values().next().unwrap()
        else {
            panic!("an abandoned seed session is not stored as NoPatch");
        };
        assert_eq!(refusals.len(), crate::elaboration::MAX_REFUSALS + 1);
        assert!(row.integrity_is_valid());
        let mut cut = row.clone();
        if let SeedCheckpoint::NoPatch { refusals, .. } = &mut cut {
            refusals.remove(0);
        }
        assert!(!cut.integrity_is_valid(), "a seed session cut short of its limit read as ended");
        drop(stored);
        assert_eq!(runner.step().await.unwrap(), SeedOutcome::NoPatch);
        assert_eq!(script.seen.lock().unwrap().len(), seen, "an abandoned seed session ran inference again");
        drop(runner);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// A session the world keeps refusing ends after `MAX_REFUSALS` repairs, is
    /// stored without a patch, counted in the report, and takes no slot after.
    #[tokio::test]
    async fn a_session_the_world_keeps_refusing_is_abandoned_and_no_longer_claimed() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road"],
            Roots::Commons,
            0,
        )
        .await;
        let _ = roads;
        let port = Arc::new(SweepPort::new(|call, _| {
            shed_round(
                json!({"ref": "draft", "value": "nowhere"}),
                "The Shed on The Unwalked Road",
                &format!("refused-{call}"),
            )
        }));
        let store = fresh_store();
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        for _ in 0..crate::elaboration::MAX_REFUSALS {
            let report = runner.sweep(pool(1), 1, &Focus::default()).await.unwrap();
            assert_eq!(report.rejected, 1, "{report:?}");
        }
        let last = runner.sweep(pool(1), 1, &Focus::default()).await.unwrap();
        assert_eq!(last.abandoned, 1, "{last:?}");
        // The stored end is a valid row; the same row with its ending refusal
        // moved or removed is not.
        let ended = store_row(&store);
        assert!(ended.integrity_is_valid());
        let ElaborationCheckpoint::NoPatch { refusals, .. } = &ended else {
            panic!("an abandoned session is not stored as NoPatch");
        };
        assert_eq!(refusals.len(), crate::elaboration::MAX_REFUSALS + 1);
        let tamper = |edit: &dyn Fn(&mut Vec<crate::elaboration::Refusal>)| {
            let mut row = ended.clone();
            let ElaborationCheckpoint::NoPatch { refusals, .. } = &mut row else { unreachable!() };
            edit(refusals);
            row.integrity_is_valid()
        };
        assert!(!tamper(&|refusals| {
            refusals.pop();
        }));
        assert!(!tamper(&|refusals| refusals.last_mut().unwrap().after_round = 1));
        // At exactly the repair limit the session was still repairable.
        assert!(!tamper(&|refusals| {
            refusals.remove(0);
        }));
        let calls = port.calls();
        let after = runner.sweep(pool(1), 1, &Focus::default()).await.unwrap();
        assert_eq!((after.claimed, after.started), (0, 0), "{after:?}");
        assert_eq!(port.calls(), calls, "an abandoned session ran inference again");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The same two entries under a pool of one: the first session is held
    /// inside the provider boundary with no permit free, and the second starts
    /// only after the first has finished.
    #[tokio::test]
    async fn the_sweep_never_exceeds_its_ceiling() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let permits = pool(1);
        let mut port = SweepPort::new(shed_on_the_named_road(vec![
            ("The Unwalked Road", roads[0]),
            ("The Far Road", roads[1]),
        ]));
        port.gated = true;
        port.pool = Some(permits.clone());
        let port = Arc::new(port);
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        let sweep = tokio::spawn({
            let permits = permits.clone();
            async move { runner.sweep(permits, usize::MAX, &Focus::default()).await }
        });

        for _ in 0..2 {
            port.entered.acquire().await.unwrap().forget();
            assert_eq!(port.in_flight.load(Ordering::SeqCst), 1);
            assert_eq!(permits.available_permits(), 0, "a session infers without a permit");
            port.release.add_permits(1);
        }
        sweep.await.unwrap().unwrap();
        assert_eq!(port.calls(), 2);
        assert_eq!(port.high_water.load(Ordering::SeqCst), 1);
        assert_eq!(*port.free_while_inferring.lock().unwrap(), vec![0, 0]);
        assert!(mailbox.snapshot().await.unwrap().boundaries.is_empty());
        drop(mailbox);
        task.await.unwrap();
    }

    /// The test holds the only permit. The sweep reads its listing, builds its
    /// claim set and queues on the pool: releasing the permit hands it straight
    /// to the waiting sweep, and until then nothing has reached the provider
    /// boundary.
    #[tokio::test]
    async fn a_sweep_holds_a_permit_while_it_infers() {
        let (_directory, mailbox, task, _commons, _roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road"],
            Roots::Commons,
            0,
        )
        .await;
        let permits = pool(1);
        let held = permits.clone().try_acquire_owned().unwrap();
        let mut port = SweepPort::new(|call, _| idle_round(call));
        port.pool = Some(permits.clone());
        let port = Arc::new(port);
        let store = ListingProbe::over(fresh_store());
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        let sweep = tokio::spawn({
            let permits = permits.clone();
            async move { runner.sweep(permits, usize::MAX, &Focus::default()).await }
        });

        store.listed.acquire().await.unwrap().forget();
        assert_eq!(port.calls(), 0);
        drop(held);
        assert_eq!(
            permits.available_permits(),
            0,
            "the released permit was not taken by a sweep waiting on the pool"
        );
        sweep.await.unwrap().unwrap();
        assert_eq!(port.calls(), 1);
        assert_eq!(*port.free_while_inferring.lock().unwrap(), vec![0]);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Probe 1's collision, in its positive form: one open boundary under a
    /// pool with room for two runs exactly one session, one inference and one
    /// row, and commits. While it infers, the pool still has a permit free: no
    /// second session holds one.
    #[tokio::test]
    async fn one_answer_is_one_session_per_sweep() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road"],
            Roots::Commons,
            0,
        )
        .await;
        let permits = pool(2);
        let mut port = SweepPort::new(shed_on_the_named_road(vec![(
            "The Unwalked Road",
            roads[0],
        )]));
        port.pool = Some(permits.clone());
        let port = Arc::new(port);
        let store = fresh_store();
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        runner.sweep(permits, usize::MAX, &Focus::default()).await.unwrap();
        assert_eq!(port.calls(), 1);
        assert_eq!(*port.free_while_inferring.lock().unwrap(), vec![1]);
        assert_eq!(elaboration_commands(store.custody_probe().await.unwrap()), 1);
        assert!(mailbox.snapshot().await.unwrap().boundaries.is_empty());
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A dead end inside a ward inside the commons, both roots declared: the
    /// boundary is covered by each root and is claimed once.
    #[tokio::test]
    async fn a_boundary_under_nested_roots_is_claimed_once() {
        let (_directory, mailbox, task, commons, _roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road"],
            Roots::Nested,
            0,
        )
        .await;
        let snapshot = mailbox.snapshot().await.unwrap();
        let ward = place_labelled(&snapshot, "The Ward").unwrap();
        let roots: BTreeSet<JurisdictionKey> =
            snapshot.scale_deficit.iter().map(|row| row.jurisdiction).collect();
        assert_eq!(
            roots,
            BTreeSet::from([
                JurisdictionKey::PlaceSubtree(commons),
                JurisdictionKey::PlaceSubtree(ward)
            ]),
            "the fixture does not declare both roots"
        );
        let port = Arc::new(SweepPort::new(|call, _| idle_round(call)));
        let store = fresh_store();
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        runner.sweep(pool(2), usize::MAX, &Focus::default()).await.unwrap();
        assert_eq!(port.calls(), 1, "the nested boundary was claimed more than once");
        assert_eq!(store.work.lock().unwrap().len(), 1);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A deficit and no boundary. One sweep runs one deficit session, which
    /// commits a qualified person. The commit moves the ancestry, and the next
    /// sweep runs a new session under a new command id: the committed row is
    /// finished, not in flight, and is not adopted.
    #[tokio::test]
    async fn a_deficit_entry_is_one_per_jurisdiction_per_ancestry() {
        let (_directory, mailbox, task, commons, _roads) =
            dead_end_world(crate::tests::stock_weights(), &[], Roots::Commons, 3).await;
        let speak = speak_of(&mailbox.snapshot().await.unwrap());
        let port = Arc::new(SweepPort::new(move |call, _| {
            if call == 0 {
                author_persons("deficit-person", commons, speak, &["p1"])
            } else {
                idle_round(call)
            }
        }));
        let store = fresh_store();
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        runner.sweep(pool(2), usize::MAX, &Focus::default()).await.unwrap();
        assert_eq!(port.calls(), 1, "one deficit, one session");
        let first: Vec<CommandId> = store.work.lock().unwrap().keys().copied().collect();
        assert_eq!(first.len(), 1);
        let snapshot = mailbox.snapshot().await.unwrap();
        assert!(snapshot.subjects.iter().any(|subject| subject.label == "Sere p1"));
        assert!(snapshot.boundaries.is_empty());

        runner.sweep(pool(2), usize::MAX, &Focus::default()).await.unwrap();
        assert_eq!(port.calls(), 2, "the second ancestry ran no new session");
        let stored = store.work.lock().unwrap();
        assert_eq!(stored.len(), 2, "the committed row was adopted");
        for work in stored.values() {
            assert_eq!(
                recorded_session(work).answer,
                crate::PatchAnswer::Deficit(JurisdictionKey::PlaceSubtree(commons))
            );
        }
        drop(stored);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A sweep spends nothing on a world that is not Active, and Draft is the
    /// only other phase. A Draft world with an open dead end and a deficit: the
    /// sweep reads no listing, so it draws nothing; it makes no inference,
    /// writes no row, and leaves the pool whole.
    #[tokio::test]
    async fn a_draft_world_is_not_swept() {
        let (_directory, mailbox, task, _commons, _roads) = dead_end_world_in(
            WorldPhase::Draft,
            crate::tests::stock_weights(),
            &["The Unwalked Road"],
            Roots::Commons,
            3,
        )
        .await;
        let snapshot = mailbox.snapshot().await.unwrap();
        assert!(
            snapshot.scale_deficit.iter().any(|row| row.deficit > 0),
            "the Draft fixture has no deficit to refuse"
        );
        let permits = pool(1);
        let mut port = SweepPort::new(|call, _| idle_round(call));
        port.pool = Some(permits.clone());
        let port = Arc::new(port);
        let recording = fresh_store();
        let store = ListingProbe::over(recording.clone());
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        runner.sweep(permits.clone(), usize::MAX, &Focus::default()).await.unwrap();
        assert_eq!(store.listings.load(Ordering::SeqCst), 0, "a Draft world's listing was read");
        assert_eq!(port.calls(), 0, "a Draft world reached the provider");
        assert!(recording.work.lock().unwrap().is_empty(), "a Draft world gained a row");
        assert_eq!(permits.available_permits(), 1);
        assert_eq!(mailbox.snapshot().await.unwrap().revision, snapshot.revision);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// An Active world whose one open boundary no root can cover: a debtor with
    /// no position owes a creditor in the commons who can neither command nor
    /// sue it. `scale_intent` decides which roots, and so which deficit rows,
    /// the world also declares.
    async fn unpositioned_debtor_world(
        scale_intent: WorldScaleIntentRef,
    ) -> (
        tempfile::TempDir,
        WorldMailbox,
        tokio::task::JoinHandle<()>,
        WorldSnapshot,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let subject = |handle: &str, label: &str, position: Option<Ref<EntityId>>| {
            Declaration::Subject(SubjectDeclaration {
                handle: DraftHandle::new(handle),
                label: label.into(),
                kind: SubjectKind::Person,
                controller: NewController::NarrativePersona,
                affordances: kernel_speak_grant(),
                position,
                import_key: None,
            })
        };
        let creation = mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights: crate::tests::stock_weights(),
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Uncovered Fixture".into(),
                    brief: String::new(),
                    patch: WorldPatch {
                        declarations: vec![
                            Declaration::Entity(EntityDeclaration {
                                handle: DraftHandle::new("commons"),
                                label: "The Commons".into(),
                                kind: EntityKind::Place,
                                container: None,
                                scale: None,
                            }),
                            subject("debtor", "The Debtor", None),
                            subject(
                                "creditor",
                                "The Creditor",
                                Some(Ref::Draft(DraftHandle::new("commons"))),
                            ),
                        ],
                        operations: vec![crate::patch::ComponentOp::CreateCommitment {
                            subject: Ref::Draft(DraftHandle::new("debtor")),
                            counterparty: Some(Ref::Draft(DraftHandle::new("creditor"))),
                            kind: CommitmentKind::Obligation,
                            due: crate::FictionalMinutes(600),
                            period: None,
                            checks: Vec::new(),
                            statement: Statement::new("Repay the creditor by the harvest.").unwrap(),
                        }],
                        evidence: Vec::new(),
                    },
                    scale_intent,
                    grammar: None,
                    era: None,
                    detail_profile: None,
                },
                &authenticated,
            )
            .await
            .unwrap();
        let mut snapshot = mailbox.snapshot().await.unwrap();
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: creation.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);
        (directory, mailbox, task, snapshot)
    }

    /// Work no declared root covers is claimed under `Uncovered`, the one
    /// jurisdiction the sweep adds to those the deficit names. The world
    /// declares no root, so no deficit row names any jurisdiction. The sweep
    /// claims the debtor's missing structure under `Uncovered`, runs its
    /// session, and records it.
    #[tokio::test]
    async fn the_sweep_claims_work_no_root_covers() {
        let (_directory, mailbox, task, snapshot) =
            unpositioned_debtor_world(WorldScaleIntentRef::default()).await;
        assert!(
            snapshot.scale_deficit.is_empty(),
            "a deficit row names a jurisdiction: {:?}",
            snapshot.scale_deficit
        );
        let [missing @ CausalBoundary::MissingStructure { .. }] = snapshot.boundaries.as_slice() else {
            panic!("the fixture's only boundary is not the debtor's missing structure: {:?}", snapshot.boundaries);
        };

        let port = Arc::new(SweepPort::new(|call, _| idle_round(call)));
        let store = fresh_store();
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
        assert_eq!(port.calls(), 1, "the uncovered boundary ran no session");
        let stored = store.work.lock().unwrap();
        assert_eq!(stored.len(), 1);
        let session = recorded_session(stored.values().next().unwrap());
        assert_eq!(session.jurisdiction, JurisdictionKey::Uncovered);
        assert_eq!(session.answer, crate::PatchAnswer::Boundary(missing.clone()));
        drop(stored);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A retryable fault ends only its own session: the sibling commits, and
    /// the sweep ends `Ok`.
    #[tokio::test]
    async fn a_retryable_fault_ends_only_its_own_session() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let far = shed_on_the_named_road(vec![("The Far Road", roads[1])]);
        let port = Arc::new(SweepPort::new(move |call, request| {
            if answer_of(request).contains("The Unwalked Road") {
                Err(InferenceFault::retryable("the fixture connector is at capacity"))
            } else {
                far(call, request)
            }
        }));
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        runner.sweep(pool(2), usize::MAX, &Focus::default()).await.expect("a retryable fault ended the sweep");
        assert_eq!(port.calls(), 2);
        let snapshot = mailbox.snapshot().await.unwrap();
        assert!(place_labelled(&snapshot, "The Shed on The Far Road").is_some());
        assert_eq!(snapshot.boundaries.len(), 1, "the faulted dead end was answered");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// `Uncovered` is swept beside the jurisdictions the deficit names, not only
    /// when none is named. The commons root is in deficit and the unpositioned
    /// debtor's missing structure is outside it: one sweep runs the deficit's
    /// session and a session under `Uncovered` for that boundary.
    #[tokio::test]
    async fn the_sweep_claims_uncovered_work_beside_a_root_in_deficit() {
        let (_directory, mailbox, task, snapshot) = unpositioned_debtor_world(WorldScaleIntentRef {
            targets: BTreeMap::from([(SubjectKind::Person, 3)]),
            jurisdictions: BTreeMap::from([(DraftHandle::new("commons"), 1000)]),
        })
        .await;
        assert!(
            snapshot.scale_deficit.iter().any(|row| row.deficit > 0
                && matches!(row.jurisdiction, JurisdictionKey::PlaceSubtree(_))),
            "the commons root is not in deficit: {:?}",
            snapshot.scale_deficit
        );
        let [missing @ CausalBoundary::MissingStructure { .. }] = snapshot.boundaries.as_slice() else {
            panic!("the fixture's only boundary is not the debtor's missing structure: {:?}", snapshot.boundaries);
        };

        let port = Arc::new(SweepPort::new(|call, _| idle_round(call)));
        let store = fresh_store();
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
        assert_eq!(port.calls(), 2, "the deficit and the uncovered boundary are two sessions");
        let stored = store.work.lock().unwrap();
        let sessions: Vec<ElaboratorSession> = stored.values().map(recorded_session).collect();
        assert!(
            sessions.iter().any(|session| session.jurisdiction == JurisdictionKey::Uncovered
                && session.answer == crate::PatchAnswer::Boundary(missing.clone())),
            "no session ran under Uncovered for the debtor's missing structure: {sessions:?}"
        );
        assert!(
            sessions
                .iter()
                .any(|session| matches!(session.answer, crate::PatchAnswer::Deficit(_))),
            "the root's deficit ran no session: {sessions:?}"
        );
        drop(stored);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A retryable fault does not stop the sweep. Under a pool of one the second
    /// entry waits for the first session's permit, so it is not spawned until
    /// the first session has ended; that session's call faults as retryable,
    /// and the second session still runs and commits in the same sweep.
    #[tokio::test]
    async fn a_retryable_fault_does_not_stop_the_sweep() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let shed = shed_on_the_named_road(vec![
            ("The Unwalked Road", roads[0]),
            ("The Far Road", roads[1]),
        ]);
        let port = Arc::new(SweepPort::new(move |call, request| {
            if call == 0 {
                Err(InferenceFault::retryable("the fixture connector is at capacity"))
            } else {
                shed(call, request)
            }
        }));
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        runner.sweep(pool(1), usize::MAX, &Focus::default()).await.expect("a retryable fault ended the sweep");
        assert_eq!(port.calls(), 2, "no session started after a retryable fault");
        let snapshot = mailbox.snapshot().await.unwrap();
        assert_eq!(snapshot.boundaries.len(), 1, "the second session did not commit");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Holds the two sessions of `a_quarantine_error_is_returned_after_every_session_finishes`
    /// in the provider boundary together, then faults the first with an
    /// integrity violation while the second waits for the test.
    struct QuarantinePort {
        both: tokio::sync::Barrier,
        faulted: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
        far: Box<dyn Fn(usize, &PreparedInference) -> Result<InferenceOutput, InferenceFault> + Send + Sync>,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl InferencePort for QuarantinePort {
        fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, request)
        }

        async fn infer(
            &self,
            request: PreparedInference,
        ) -> Result<InferenceOutput, InferenceFault> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.both.wait().await;
            if answer_of(&request).contains("The Unwalked Road") {
                self.faulted.add_permits(1);
                return Err(InferenceFault::integrity_violation(
                    "the fixture port disputes this receipt",
                ));
            }
            self.release.acquire().await.unwrap().forget();
            (self.far)(call, &request)
        }
    }

    /// A quarantine-class error ends the sweep with `Err`, and only after every
    /// session it spawned has finished: the sibling still in flight when the
    /// fault lands commits before the sweep returns.
    #[tokio::test]
    async fn a_quarantine_error_is_returned_after_every_session_finishes() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let port = Arc::new(QuarantinePort {
            both: tokio::sync::Barrier::new(2),
            faulted: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
            far: Box::new(shed_on_the_named_road(vec![("The Far Road", roads[1])])),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        let sweep = tokio::spawn(async move { runner.sweep(pool(2), usize::MAX, &Focus::default()).await });
        port.faulted.acquire().await.unwrap().forget();
        port.release.add_permits(1);
        let result = sweep.await.unwrap();
        let Err(error) = result else {
            panic!("a quarantine-class fault did not end the sweep with an error");
        };
        assert!(error.requires_quarantine(), "{error:?}");
        let snapshot = mailbox.snapshot().await.unwrap();
        assert!(
            place_labelled(&snapshot, "The Shed on The Far Road").is_some(),
            "the sweep returned before its sibling session finished"
        );
        drop(mailbox);
        task.await.unwrap();
    }

    /// No session starts after one has returned a quarantine-class error. Under
    /// a pool of one the second entry waits for the first session's permit; the
    /// first session faults with an integrity violation, and the second never
    /// reaches the provider boundary.
    #[tokio::test]
    async fn no_session_starts_after_a_quarantine_error() {
        let (_directory, mailbox, task, _commons, _roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let port = Arc::new(SweepPort::new(|_, _| {
            Err(InferenceFault::integrity_violation(
                "the fixture port disputes every receipt",
            ))
        }));
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        let Err(error) = runner.sweep(pool(1), usize::MAX, &Focus::default()).await else {
            panic!("a quarantine-class fault did not end the sweep with an error");
        };
        assert!(error.requires_quarantine(), "{error:?}");
        assert_eq!(port.calls(), 1, "a session started after a quarantine-class error");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Holds the first session on each of two dead ends in the provider
    /// boundary together, then panics the one on the Unwalked Road while the
    /// Far Road's waits for the test. Every later call answers its road with a
    /// shed.
    struct PanickingPort {
        both: tokio::sync::Barrier,
        panicking: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
        first_unwalked: AtomicBool,
        first_far: AtomicBool,
        roads: Box<dyn Fn(usize, &PreparedInference) -> Result<InferenceOutput, InferenceFault> + Send + Sync>,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl InferencePort for PanickingPort {
        fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, request)
        }

        async fn infer(
            &self,
            request: PreparedInference,
        ) -> Result<InferenceOutput, InferenceFault> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if answer_of(&request).contains("The Unwalked Road") {
                if self.first_unwalked.swap(false, Ordering::SeqCst) {
                    self.both.wait().await;
                    self.panicking.add_permits(1);
                    panic!("the fixture port panics inside one session");
                }
            } else if self.first_far.swap(false, Ordering::SeqCst) {
                self.both.wait().await;
                self.release.acquire().await.unwrap().forget();
            }
            (self.roads)(call, &request)
        }
    }

    /// A session that panics does not take its sweep down with it. Two
    /// sessions are in the provider boundary together; one panics while the
    /// other is still held there. The held session finishes its inference and
    /// commits in the same sweep, the sweep returns a quarantine-class error
    /// naming the panic, and every permit is free. A second sweep then runs
    /// normally: it resumes the panicked session's row and commits it.
    #[tokio::test]
    async fn a_panicking_session_lets_its_sibling_finish() {
        let (_directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let port = Arc::new(PanickingPort {
            both: tokio::sync::Barrier::new(2),
            panicking: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
            first_unwalked: AtomicBool::new(true),
            first_far: AtomicBool::new(true),
            roads: Box::new(shed_on_the_named_road(vec![
                ("The Unwalked Road", roads[0]),
                ("The Far Road", roads[1]),
            ])),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let permits = pool(2);
        let store = fresh_store();
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        let sweep = tokio::spawn({
            let runner = runner.clone();
            let permits = permits.clone();
            async move { runner.sweep(permits, usize::MAX, &Focus::default()).await }
        });
        port.panicking.acquire().await.unwrap().forget();
        port.release.add_permits(1);
        let Err(error) = sweep.await.expect("a session's panic ended the sweep") else {
            panic!("a panicking session did not end the sweep with an error");
        };
        assert!(error.requires_quarantine(), "{error:?}");
        assert!(error.to_string().contains("panic"), "{error}");
        let snapshot = mailbox.snapshot().await.unwrap();
        assert!(
            place_labelled(&snapshot, "The Shed on The Far Road").is_some(),
            "the held sibling did not commit in the panicking sweep"
        );
        assert_eq!(snapshot.boundaries.len(), 1);
        assert_eq!(port.calls.load(Ordering::SeqCst), 2);
        assert_eq!(permits.available_permits(), 2, "a permit outlived its session");

        runner.sweep(permits.clone(), usize::MAX, &Focus::default()).await.expect("the sweep after a panic did not run");
        assert_eq!(port.calls.load(Ordering::SeqCst), 3);
        let snapshot = mailbox.snapshot().await.unwrap();
        assert!(snapshot.boundaries.is_empty());
        assert!(place_labelled(&snapshot, "The Shed on The Unwalked Road").is_some());
        assert_eq!(store.work.lock().unwrap().len(), 2, "the resumed session opened a row");
        assert_eq!(permits.available_permits(), 2);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// No session starts after one has panicked. Under a pool of one the
    /// second entry waits for the first session's permit; the first session
    /// panics, and the second never reaches the provider boundary.
    #[tokio::test]
    async fn no_session_starts_after_a_panic() {
        let (_directory, mailbox, task, _commons, _roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road", "The Far Road"],
            Roots::Commons,
            0,
        )
        .await;
        let port = Arc::new(SweepPort::new(|_, _| {
            panic!("the fixture port panics inside every session")
        }));
        let permits = pool(1);
        let runner = sweep_runner(&mailbox, port.clone(), fresh_store());
        let Err(error) = runner.sweep(permits.clone(), usize::MAX, &Focus::default()).await else {
            panic!("a panicking session did not end the sweep with an error");
        };
        assert!(error.requires_quarantine(), "{error:?}");
        assert_eq!(port.calls(), 1, "a session started after a panic");
        assert_eq!(permits.available_permits(), 1);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Probe 3's deficit half, through the sweep. Sweep one's deficit session
    /// is refused; a clock tick moves the ancestry, and with it the id a fresh
    /// derivation would give the deficit. Sweep two finds the refused session by
    /// what it answers, resumes it under its first command id with the refusal
    /// in its next invocation, and commits. Two inferences across both sweeps,
    /// one row.
    #[tokio::test]
    async fn a_stranded_deficit_session_is_adopted_with_its_refusal_intact() {
        let (directory, mailbox, task, commons, _roads) =
            dead_end_world(crate::tests::stock_weights(), &[], Roots::Commons, 3).await;
        let speak = speak_of(&mailbox.snapshot().await.unwrap());
        let port = Arc::new(SweepPort::new(move |call, request| {
            if wire_of(request).contains(REFUSAL_TURN) {
                author_persons("deficit-repair", commons, speak, &["p1"])
            } else {
                refused_round(call)
            }
        }));
        let store = Arc::new(
            CultCacheControllerWorkStore::open(directory.path().join("controller-work.cc")).unwrap(),
        );
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
        let (first_id, refused) = {
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 1);
            let (id, work) = journal.work.iter().next().unwrap();
            let ControllerWork::Elaboration(ElaborationCheckpoint::ElaboratorInFlight { refusals, .. }) = work else {
                panic!("the refusal did not reopen the session: {work:?}");
            };
            assert_eq!(refusals.len(), 1);
            (*id, recorded_session(work))
        };
        mailbox
            .submit_clock(CommandId::new(), TickMinutes::new(60).unwrap())
            .await
            .unwrap();
        assert_ne!(
            mailbox.snapshot().await.unwrap().last_commit_digest,
            Some(refused.ancestry.clone()),
            "the tick did not move the ancestry"
        );

        runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
        assert_eq!(port.calls(), 2, "the refused round was repeated or skipped");
        {
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 1, "the resume opened a second row");
            let work = journal.work.get(&first_id).expect("the first command id");
            let ControllerWork::Elaboration(ElaborationCheckpoint::ReadyToSubmit { refusals, completed, session, .. }) = work else {
                panic!("the adopted session did not commit: {work:?}");
            };
            assert_eq!((refusals.len(), completed.len()), (1, 2));
            assert_eq!(session, &refused, "the adoption rewrote the session");
        }
        assert_eq!(elaboration_commands(store.custody_probe().await.unwrap()), 1);
        let seen = port.seen.lock().unwrap();
        assert!(!wire_of(&seen[0]).contains(REFUSAL_TURN));
        assert!(wire_of(&seen[1]).contains(REFUSAL_TURN), "the resumed round lost its refusal");
        drop(seen);
        assert!(
            mailbox
                .snapshot()
                .await
                .unwrap()
                .subjects
                .iter()
                .any(|subject| subject.label == "Sere p1")
        );
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Probe 3's boundary half, through the sweep. Sweep one's boundary session
    /// is refused; the owner commits an unrelated change and the clock ticks;
    /// sweep two repairs the session under its id with the refusal in its input,
    /// and commits. One row.
    #[tokio::test]
    async fn a_boundary_session_is_repaired_after_a_commit_and_a_tick() {
        let (directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road"],
            Roots::Commons,
            0,
        )
        .await;
        let named = shed_on_the_named_road(vec![("The Unwalked Road", roads[0])]);
        let port = Arc::new(SweepPort::new(move |call, request| {
            if wire_of(request).contains(REFUSAL_TURN) {
                named(call, request)
            } else {
                refused_round(call)
            }
        }));
        let store = Arc::new(
            CultCacheControllerWorkStore::open(directory.path().join("controller-work.cc")).unwrap(),
        );
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
        let command_id = {
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 1);
            *journal.work.keys().next().unwrap()
        };

        let before = mailbox.snapshot().await.unwrap();
        mailbox
            .submit_fixture(
                owner_command(
                    &before,
                    CommandBody::SetLensWeights {
                        weights: only(Lens::Numen),
                    },
                ),
                &owner_caller(),
            )
            .await
            .unwrap();
        mailbox
            .submit_clock(CommandId::new(), TickMinutes::new(60).unwrap())
            .await
            .unwrap();
        let after = mailbox.snapshot().await.unwrap();
        assert_eq!(after.revision, before.revision + 2);
        assert_eq!(after.boundaries, before.boundaries, "the commits moved the boundary");

        runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
        assert_eq!(port.calls(), 2);
        {
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 1, "the repair opened a second row");
            assert!(matches!(
                journal.work.get(&command_id),
                Some(ControllerWork::Elaboration(ElaborationCheckpoint::ReadyToSubmit { .. }))
            ));
        }
        assert!(wire_of(&port.seen.lock().unwrap()[1]).contains(REFUSAL_TURN));
        assert!(mailbox.snapshot().await.unwrap().boundaries.is_empty());
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The listing holds only `ElaboratorInFlight` rows, so a boundary session
    /// that stopped between `ReadyToSubmit` and its submit is found by its id
    /// alone, and Cut 3's adoption rule decides it. A refused boundary session
    /// is advanced through the real store to the `ReadyToSubmit` row the runner
    /// writes before a submit; the clock ticks; the next sweep submits that
    /// row under its id without a new inference, and the boundary is answered.
    #[tokio::test]
    async fn a_boundary_row_ready_to_submit_is_submitted_after_a_tick() {
        let (directory, mailbox, task, _commons, roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road"],
            Roots::Commons,
            0,
        )
        .await;
        let store = Arc::new(
            CultCacheControllerWorkStore::open(directory.path().join("controller-work.cc")).unwrap(),
        );
        let refusing = Arc::new(SweepPort::new(|call, _| refused_round(call)));
        let runner = sweep_runner(&mailbox, refusing.clone(), store.clone());
        runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
        drop(runner);
        let ControllerWork::Elaboration(ElaborationCheckpoint::ElaboratorInFlight {
            command_id,
            session,
            agent_prompt,
            refusals,
            mut completed,
            ..
        }) = store.journal.lock().unwrap().work.values().next().unwrap().clone()
        else {
            panic!("the refusal did not reopen the session");
        };
        completed.push(
            shed_round(
                json!({"ref": "existing", "value": serde_json::to_value(roads[0]).unwrap()}),
                "The Shed on The Unwalked Road",
                "ready-to-submit",
            )
            .unwrap(),
        );
        let ready = ElaborationCheckpoint::ReadyToSubmit {
            command_id,
            session: session.clone(),
            agent_prompt,
            refusals,
            completed,
        };
        assert_eq!(
            store.persist(&ControllerWork::Elaboration(ready)).await.unwrap(),
            ControllerWorkWrite::Applied
        );
        mailbox
            .submit_clock(CommandId::new(), TickMinutes::new(60).unwrap())
            .await
            .unwrap();
        assert_ne!(
            mailbox.snapshot().await.unwrap().last_commit_digest,
            Some(session.ancestry.clone())
        );

        let idle = Arc::new(SweepPort::new(|call, _| idle_round(call)));
        let runner = sweep_runner(&mailbox, idle.clone(), store.clone());
        runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
        assert_eq!(idle.calls(), 0, "the ready row ran a new inference");
        let snapshot = mailbox.snapshot().await.unwrap();
        assert!(snapshot.boundaries.is_empty(), "the ready row was not submitted");
        assert!(place_labelled(&snapshot, "The Shed on The Unwalked Road").is_some());
        assert_eq!(store.journal.lock().unwrap().work.len(), 1);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The listing holds no `NoPatch` rows either, so a boundary session that
    /// ended without a submit is found by its id alone, and Cut 3's adoption
    /// rule decides it. The owner narrows the weights to a lens the finished
    /// session did not draw, which moves the ancestry and would move a fresh
    /// draw; the boundary itself is unchanged, so the claim set's fresh session
    /// carries the finished row's id and differs from the row in ancestry and
    /// lens. The rule reads what the session answers: the step ends `NoPatch`
    /// with no inference, and the row is untouched.
    #[tokio::test]
    async fn a_finished_boundary_session_stays_finished_after_the_world_moves() {
        let (directory, mailbox, task, commons, _roads) = dead_end_world(
            crate::tests::stock_weights(),
            &["The Unwalked Road"],
            Roots::Commons,
            0,
        )
        .await;
        let jurisdiction = JurisdictionKey::PlaceSubtree(commons);
        let store = Arc::new(
            CultCacheControllerWorkStore::open(directory.path().join("controller-work.cc")).unwrap(),
        );
        let port = Arc::new(SweepPort::new(|call, _| idle_round(call)));
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        assert_eq!(
            runner.step_in(jurisdiction).await.unwrap(),
            Some(crate::elaboration::ElaborationOutcome::NoPatch)
        );
        let (command_id, finished) = {
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 1);
            let (id, work) = journal.work.iter().next().unwrap();
            assert!(matches!(
                work,
                ControllerWork::Elaboration(ElaborationCheckpoint::NoPatch { .. })
            ));
            (*id, recorded_session(work))
        };
        let finished_bytes = row_payload(&store, command_id).unwrap();

        let before = mailbox.snapshot().await.unwrap();
        let other = if finished.lens == Lens::Numen {
            Lens::Patina
        } else {
            Lens::Numen
        };
        mailbox
            .submit_fixture(
                owner_command(&before, CommandBody::SetLensWeights { weights: only(other) }),
                &owner_caller(),
            )
            .await
            .unwrap();
        let after = mailbox.snapshot().await.unwrap();
        assert_eq!(after.boundaries, before.boundaries, "the owner's change moved the boundary");
        assert_ne!(after.last_commit_digest, Some(finished.ancestry.clone()));
        assert_eq!(after.lens_weights, only(other));

        assert_eq!(
            runner.step_in(jurisdiction).await.unwrap(),
            Some(crate::elaboration::ElaborationOutcome::NoPatch),
            "the finished row was not recognised as this answer's row"
        );
        assert_eq!(port.calls(), 1, "the finished session ran again");
        assert_eq!(store.journal.lock().unwrap().work.len(), 1);
        assert_eq!(row_payload(&store, command_id).unwrap(), finished_bytes);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A deficit session the model keeps getting wrong. After its first
    /// refusal, five clock ticks each move the ancestry and are each followed by
    /// a sweep; every sweep resumes the same session for one more round. The
    /// store holds one elaboration row throughout, and the provider was called
    /// once per sweep.
    #[tokio::test]
    async fn the_store_gains_no_orphan_per_commit() {
        let (directory, mailbox, task, _commons, _roads) =
            dead_end_world(crate::tests::stock_weights(), &[], Roots::Commons, 3).await;
        let port = Arc::new(SweepPort::new(|call, _| refused_round(call)));
        let store = Arc::new(
            CultCacheControllerWorkStore::open(directory.path().join("controller-work.cc")).unwrap(),
        );
        let runner = sweep_runner(&mailbox, port.clone(), store.clone());
        let mut results = vec![runner.sweep(pool(1), usize::MAX, &Focus::default()).await];
        for tick in 1..=5 {
            mailbox
                .submit_clock(CommandId::new(), TickMinutes::new(60).unwrap())
                .await
                .unwrap();
            results.push(runner.sweep(pool(1), usize::MAX, &Focus::default()).await);
            assert_eq!(port.calls(), tick + 1, "tick {tick}: one inference per sweep");
            // Past `MAX_REFUSALS` the session ends and its deficit id, which
            // moves with the ancestry, starts a new one; rows may grow then,
            // but only one session is ever in flight.
            assert!(
                store.elaboration_in_flight().await.unwrap().len() <= 1,
                "tick {tick}: an orphan session is in flight"
            );
            if tick < crate::elaboration::MAX_REFUSALS {
                assert_eq!(
                    store.journal.lock().unwrap().work.len(),
                    1,
                    "tick {tick}: the store gained a row"
                );
            }
        }
        // The sixth round is the last the budget allows; how that round ends
        // is not this test's subject.
        assert!(results[..5].iter().all(Result::is_ok), "{results:?}");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Rows shaped like real ones that answer something else are never adopted
    /// and never touched; the sweep builds a fresh session for its entry.
    /// - Another jurisdiction: the nested world's boundary, refused once under
    ///   the root the sweep does not claim it under.
    /// - Another world: a refused row from a second world, its answer and
    ///   jurisdiction set to this world's entry, copied into this world's store
    ///   through the raw backing store.
    /// - A finished session: a deficit `NoPatch` row from before a tick.
    #[tokio::test]
    async fn a_row_for_another_answer_is_not_adopted() {
        // Another jurisdiction.
        {
            let (directory, mailbox, task, _commons, _roads) = dead_end_world(
                crate::tests::stock_weights(),
                &["The Unwalked Road"],
                Roots::Nested,
                0,
            )
            .await;
            let snapshot = mailbox.snapshot().await.unwrap();
            let claimed = snapshot.scale_deficit[0].jurisdiction;
            let other = snapshot
                .scale_deficit
                .iter()
                .map(|row| row.jurisdiction)
                .find(|jurisdiction| *jurisdiction != claimed)
                .unwrap();
            let port = Arc::new(SweepPort::new(|call, request| {
                if answer_of(request).contains("The Unwalked Road") && call == 0 {
                    refused_round(call)
                } else {
                    idle_round(call)
                }
            }));
            let store = Arc::new(
                CultCacheControllerWorkStore::open(directory.path().join("controller-work.cc"))
                    .unwrap(),
            );
            let runner = sweep_runner(&mailbox, port.clone(), store.clone());
            assert_eq!(
                runner.step_in(other).await.unwrap(),
                Some(crate::elaboration::ElaborationOutcome::Rejected)
            );
            let other_id = *store.journal.lock().unwrap().work.keys().next().unwrap();
            let other_bytes = row_payload(&store, other_id).unwrap();

            runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
            assert_eq!(port.calls(), 2, "the entry built no fresh session");
            let journal = store.journal.lock().unwrap();
            assert_eq!(journal.work.len(), 2, "the other jurisdiction's row was adopted");
            let fresh = journal
                .work
                .iter()
                .find(|(id, _)| **id != other_id)
                .map(|(_, work)| recorded_session(work))
                .unwrap();
            assert_eq!(fresh.jurisdiction, claimed);
            drop(journal);
            assert_eq!(row_payload(&store, other_id).unwrap(), other_bytes, "the other row was touched");
            drop(runner);
            drop(mailbox);
            task.await.unwrap();
        }

        // Another world.
        {
            let (_elsewhere, foreign_mailbox, foreign_task, _, _) = dead_end_world(
                crate::tests::stock_weights(),
                &["The Unwalked Road"],
                Roots::Commons,
                0,
            )
            .await;
            let scratch = fresh_store();
            let foreign_runner = sweep_runner(
                &foreign_mailbox,
                Arc::new(SweepPort::new(|call, _| refused_round(call))),
                scratch.clone(),
            );
            foreign_runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
            drop(foreign_runner);
            drop(foreign_mailbox);
            foreign_task.await.unwrap();
            let ControllerWork::Elaboration(foreign) =
                scratch.work.lock().unwrap().values().next().unwrap().clone()
            else {
                unreachable!();
            };

            let (directory, mailbox, task, _commons, _roads) = dead_end_world(
                crate::tests::stock_weights(),
                &["The Unwalked Road"],
                Roots::Commons,
                0,
            )
            .await;
            let snapshot = mailbox.snapshot().await.unwrap();
            let ElaborationCheckpoint::ElaboratorInFlight {
                command_id,
                mut session,
                agent_prompt,
                refusals,
                completed,
                invocation,
            } = foreign
            else {
                panic!("the foreign refusal did not reopen its session");
            };
            let CausalBoundary::UnelaboratedDestination { scope, .. } = &snapshot.boundaries[0] else {
                panic!("the dead end is not an unelaborated destination");
            };
            assert_ne!(session.world_id, snapshot.world_id);
            session.jurisdiction = snapshot.scale_deficit[0].jurisdiction;
            session.answer = crate::PatchAnswer::Boundary(snapshot.boundaries[0].clone());
            session.answer_digest = scope.clone();
            let foreign = ElaborationCheckpoint::ElaboratorInFlight {
                command_id,
                session,
                agent_prompt,
                refusals,
                completed,
                invocation,
            };
            assert!(foreign.integrity_is_valid());
            let store = Arc::new(
                open_with_raw_row(
                    &directory,
                    "controller-work.cc",
                    &foreign,
                    CONTROLLER_WORK_ROW,
                    CONTROLLER_WORK_SCHEMA,
                )
                .expect("the copied row opens"),
            );
            let foreign_bytes = row_payload(&store, command_id).unwrap();
            let port = Arc::new(SweepPort::new(|call, _| idle_round(call)));
            let runner = sweep_runner(&mailbox, port.clone(), store.clone());
            runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
            assert_eq!(port.calls(), 1, "the entry built no fresh session");
            assert_eq!(store.journal.lock().unwrap().work.len(), 2, "the foreign row was adopted");
            assert_eq!(
                row_payload(&store, command_id).unwrap(),
                foreign_bytes,
                "the foreign row was touched"
            );
            drop(runner);
            drop(mailbox);
            task.await.unwrap();
        }

        // A finished session.
        {
            let (directory, mailbox, task, _commons, _roads) =
                dead_end_world(crate::tests::stock_weights(), &[], Roots::Commons, 3).await;
            let port = Arc::new(SweepPort::new(|call, _| idle_round(call)));
            let store = Arc::new(
                CultCacheControllerWorkStore::open(directory.path().join("controller-work.cc"))
                    .unwrap(),
            );
            let runner = sweep_runner(&mailbox, port.clone(), store.clone());
            runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
            let finished = {
                let journal = store.journal.lock().unwrap();
                let (id, work) = journal.work.iter().next().unwrap();
                assert!(matches!(
                    work,
                    ControllerWork::Elaboration(ElaborationCheckpoint::NoPatch { .. })
                ));
                *id
            };
            let finished_bytes = row_payload(&store, finished).unwrap();
            mailbox
                .submit_clock(CommandId::new(), TickMinutes::new(60).unwrap())
                .await
                .unwrap();
            runner.sweep(pool(1), usize::MAX, &Focus::default()).await.unwrap();
            assert_eq!(port.calls(), 2, "the finished row was adopted in place of a fresh session");
            assert_eq!(store.journal.lock().unwrap().work.len(), 2);
            assert_eq!(row_payload(&store, finished).unwrap(), finished_bytes);
            drop(runner);
            drop(mailbox);
            task.await.unwrap();
        }
    }

    /// A jurisdiction with no boundary and no deficit is the terminating
    /// condition, and it spends no inference.
    #[tokio::test]
    async fn soul_a_clean_jurisdiction_ends_the_loop_without_an_inference_call() {
        let (_directory, mailbox, task, commons, _road) = elaboration_mailbox().await;
        let store = Arc::new(RecordingWorkStore {
            persisted: Arc::new(AtomicBool::new(false)),
            work: Mutex::new(BTreeMap::new()),
        });
        let script = Arc::new(ElaborationScript {
            outputs: Mutex::new(Vec::new()),
            seen: Mutex::new(Vec::new()),
        });
        let runner = ElaborationRunner::new(
            ElaborationPort::new(mailbox.clone()),
            script.clone(),
            Arc::new(NullEvidenceSource),
            store.clone(),
            models().elaborator,
        );
        // The road's own subtree holds the road's boundary; a leaf with nothing
        // under it and no deficit row is clean.
        let outcome = runner.step_in(JurisdictionKey::Uncovered).await.unwrap();
        assert_eq!(
            outcome,
            None
        );
        assert!(script.seen.lock().unwrap().is_empty());
        assert!(store.work.lock().unwrap().is_empty());
        let _ = commons;

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The store refuses the version immediately before it, not merely some
    /// older one: `v7` is the bump this pass made and `v6` is what a store

    /// An active world with several non-human subjects standing in one room, so
    /// a cover has something to group.
    async fn active_cell_mailbox(
        controllers: Vec<NewController>,
    ) -> (tempfile::TempDir, WorldMailbox, tokio::task::JoinHandle<()>) {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let mut declarations = vec![Declaration::Entity(EntityDeclaration {
            handle: DraftHandle::new("commons"),
            label: "The Commons".into(),
            kind: EntityKind::Place,
            container: None,
            scale: None,
        })];
        for (index, controller) in controllers.into_iter().enumerate() {
            declarations.push(Declaration::Subject(SubjectDeclaration {
                handle: DraftHandle::new(&format!("subject{index}")),
                label: format!("Subject {index}"),
                kind: SubjectKind::Person,
                controller,
                affordances: kernel_speak_grant(),
                position: Some(Ref::Draft(DraftHandle::new("commons"))),
                import_key: None,
            }));
        }
        let creation = mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights: crate::tests::stock_weights(),
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Cover Fixture".into(),
                    brief: String::new(),
                    patch: WorldPatch {
                        declarations,
                        operations: Vec::new(),
                        evidence: Vec::new(),
                    },
                    scale_intent: WorldScaleIntentRef::default(),
                    grammar: None,
                    era: None,
                    detail_profile: None,
                },
                &authenticated,
            )
            .await
            .unwrap();
        let mut snapshot = mailbox.snapshot().await.unwrap();
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: creation.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);
        (directory, mailbox, task)
    }

    /// One cell holding every active subject, derived by the real scheduler
    /// rather than hand-built: a test that mints its own cell would prove the
    /// runner works on a partition the cover cannot produce.
    async fn one_group(mailbox: &WorldMailbox) -> Cell {
        let snapshot = mailbox.snapshot().await.unwrap();
        let graph = mailbox.agency_graph().await.unwrap();
        let cover = derive_cover(
            snapshot.world_id,
            TickIndex(snapshot.now.0 / 60),
            &snapshot.opportunities,
            &graph,
            CoverBudget {
                cells: 1,
                constituent_cap: 8,
                urgency_slots: 0,
            },
        );
        let [cell] = cover.cells.as_slice() else {
            panic!("a one-cell budget derived {} cells", cover.cells.len());
        };
        assert!(matches!(cell, Cell::Group { .. }), "the cell is not coarse");
        cell.clone()
    }

    fn grouped_runner(
        mailbox: &WorldMailbox,
        outputs: Vec<Result<InferenceOutput, InferenceFault>>,
    ) -> (ControllerRunner, Arc<RecordingWorkStore>) {
        let persisted = Arc::new(AtomicBool::new(true));
        let port = Arc::new(RecordingPort {
            outputs: Mutex::new(outputs),
            persisted_before_interpreter: persisted.clone(),
        });
        let store = Arc::new(RecordingWorkStore {
            persisted,
            work: Mutex::new(BTreeMap::new()),
        });
        (
            ControllerRunner::open(mailbox.clone(), port, store.clone(), models())
                .expect("the fixture ports open"),
            store,
        )
    }

    fn speak_call(call_id: &str, name: &str, text: &str) -> InferenceEvent {
        InferenceEvent::ToolCall {
            call_id: call_id.into(),
            name: name.into(),
            arguments: json!({ "text": text }).to_string(),
        }
    }

    /// Verification 20. One inference proposes for `c0`, names a handle outside
    /// the cell, and says nothing for the rest. The valid call commits under its
    /// own opportunity; the out-of-cell name produces a gap and reaches no
    /// mailbox; every handle that finished with no choice is refused as
    /// `CallUnattributed` and not declined, because the call that named no
    /// handle may have been meant for it.
    #[tokio::test]
    async fn soul_a_batched_turn_attributes_by_tool_identity_and_refuses_an_outside_handle() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        assert_eq!(cell.members().len(), 3);

        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![
                output(
                    vec![
                        speak_call("c0", "c0__speak", "Close the western span."),
                        speak_call("outside", "c7__speak", "I speak for someone else."),
                    ],
                    "grouped-one",
                ),
                output(
                    vec![InferenceEvent::Text("Nothing further.".into())],
                    "grouped-two",
                ),
            ],
        );
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert!(run.pending.is_none());
        assert_eq!(run.resolution, Resolution::Coarse { constituents: 3 });
        assert_eq!(run.submissions.len(), 1, "only the attributed call committed");
        assert_eq!(run.unattributed, vec!["c7__speak".to_owned()]);
        let first = cell.members()[0].subject;
        assert!(matches!(
            run.submissions
                .iter()
                .find(|entry| entry.subject == first)
                .map(|entry| &entry.submission),
            Some(SubmissionDisposition::Completed(_))
        ));
        assert_eq!(
            run.refused,
            cell.members()[1..]
                .iter()
                .map(|member| ConstituentRefusal {
                    subject: member.subject,
                    reason: ConstituentRefusalReason::CallUnattributed,
                })
                .collect::<Vec<_>>(),
            "a silent constituent was declined behind a call that named no handle"
        );
        assert!(
            run.needs
                .iter()
                .any(|need| need.detail.contains("c7__speak")),
            "the out-of-cell call left no gap: {:?}",
            run.needs
        );
        // Exactly one act was committed, by exactly one subject.
        let log = mailbox.operator_log().await.unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].speaker, first);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A resumed row is run for the cell the driver froze. The cell owns the
    /// member set: a member the row lacks is refused once as
    /// `RowDisagreesWithCell` wherever it stands in a three-member cell, and a
    /// row member the cell lacks is not run.
    #[tokio::test]
    async fn a_resumed_row_is_run_for_the_cell_and_refuses_the_member_it_lacks() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let Cell::Group { id, tick, members } = one_group(&mailbox).await else {
            panic!("the cell is not coarse")
        };
        let [m0, m1, m2] = [0, 1, 2].map(|index| members[index].clone());
        let group = |members: Vec<Constituent>| Cell::Group { id, tick, members };
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![output(
                vec![
                    speak_call("c0", "c0__speak", "Hold the bridge."),
                    InferenceEvent::ToolCall {
                        call_id: "c1".into(),
                        name: "c1__finish_without_proposal".into(),
                        arguments: "{}".into(),
                    },
                ],
                "row",
            )],
        );
        let subjects = |run: &GroupedRun| -> Vec<SubjectId> {
            run.submissions.iter().map(|entry| entry.subject).collect()
        };
        // The row is persisted for [m0, m2].
        let CellRun::Grouped(first) = runner
            .run_cell(&group(vec![m0.clone(), m2.clone()]))
            .await
            .unwrap()
        else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert_eq!(subjects(&first), vec![m0.subject, m2.subject]);
        let committed = mailbox.operator_log().await.unwrap().len();

        // The cell is [m0, m1, m2]: the member in the middle is the one refused.
        let CellRun::Grouped(second) = runner
            .run_cell(&group(vec![m0.clone(), m1.clone(), m2.clone()]))
            .await
            .unwrap()
        else {
            panic!("a resumed coarse cell did not run the grouped lane")
        };
        assert_eq!(
            second.refused,
            vec![ConstituentRefusal {
                subject: m1.subject,
                reason: ConstituentRefusalReason::RowDisagreesWithCell,
            }]
        );
        assert_eq!(subjects(&second), vec![m0.subject, m2.subject]);

        // The cell is [m2, m1]: m1 is refused, m2 runs, and m0 (in the row,
        // not in the cell) is neither run nor named.
        let CellRun::Grouped(third) = runner
            .run_cell(&group(vec![m2.clone(), m1.clone()]))
            .await
            .unwrap()
        else {
            panic!("a resumed coarse cell did not run the grouped lane")
        };
        assert_eq!(
            third.refused,
            vec![ConstituentRefusal {
                subject: m1.subject,
                reason: ConstituentRefusalReason::RowDisagreesWithCell,
            }]
        );
        assert_eq!(subjects(&third), vec![m2.subject]);
        assert_eq!(mailbox.operator_log().await.unwrap().len(), committed);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Every site that marks a member's own call undecodable refuses that
    /// member, for either handle; a well-formed `record_need` does not.
    #[tokio::test]
    async fn a_member_whose_own_call_cannot_be_decoded_is_refused_at_every_site() {
        let bad_speak = || InferenceEvent::ToolCall {
            call_id: "bad".into(),
            name: "c0__speak".into(),
            arguments: json!({ "text": 5 }).to_string(),
        };
        let call = |name: &str, arguments: &str| InferenceEvent::ToolCall {
            call_id: "bad".into(),
            name: name.into(),
            arguments: arguments.into(),
        };
        let sites: Vec<(&str, InferenceEvent, bool)> = vec![
            ("catalog arguments", bad_speak(), true),
            (
                "record_need arguments",
                call("c0__record_need", "not json at all"),
                true,
            ),
            (
                "finish_without_proposal arguments",
                call("c0__finish_without_proposal", "not json at all"),
                true,
            ),
            ("tool not offered", call("c0__teleport", "{}"), true),
            (
                "a well-formed record_need",
                call("c0__record_need", r#"{"detail":"no route"}"#),
                false,
            ),
        ];
        for (site, event, refuses) in sites {
            let (_directory, mailbox, task) = active_cell_mailbox(vec![
                NewController::OperationalAgent,
                NewController::OperationalAgent,
            ])
            .await;
            let cell = one_group(&mailbox).await;
            let (runner, _store) = grouped_runner(
                &mailbox,
                vec![
                    output(
                        vec![event, speak_call("c1", "c1__speak", "Hold the bridge.")],
                        "site-one",
                    ),
                    output(vec![InferenceEvent::Text("Nothing further.".into())], "site-two"),
                ],
            );
            let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
                panic!("a coarse cell did not run the grouped lane")
            };
            let (zero, one) = (cell.members()[0].subject, cell.members()[1].subject);
            if refuses {
                assert_eq!(
                    run.refused,
                    vec![ConstituentRefusal {
                        subject: zero,
                        reason: ConstituentRefusalReason::ProposalUndecodable,
                    }],
                    "{site}"
                );
                assert_eq!(run.submissions.len(), 1, "{site}");
                assert_eq!(run.submissions[0].subject, one, "{site}");
            } else {
                assert!(run.refused.is_empty(), "{site}: {:?}", run.refused);
                assert_eq!(run.submissions.len(), 2, "{site}");
                assert!(
                    run.needs.iter().any(|need| need.detail.contains("c0: no route")),
                    "{site}: the need was not recorded"
                );
            }
            drop(runner);
            drop(mailbox);
            task.await.unwrap();
        }
    }

    /// A call that names no handle is reported by tool name alone, and a
    /// member that finished with no choice behind it is refused, not
    /// declined; a member that decided to finish still declines.
    #[tokio::test]
    async fn a_call_naming_no_handle_is_reported_and_refuses_the_members_it_may_have_meant() {
        for finishes in [false, true] {
            let (_directory, mailbox, task) = active_cell_mailbox(vec![
                NewController::OperationalAgent,
                NewController::OperationalAgent,
            ])
            .await;
            let cell = one_group(&mailbox).await;
            let mut events = vec![
                speak_call("c0", "c0__speak", "Hold the bridge."),
                InferenceEvent::ToolCall {
                    call_id: "stray".into(),
                    name: "c9__speak".into(),
                    arguments: json!({ "text": "SENTINEL-ARGUMENT" }).to_string(),
                },
            ];
            if finishes {
                events.push(InferenceEvent::ToolCall {
                    call_id: "c1".into(),
                    name: "c1__finish_without_proposal".into(),
                    arguments: "{}".into(),
                });
            }
            let (runner, _store) = grouped_runner(
                &mailbox,
                vec![
                    output(events, "stray-one"),
                    output(vec![InferenceEvent::Text("Nothing further.".into())], "stray-two"),
                ],
            );
            let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
                panic!("a coarse cell did not run the grouped lane")
            };
            assert_eq!(run.unattributed, vec!["c9__speak".to_owned()]);
            assert!(
                !format!("{run:?}").contains("SENTINEL-ARGUMENT"),
                "the call's arguments were kept"
            );
            if finishes {
                assert!(run.refused.is_empty(), "{:?}", run.refused);
                assert_eq!(run.submissions.len(), 2);
            } else {
                assert_eq!(run.submissions.len(), 1);
                assert_eq!(
                    run.refused,
                    vec![ConstituentRefusal {
                        subject: cell.members()[1].subject,
                        reason: ConstituentRefusalReason::CallUnattributed,
                    }]
                );
            }
            drop(runner);
            drop(mailbox);
            task.await.unwrap();
        }
    }

    /// A grouped member that proposes nothing still has its turn recorded: it
    /// declines, and the kernel stamps `last_opportunity_at`, which is what
    /// takes its node off the wave planner's due list.
    #[tokio::test]
    async fn a_grouped_member_that_proposes_nothing_is_stamped_attended() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        assert!(mailbox.hierarchy().await.unwrap().last_attended.is_empty());
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![
                output(
                    vec![
                        speak_call("c0", "c0__speak", "Hold the bridge."),
                        InferenceEvent::ToolCall {
                            call_id: "c1".into(),
                            name: "c1__finish_without_proposal".into(),
                            arguments: "{}".into(),
                        },
                        InferenceEvent::ToolCall {
                            call_id: "c2".into(),
                            name: "c2__finish_without_proposal".into(),
                            arguments: "{}".into(),
                        },
                    ],
                    "silent-one",
                ),
                output(vec![InferenceEvent::Text("Nothing further.".into())], "silent-two"),
            ],
        );
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert!(run.refused.is_empty(), "{:?}", run.refused);
        assert_eq!(run.submissions.len(), 3);
        let attended = mailbox.hierarchy().await.unwrap().last_attended;
        for member in cell.members() {
            assert!(attended.contains_key(&member.subject), "a member was left due");
        }
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The call's arguments are not kept at all: only the name is.
    #[test]
    fn the_name_of_a_call_naming_no_handle_is_kept_and_its_arguments_are_not() {
        let mut fold = GroupedFold::new();
        grouped_tool_result(&[], &mut fold, "c9__speak", r#"{"text":"SENTINEL-ARGUMENT"}"#)
            .unwrap();
        assert_eq!(fold.unattributed, vec!["c9__speak".to_string()]);
    }

    /// Verification 20b. No spelling of a handle outside the cell decodes, and
    /// the index-to-subject mapping is scheduler-owned rather than
    /// model-supplied: a shared tool with a `subject` argument would be the
    /// forgeable shape.
    #[test]
    fn soul_no_out_of_cell_handle_has_a_decodable_spelling() {
        for name in [
            "c9__speak",
            "speak",
            "c__speak",
            "cx__speak",
            "c01__speak",
            "c-1__speak",
            "c 0__speak",
            "__speak",
        ] {
            assert_eq!(
                split_handle(name, 3),
                None,
                "`{name}` decoded to a handle inside a three-constituent cell"
            );
        }
        assert_eq!(split_handle("c0__speak", 3), Some((0, "speak")));
        assert_eq!(split_handle("c2__record_need", 3), Some((2, "record_need")));
        // In-cell but not granted: a handle, and still no proposal.
        assert_eq!(split_handle("c0__notgranted", 3), Some((0, "notgranted")));
    }

    /// A handle that names a tool it was not granted produces a gap, never a
    /// proposal.
    #[test]
    fn an_ungranted_tool_under_a_live_handle_is_a_gap() {
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let constituents = vec![ConstituentWork {
            subject: opportunity.scope.subject_id,
            opportunity: opportunity.clone(),
            granted: vec![speak_snapshot(opportunity.affordance_ids[0])],
            command_id: CommandId::new(),
        }];
        let completed = vec![
            InferenceOutput {
                events: vec![speak_call("call", "c0__notgranted", "Anything.")],
                receipt_digest: "sha256:grouped".into(),
                usage: None,
            },
            // The repair round the grouped budget buys. It calls nothing, so the
            // handle finishes silent.
            InferenceOutput {
                events: vec![InferenceEvent::Text("Nothing further.".into())],
                receipt_digest: "sha256:grouped-repair".into(),
                usage: None,
            },
        ];
        let GroupedLoopEvaluation::Complete { capture } =
            evaluate_grouped_loop("prompt", &constituents, &completed).unwrap()
        else {
            panic!("the round did not finalize")
        };
        assert!(capture.proposals.is_empty());
        assert_eq!(capture.needs.len(), 1);
    }

    /// Each constituent's view stays under its own handle. Nothing is unioned,
    /// nothing is deduplicated, and the detail path's prompt is untouched: a
    /// shared builder is how the singleton prompt drifts by one byte and every
    /// persisted checkpoint fails its request-shape check on resume.
    #[test]
    fn soul_partitioned_views_do_not_cross_labels() {
        let mine = "ONLY-MINE-TAG";
        let yours = "ONLY-YOURS-TAG";
        let views = [
            LabeledView {
                handle: "c0",
                identity: "Mara",
                typed_view: mine,
                tool_signatures: "c0__speak(text)",
            },
            LabeledView {
                handle: "c1",
                identity: "Iris",
                typed_view: yours,
                tool_signatures: "c1__speak(text)",
            },
        ];
        let prompt = build_grouped_agent_prompt(&GroupedAgentPrompt {
            views: &views,
            decision_pressure: "pressure",
            domain_guidance: "",
            step_budget: CELL_TOOL_STEP_BUDGET,
        });
        assert_eq!(prompt.matches(mine).count(), 1);
        assert_eq!(prompt.matches(yours).count(), 1);
        let blocks: Vec<&str> = prompt.split("### ").skip(1).collect();
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].contains(mine) && !blocks[0].contains(yours));
        assert!(blocks[1].contains(yours) && !blocks[1].contains(mine));

        // The detail path's tool names and signatures are unprefixed, and its
        // prompt has no handle blocks at all.
        let granted = vec![speak_snapshot(AffordanceId::issue())];
        assert_eq!(
            catalog_signatures("", &granted),
            "speak(text), record_need(detail), finish_without_proposal()"
        );
        let singleton = build_operational_agent_prompt(&OperationalAgentPrompt {
            identity: "Mara",
            typed_view: mine,
            available_tools: &catalog_signatures("", &granted),
            decision_pressure: "Choose whether this decision owner should speak now.",
            domain_guidance: "",
            step_budget: TOOL_STEP_BUDGET,
        });
        assert!(!singleton.contains("### c0"));
        assert!(!singleton.contains("c0__"));
        assert_eq!(
            catalog_signatures("c1__", &granted),
            "c1__speak(text), c1__record_need(detail), c1__finish_without_proposal()"
        );
    }

    /// A `NarrativePersona` grouped this tick is represented operationally at
    /// coarse resolution. The membrane is not weakened; it is not entered: one
    /// inference, no Projector, no Persona, no Interpreter, and no Persona turn
    /// receipt. Its controller, scope, and authority do not change, and the
    /// kernel cannot tell the difference.
    #[tokio::test]
    async fn soul_a_coarse_narrative_persona_keeps_its_controller_and_enters_no_membrane() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::NarrativePersona,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        let before = mailbox.snapshot().await.unwrap();
        for member in cell.members() {
            assert_eq!(
                member.opportunity.controller_mode,
                ControllerMode::NarrativePersona,
                "grouping changed a controller mode"
            );
        }

        // Exactly one output is supplied. A membrane turn would need three, and
        // the port panics when it runs dry.
        let (runner, store) = grouped_runner(
            &mailbox,
            vec![output(
                vec![
                    speak_call("c0", "c0__speak", "The hinge is flooding."),
                    InferenceEvent::ToolCall {
                        call_id: "c1".into(),
                        name: "c1__finish_without_proposal".into(),
                        arguments: "{}".into(),
                    },
                ],
                "coarse-narrative",
            )],
        );
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert!(run.pending.is_none());
        assert_eq!(run.submissions.len(), 2);

        // No Persona turn was minted, and the stored row is a grouped one.
        let rows = store.work.lock().unwrap().clone();
        assert_eq!(rows.len(), 1);
        let row = rows.values().next().unwrap().clone();
        assert!(matches!(row, ControllerWork::Grouped(_)));
        assert_eq!(row.resolution(), Resolution::Coarse { constituents: 2 });
        let encoded = serde_json::to_string(&row).unwrap();
        assert!(
            !encoded.contains("persona_turn"),
            "a coarse turn minted a receipt"
        );
        assert!(!encoded.contains("projector"));
        assert!(!encoded.contains("interpreter"));

        // Controller, mode, and scope are exactly what they were.
        let after = mailbox.snapshot().await.unwrap();
        for subject in &after.subjects {
            let was = before
                .subjects
                .iter()
                .find(|entry| entry.id == subject.id)
                .unwrap();
            assert_eq!(subject.controller_id, was.controller_id);
            assert_eq!(subject.controller_mode, was.controller_mode);
        }
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 1);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// A resumed cell re-derives the same command ids, so the kernel answers
    /// from its idempotency ledger instead of committing a second time. There is
    /// no persisted per-constituent outcome doing this job: the ledger already
    /// owns it.
    #[tokio::test]
    async fn soul_a_resumed_cell_re_derives_its_ids_and_commits_nothing_twice() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![output(
                vec![
                    speak_call("c0", "c0__speak", "Hold the bridge."),
                    InferenceEvent::ToolCall {
                        call_id: "c1".into(),
                        name: "c1__finish_without_proposal".into(),
                        arguments: "{}".into(),
                    },
                ],
                "grouped",
            )],
        );
        let CellRun::Grouped(first) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert_eq!(first.submissions.len(), 2);
        assert!(matches!(
            first.submissions[0].submission,
            SubmissionDisposition::Completed(_)
        ));
        assert!(matches!(
            first.submissions[1].submission,
            SubmissionDisposition::NoProposal(_)
        ));
        let committed = mailbox.operator_log().await.unwrap().len();
        assert_eq!(committed, 1);

        // The port has no outputs left: a second inference would panic. The
        // resumed row goes straight to submission, and every constituent's
        // derived id answers from the ledger.
        let CellRun::Grouped(second) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a resumed coarse cell did not run the grouped lane")
        };
        assert!(
            matches!(
                second.submissions[0].submission,
                SubmissionDisposition::PreviouslyConfirmed(_)
            ),
            "a resumed cell committed again: {:?}",
            second.submissions
        );
        assert!(matches!(
            second.submissions[1].submission,
            SubmissionDisposition::NoProposal(SubmitReceipt::AlreadyApplied(_))
        ));
        assert_eq!(mailbox.operator_log().await.unwrap().len(), committed);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The owner's room query over a real world: Iris and Mara share the
    /// commons, Otho stands alone in the vault.
    #[tokio::test]
    async fn co_located_lists_the_others_standing_in_the_same_place() {
        let (_directory, mailbox, _task, _stale, _mara, _a, _b) = persona_lane_world().await;
        let snapshot = mailbox.snapshot().await.unwrap();
        let by = |prefix: &str| {
            snapshot.subjects.iter().find(|subject| subject.label.starts_with(prefix)).unwrap().id
        };
        let (iris, mara, otho) = (by("Iris"), by("Mara"), by("Otho"));
        assert_eq!(snapshot.co_located(iris), vec![mara]);
        assert_eq!(snapshot.co_located(mara), vec![iris]);
        assert!(snapshot.co_located(otho).is_empty(), "Otho is alone in the vault");
        let mut room = vec![iris, mara];
        room.sort();
        assert_eq!(room.iter().filter(|id| snapshot.co_located(**id).len() == 1).count(), 2);
    }

    /// The Human is the player, not an onlooker: no human subject is ever listed.
    #[tokio::test]
    async fn co_located_never_lists_a_human_or_the_subject_itself() {
        let (_directory, _mailbox, _task, snapshot, human, _operational, _heard, _secret) =
            mixed_controller_world().await;
        let room = snapshot.co_located(human);
        assert!(!room.contains(&human));
        for id in &room {
            let mode = snapshot.subjects.iter().find(|subject| subject.id == *id).unwrap().controller_mode;
            assert_ne!(mode, Some(ControllerMode::Human));
        }
        assert!(!room.is_empty(), "the fixture's other subjects share the human's place");
    }

    /// Runs one Gestalt round over the named people of `persona_lane_world`,
    /// the scripted reply built from their handles in order.
    async fn gestalt_round(
        who: &[&str],
        reply: impl Fn(&[String]) -> String,
    ) -> (Vec<PersonaTurn>, String, Vec<SubjectId>) {
        let (_directory, mailbox, _task, _stale, _mara, _a, _b) = persona_lane_world().await;
        let snapshot = mailbox.snapshot().await.unwrap();
        let ids: Vec<SubjectId> = who
            .iter()
            .map(|prefix| snapshot.subjects.iter().find(|s| s.label.starts_with(prefix)).unwrap().id)
            .collect();
        let handles: Vec<String> = ids.iter().map(|id| handle_for(*id)).collect();
        let opportunities: Vec<DecisionOpportunity> = ids.iter().map(|id| opportunity_for(&snapshot, *id)).collect();
        let capturing = Arc::new(CapturingPort {
            prepared: Mutex::new(Vec::new()),
            outputs: Mutex::new(vec![output(vec![InferenceEvent::Text(reply(&handles))], "gestalt")]),
        });
        let lane = PersonaLane::new(
            ControllerPort::new(mailbox.clone()),
            capturing.clone(),
            "projector-model".into(),
            "persona-model".into(),
        )
        .unwrap();
        let turns = lane.gestalt(CommandId::new(), &opportunities).await.unwrap();
        let prompt = request_text(&capturing.prepared.lock().unwrap()[0]);
        (turns, prompt, ids)
    }

    /// Each section is the text between its handle's header line and the next
    /// handle's; a header whose label the model rewrote still splits; the prompt
    /// names every handle with its label.
    #[tokio::test]
    async fn gestalt_splits_the_reply_on_handles() {
        let (turns, prompt, ids) = gestalt_round(&["Iris", "Mara"], |h| {
            format!(
                "=== {}: Iris, renamed by the model ===\nIris counts the coins twice.\nShe frowns.\n=== {}: Mara at the rain gate ===\nMara laughs.",
                h[0], h[1]
            )
        })
        .await;
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].source_prose(), "Iris counts the coins twice.\nShe frowns.");
        assert_eq!(turns[1].source_prose(), "Mara laughs.");
        assert!(prompt.contains(&format!("=== {}: Iris in the tollhouse ===", handle_for(ids[0]))), "{prompt}");
        assert!(prompt.contains(&format!("=== {}: Mara at the rain gate ===", handle_for(ids[1]))), "{prompt}");
    }

    /// A person the reply leaves out, or who writes nothing, is silent.
    #[tokio::test]
    async fn gestalt_keeps_silent_for_a_missing_or_empty_section() {
        let (turns, _prompt, _ids) =
            gestalt_round(&["Iris", "Mara"], |h| format!("=== {}: Iris ===\n\n", h[0])).await;
        assert_eq!(turns[0].source_prose(), "Silent.");
        assert_eq!(turns[1].source_prose(), "Silent.");
    }

    /// The handle is the first 8 hex digits of the id's own text.
    #[tokio::test]
    async fn handle_for_is_eight_hex_digits_of_the_id() {
        let (_directory, mailbox, _task, _stale, mara, _a, _b) = persona_lane_world().await;
        let _ = mailbox;
        let handle = handle_for(mara);
        assert_eq!(handle.len(), 8);
        assert!(handle.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(crate::id_text(mara).replace('-', "").starts_with(&handle));
        assert_ne!(handle, "xyzzy");
    }

    /// Adjacency is a scheduler projection, not a subject view. Two subjects in
    /// one room are related through the kernel's own containment closure, which
    /// no union of `SubjectSnapshot`s could produce for a channel, and the
    /// result reaches `derive_cover` and nothing else: `run_cell` takes a
    /// `&Cell`, which holds no graph, so a controller organ that read adjacency
    /// would fail to compile.
    #[tokio::test]
    async fn soul_the_agency_graph_relates_co_located_subjects_and_reaches_no_prompt() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
            NewController::NarrativePersona,
        ])
        .await;
        let graph = mailbox.agency_graph().await.unwrap();
        assert_eq!(graph.subjects.len(), 3);
        assert_eq!(
            graph.edges.len(),
            3,
            "three subjects in one room are a clique"
        );
        for (one, other) in &graph.edges {
            assert!(one < other, "an edge is not canonicalised");
        }
        // Nothing about adjacency reaches a subject-facing surface: the typed
        // view a constituent is shown carries its own state and no neighbour's.
        let snapshot = mailbox.snapshot().await.unwrap();
        let selected = select_one(&snapshot, &snapshot.opportunities[0]).unwrap();
        let view = selected.typed_view().unwrap();
        for other in snapshot
            .subjects
            .iter()
            .filter(|subject| subject.id != selected.subject.id)
        {
            assert!(
                !view.contains(&other.label),
                "a typed view named a neighbour"
            );
        }

        drop(mailbox);
        task.await.unwrap();
    }

    /// A cell is not a transaction, and one inference does not buy N commits.
    ///
    /// Two co-located constituents both propose. The first commits; the second
    /// was reasoned from a scope its neighbour has since changed, and the kernel
    /// refuses it with `ScopeChanged` rather than committing a proposal whose
    /// binding no longer holds. The batch buys one inference, never one
    /// admission rule.
    ///
    /// This is the live cost of a connected cover: the cover groups subjects
    /// precisely because they are causally coupled, and coupled subjects
    /// contend for the same scope.
    #[tokio::test]
    async fn soul_a_second_act_in_one_cell_is_refused_rather_than_committed_on_a_stale_scope() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![output(
                vec![
                    speak_call("c0", "c0__speak", "The hinge is flooding."),
                    speak_call("c1", "c1__speak", "Then we close the span."),
                ],
                "two-acts",
            )],
        );
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert_eq!(run.submissions.len(), 1, "two acts committed from one cell");
        assert!(matches!(
            run.submissions[0].submission,
            SubmissionDisposition::Completed(_)
        ));
        assert_eq!(run.refused.len(), 1, "the refused act was not recorded");
        assert_eq!(run.refused[0].reason, ConstituentRefusalReason::ScopeChanged);
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 1);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The same fixture, with every subject standing in its own room. The
    /// agency graph relates none of them, so the cell that packs them together
    /// holds constituents that cannot change each other's scope.
    async fn apart_cell_mailbox(
        controllers: Vec<NewController>,
    ) -> (tempfile::TempDir, WorldMailbox, tokio::task::JoinHandle<()>) {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let mut declarations = Vec::new();
        for (index, controller) in controllers.into_iter().enumerate() {
            declarations.push(Declaration::Entity(EntityDeclaration {
                handle: DraftHandle::new(&format!("room{index}")),
                label: format!("Room {index}"),
                kind: EntityKind::Place,
                container: None,
                scale: None,
            }));
            declarations.push(Declaration::Subject(SubjectDeclaration {
                handle: DraftHandle::new(&format!("subject{index}")),
                label: format!("Subject {index}"),
                kind: SubjectKind::Person,
                controller,
                affordances: kernel_speak_grant(),
                position: Some(Ref::Draft(DraftHandle::new(&format!("room{index}")))),
                import_key: None,
            }));
        }
        let creation = mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights: crate::tests::stock_weights(),
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Apart Fixture".into(),
                    brief: String::new(),
                    patch: WorldPatch {
                        declarations,
                        operations: Vec::new(),
                        evidence: Vec::new(),
                    },
                    scale_intent: WorldScaleIntentRef::default(),
                    grammar: None,
                    era: None,
                    detail_profile: None,
                },
                &authenticated,
            )
            .await
            .unwrap();
        let mut snapshot = mailbox.snapshot().await.unwrap();
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: creation.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);
        (directory, mailbox, task)
    }

    /// The contention finding is a fact about coupling, not about grouping. Two
    /// constituents in separate rooms both propose from one inference and both
    /// commit: the refusal a coupled cell earns is not a per-cell quota, and it
    /// is not the world revision moving underneath the second submission.
    #[tokio::test]
    async fn soul_b_an_uncoupled_grouped_cell_commits_every_constituent() {
        let (_directory, mailbox, task) = apart_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let graph = mailbox.agency_graph().await.unwrap();
        assert!(
            graph.edges.is_empty(),
            "subjects in separate rooms were related: {:?}",
            graph.edges
        );
        let cell = one_group(&mailbox).await;
        assert_eq!(cell.members().len(), 2);

        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![output(
                vec![
                    speak_call("c0", "c0__speak", "The east hinge is dry."),
                    speak_call("c1", "c1__speak", "The west hinge is dry."),
                ],
                "two-uncoupled-acts",
            )],
        );
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert!(run.pending.is_none());
        assert_eq!(
            run.submissions.len(),
            2,
            "an uncoupled constituent was refused: {:?}",
            run.needs
        );
        for entry in &run.submissions {
            assert!(matches!(
                entry.submission,
                SubmissionDisposition::Completed(_)
            ));
        }
        assert!(run.needs.is_empty(), "{:?}", run.needs);
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 2);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The refusal a coupled cell earns is honest: the second constituent's
    /// scope digest really is different after its neighbour acted. A refusal
    /// that fired on a moved world revision rather than on a moved scope would
    /// leave this digest untouched.
    #[tokio::test]
    async fn soul_b_the_refused_constituent_bound_a_scope_that_really_changed() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        let second = cell.members()[1].subject;
        let digest_of = |snapshot: &WorldSnapshot, subject: SubjectId| {
            snapshot
                .opportunities
                .iter()
                .find(|entry| entry.scope.subject_id == subject)
                .map(|entry| entry.scope_digest.clone())
        };
        let before = digest_of(&mailbox.snapshot().await.unwrap(), second)
            .expect("the second constituent has an opportunity before the cell runs");

        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![output(
                vec![
                    speak_call("c0", "c0__speak", "The hinge is flooding."),
                    speak_call("c1", "c1__speak", "Then we close the span."),
                ],
                "coupled-acts",
            )],
        );
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert_eq!(run.submissions.len(), 1);
        assert_eq!(
            run.refused.iter().map(|entry| (entry.subject, entry.reason)).collect::<Vec<_>>(),
            vec![(second, ConstituentRefusalReason::ScopeChanged)]
        );

        let after = digest_of(&mailbox.snapshot().await.unwrap(), second)
            .expect("the refused constituent still has an opportunity");
        assert_ne!(
            before, after,
            "the refusal named a scope change that did not happen"
        );

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The other checkpoint's resume. A retryable fault leaves the row at
    /// `AgentInFlight` with nothing committed; the resumed run re-derives the
    /// same constituent ids from the persisted row, infers once, and commits
    /// once. Both grouped checkpoints therefore resume without a second commit.
    #[tokio::test]
    async fn soul_b_a_cell_resumed_from_agent_in_flight_commits_nothing_twice() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        let (runner, store) = grouped_runner(
            &mailbox,
            vec![
                Err(InferenceFault::retryable("the provider is busy")),
                output(
                    vec![
                        speak_call("c0", "c0__speak", "Hold the bridge."),
                        InferenceEvent::ToolCall {
                            call_id: "c1".into(),
                            name: "c1__finish_without_proposal".into(),
                            arguments: "{}".into(),
                        },
                    ],
                    "grouped-after-retry",
                ),
            ],
        );

        let CellRun::Grouped(first) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert!(
            first.pending.is_some(),
            "a retryable fault did not park the cell"
        );
        assert!(first.submissions.is_empty());
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 0);

        let parked = store.work.lock().unwrap().values().next().unwrap().clone();
        let ControllerWork::Grouped(GroupedCheckpoint::AgentInFlight { constituents, .. }) =
            &parked
        else {
            panic!("the parked row is not an in-flight grouped checkpoint: {parked:?}")
        };
        let parked_ids: Vec<CommandId> = constituents
            .iter()
            .map(|constituent| constituent.command_id)
            .collect();

        let CellRun::Grouped(second) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a resumed coarse cell did not run the grouped lane")
        };
        assert!(second.pending.is_none());
        assert_eq!(second.submissions.len(), 2);
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 1);

        let resumed = store.work.lock().unwrap().values().next().unwrap().clone();
        let ControllerWork::Grouped(GroupedCheckpoint::Submitting { constituents, .. }) = &resumed
        else {
            panic!("the resumed row did not reach submission: {resumed:?}")
        };
        assert_eq!(
            parked_ids,
            constituents
                .iter()
                .map(|constituent| constituent.command_id)
                .collect::<Vec<_>>(),
            "a resumed cell derived different constituent ids"
        );

        // A third pass has no inference left: it must answer from the ledger.
        let CellRun::Grouped(third) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a twice-resumed coarse cell did not run the grouped lane")
        };
        assert!(matches!(
            third.submissions[0].submission,
            SubmissionDisposition::PreviouslyConfirmed(_)
        ));
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 1);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The replay half of the grouped-tick verification. A coarse cell reaches
    /// the kernel as ordinary one-opportunity submissions, so the store it
    /// leaves must replay from genesis to the same digest and the same events.
    /// If a cell were a command shape, this is where it would show.
    #[tokio::test]
    async fn soul_b_a_grouped_tick_replays_to_an_identical_state_digest() {
        let (directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
            NewController::NarrativePersona,
        ])
        .await;
        let path = directory.path().join("world.cc");
        let cell = one_group(&mailbox).await;
        assert_eq!(cell.members().len(), 3);
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![
                output(
                    vec![
                        speak_call("c0", "c0__speak", "The hinge is flooding."),
                        speak_call("outside", "c9__speak", "I speak for someone else."),
                    ],
                    "replay-one",
                ),
                output(
                    vec![InferenceEvent::Text("Nothing further.".into())],
                    "replay-two",
                ),
            ],
        );
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert!(run.pending.is_none());
        assert_eq!(run.submissions.len(), 1);
        assert_eq!(run.refused.len(), 2);

        let live = mailbox.snapshot().await.unwrap();
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 1);
        drop(runner);
        drop(mailbox);
        task.await.unwrap();

        let replayed =
            crate::WorldKernel::open(&path, live.world_id).expect("the world store replays");
        assert_eq!(
            replayed.state.state_digest, live.state_digest,
            "a grouped tick did not replay to the same digest"
        );
        assert_eq!(replayed.state.revision, live.revision);
        // The event sequence, not just its digest: a replay that agreed on a
        // digest while disagreeing on what happened would be a worse bug.
        let events = serde_json::to_string(&replayed.state.events).unwrap();
        assert!(events.contains("The hinge is flooding."));
        for forbidden in ["cell-act", "cell-work", "c0__", "constituent", "resolution"] {
            assert!(
                !events.contains(forbidden),
                "the replayed event sequence names `{forbidden}`"
            );
        }
        // A second open is the same open: replay is a function of the store.
        let expected = replayed.state.clone();
        drop(replayed);
        let again = crate::WorldKernel::open(&path, live.world_id)
            .expect("the world store replays twice");
        assert_eq!(again.state, expected);
    }

    /// The cover is derived and disposable. Nothing the kernel persists or
    /// hands out names a cell, a handle, or a resolution: the only durable
    /// trace is the controller-work row, whose custody is separate from world
    /// custody.
    #[tokio::test]
    async fn soul_a_cell_leaves_no_trace_in_world_state() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![output(
                vec![
                    speak_call("c0", "c0__speak", "Hold the bridge."),
                    InferenceEvent::ToolCall {
                        call_id: "c1".into(),
                        name: "c1__finish_without_proposal".into(),
                        arguments: "{}".into(),
                    },
                ],
                "grouped",
            )],
        );
        runner.run_cell(&cell).await.unwrap();

        let snapshot = mailbox.snapshot().await.unwrap();
        for opportunity in &snapshot.opportunities {
            let encoded = serde_json::to_string(opportunity).unwrap();
            for forbidden in ["cell", "resolution", "constituent", "handle"] {
                assert!(
                    !encoded.contains(forbidden),
                    "an opportunity carries `{forbidden}`"
                );
            }
        }
        assert!(
            !serde_json::to_string(&snapshot.state_digest)
                .unwrap()
                .is_empty()
        );

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }
    /// written before it holds.
    #[test]
    fn soul_a_controller_work_row_from_v7_is_refused_at_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("controller-work.cc");
        let command_id = CommandId::new();
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let work = operational_in_flight(
            command_id,
            &opportunity,
            "Hold the bridge.",
            "operational-model",
            vec![],
        );
        {
            let mut store = OwnedRedbMessagePackBackingStore::new(&path).unwrap();
            store
                .push(&CultCacheEnvelope {
                    key: store_key(command_id).unwrap(),
                    r#type: "controller_work.v7".into(),
                    payload: rmp_serde::to_vec_named(&work).unwrap(),
                    stored_at: Utc::now().to_rfc3339(),
                    schema_id: Some("ghostlight.controller_work.v7".into()),
                })
                .unwrap();
        }
        let Err(error) = CultCacheControllerWorkStore::open(&path) else {
            panic!("a v7 row was accepted by the v9 store");
        };
        assert!(matches!(error, ControllerWorkStoreError::Fault { .. }));
    }

    /// The custody discriminator names the lane, and `Uncertain` round-trips
    /// through the probe with the authoring lane's own name rather than a
    /// subject's control mode.
    #[test]
    fn soul_controller_work_custody_names_the_authoring_lane() {
        let command_id = CommandId::new();
        let uncertain = ControllerWorkCustody::Uncertain {
            command_id,
            lane: WorkLane::Elaboration,
        };
        assert_eq!(
            uncertain,
            ControllerWorkCustody::Uncertain {
                command_id,
                lane: WorkLane::Elaboration,
            }
        );
        assert_ne!(
            uncertain,
            ControllerWorkCustody::Uncertain {
                command_id,
                lane: WorkLane::Operational,
            }
        );
        assert_ne!(
            ControllerWorkCustody::Owned {
                narrative_commands: 0,
                operational_commands: 0,
                elaboration_commands: 1,
                seed_commands: 0,
            },
            ControllerWorkCustody::Owned {
                narrative_commands: 0,
                operational_commands: 1,
                elaboration_commands: 0,
                seed_commands: 0,
            }
        );
    }

    // ---- The seed lane ---------------------------------------------------

    struct SeedFixture {
        _directory: tempfile::TempDir,
        mailbox: WorldMailbox,
        task: tokio::task::JoinHandle<()>,
        owner: PrincipalId,
        principal: crate::VerifiedPrincipalEvidence,
        sere: EntityId,
        speak: AffordanceId,
    }

    /// A Draft world with an authored scale intent: persons wanted in the Low
    /// Sere, none alive yet, plus the owner's own subject standing in the
    /// commons, which no declared root covers.
    async fn seed_mailbox(target: u32) -> SeedFixture {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("seed-owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights: crate::tests::stock_weights(),
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Seed Fixture".into(),
                    brief: String::new(),
                    patch: WorldPatch {
                        declarations: vec![
                            Declaration::Entity(EntityDeclaration {
                                handle: DraftHandle::new("commons"),
                                label: "The Commons".into(),
                                kind: EntityKind::Place,
                                container: None,
                                scale: None,
                            }),
                            Declaration::Entity(EntityDeclaration {
                                handle: DraftHandle::new("sere"),
                                label: "The Low Sere".into(),
                                kind: EntityKind::Place,
                                container: None,
                                scale: None,
                            }),
                            Declaration::Subject(SubjectDeclaration {
                                handle: DraftHandle::new("first-person"),
                                label: "The Owner".into(),
                                kind: SubjectKind::Person,
                                controller: NewController::Human {
                                    principal: owner.clone(),
                                },
                                affordances: kernel_speak_grant(),
                                position: Some(Ref::Draft(DraftHandle::new("commons"))),
                                import_key: None,
                            }),
                        ],
                        operations: Vec::new(),
                        evidence: Vec::new(),
                    },
                    scale_intent: WorldScaleIntentRef {
                        targets: BTreeMap::from([(SubjectKind::Person, target)]),
                        jurisdictions: BTreeMap::from([(DraftHandle::new("sere"), 1000)]),
                    },
                    grammar: None,
                    era: None,
                    detail_profile: None,
                },
                &authenticated,
            )
            .await
            .unwrap();
        let snapshot = mailbox.snapshot().await.unwrap();
        assert_eq!(snapshot.phase, WorldPhase::Draft);
        let sere = snapshot
            .places
            .iter()
            .find(|place| place.label == "The Low Sere")
            .expect("the declared root")
            .id;
        let speak = snapshot
            .affordances
            .iter()
            .find(|entry| entry.entry.kind.0 == "speak")
            .expect("the kernel Speak entry")
            .id;
        SeedFixture {
            _directory: directory,
            mailbox,
            task,
            owner,
            principal: crate::VerifiedPrincipalEvidence::fixture(
                "seed-owner",
                Utc::now() + chrono::Duration::hours(1),
            ),
            sere,
            speak,
        }
    }

    fn seed_port(fixture: &SeedFixture) -> SeedPort {
        SeedPort::new(fixture.mailbox.clone(), fixture.principal.clone())
    }

    /// One session that declares `handles.len()` persons who qualify: a
    /// controller, the granted Speak entry, a position inside the root, and a
    /// personal goal each.
    fn author_persons(
        receipt: &str,
        root: EntityId,
        speak: AffordanceId,
        handles: &[&str],
    ) -> Result<InferenceOutput, InferenceFault> {
        author_across(receipt, speak, &[(root, handles)])
    }

    /// The same, over more than one jurisdiction root in one patch.
    fn author_across(
        receipt: &str,
        speak: AffordanceId,
        groups: &[(EntityId, &[&str])],
    ) -> Result<InferenceOutput, InferenceFault> {
        let entry = serde_json::to_value(speak).unwrap();
        let mut calls: Vec<(&str, Value)> = Vec::new();
        let first = groups
            .first()
            .and_then(|(_, handles)| handles.first().copied());
        for (root, handles) in groups {
            author_group(&mut calls, *root, &entry, handles, first);
        }
        calls.push(("submit", json!({})));
        tool_round(calls, receipt)
    }

    fn author_group(
        calls: &mut Vec<(&'static str, Value)>,
        root: EntityId,
        entry: &Value,
        handles: &[&str],
        owed: Option<&str>,
    ) {
        let place = serde_json::to_value(root).unwrap();
        for (index, handle) in handles.iter().enumerate() {
            calls.push((
                "declare_subject",
                json!({
                    "handle": handle,
                    "label": format!("Sere {handle}"),
                    "kind": "person",
                    "controller": {"type": "narrative_persona"},
                    "affordances": [{"ref": "existing", "value": entry}],
                    "position": {"ref": "existing", "value": place},
                }),
            ));
            calls.push((
                "create_commitment",
                json!({
                    "subject": {"ref": "draft", "value": handle},
                    "counterparty": null,
                    "kind": "goal",
                    "due": 600,
                    "period": null,
                    "checks": [],
                    "statement": "Keep the cistern gate turning through the dry season.",
                }),
            ));
            // Everyone after the first owes the first something. That is what
            // leaves the Active elaborator a `MissingStructure` boundary to
            // answer; a goal cannot, because a goal carrying a counterparty is
            // refused with `GoalWithCounterparty`.
            if let Some(owed) = owed.filter(|owed| owed != handle) {
                let _ = index;
                calls.push((
                    "create_commitment",
                    json!({
                        "subject": {"ref": "draft", "value": handle},
                        "counterparty": {"ref": "draft", "value": owed},
                        "kind": "obligation",
                        "due": 900,
                        "period": null,
                        "checks": [],
                        "statement": "Two jars of cistern water, carried up before the gate closes.",
                    }),
                ));
            }
        }
    }

    fn fresh_store() -> Arc<RecordingWorkStore> {
        Arc::new(RecordingWorkStore {
            persisted: Arc::new(AtomicBool::new(false)),
            work: Mutex::new(BTreeMap::new()),
        })
    }

    fn seed_script(rounds: Vec<Result<InferenceOutput, InferenceFault>>) -> Arc<ElaborationScript> {
        Arc::new(ElaborationScript {
            outputs: Mutex::new(rounds),
            seen: Mutex::new(Vec::new()),
        })
    }

    /// A fixture Vault that hands back exactly what it was built with, so a
    /// citation test can name a reference inside and outside the retrieved set
    /// without a filesystem.
    struct FixtureVault {
        receipts: Vec<EvidenceReceipt>,
    }

    #[async_trait]
    impl EvidenceSource for FixtureVault {
        async fn retrieve(
            &self,
            _query: &EvidenceQuery,
        ) -> Result<Vec<EvidenceReceipt>, EvidenceError> {
            Ok(self.receipts.clone())
        }
    }

    fn seed_runner(
        fixture: &SeedFixture,
        script: Arc<ElaborationScript>,
        store: Arc<RecordingWorkStore>,
        evidence: Arc<dyn EvidenceSource>,
    ) -> SeedRunner {
        SeedRunner::new(
            seed_port(fixture),
            script,
            evidence,
            store,
            models().elaborator,
            None,
        )
    }

    fn root_deficit(snapshot: &WorldSnapshot, root: EntityId) -> u32 {
        snapshot
            .scale_deficit
            .iter()
            .find(|row| row.jurisdiction == JurisdictionKey::PlaceSubtree(root))
            .map_or(0, |row| row.deficit)
    }

    /// A vault far larger than any request can carry seeds within the
    /// connector's bounds: the seed reads a bounded excerpt of each of a bounded
    /// number of notes, however many notes or bytes the vault holds.
    #[tokio::test]
    async fn a_seed_over_a_large_vault_asks_within_the_connector_bounds() {
        let fixture = seed_mailbox(6).await;
        let vault = tempfile::tempdir().unwrap();
        for index in 0..60 {
            std::fs::write(
                vault.path().join(format!("The Low Sere {index}.md")),
                "the low sere, the rain gate and the digger ".repeat(7_000),
            )
            .unwrap();
        }
        let snapshot = crate::vault::VaultSnapshot::build(&crate::vault::VaultProfile {
            name: "large".into(),
            root: vault.path().to_path_buf(),
            ..Default::default()
        })
        .unwrap();
        let evidence = crate::vault::VaultEvidenceSource::from_snapshot(&snapshot, "", &[]).unwrap();
        let script = seed_script(vec![tool_round(vec![], "round-0")]);
        let runner = seed_runner(&fixture, script.clone(), fresh_store(), Arc::new(evidence));
        runner.step().await.unwrap();
        let seen = script.seen.lock().unwrap();
        let sent = serde_json::to_vec(&seen[0]).unwrap().len();
        assert!(sent > 8_000, "the vault's evidence reached the request ({sent} bytes)");
        assert!(
            sent < crate::sdk_inference::MAX_SIDECAR_FRAME_BYTES / 4,
            "a seed request over a vault of 18 MB stays far under the frame bound ({sent} bytes)"
        );
    }

    /// Spec test 4. One session commits one Draft patch as the owner's own act,
    /// and every subject it declared qualifies.
    #[tokio::test]
    async fn a_seed_session_commits_a_draft_patch_as_the_owner() {
        let fixture = seed_mailbox(6).await;
        let before = fixture.mailbox.snapshot().await.unwrap();
        let runner = seed_runner(
            &fixture,
            seed_script(vec![author_persons(
                "seed-round-zero",
                fixture.sere,
                fixture.speak,
                &["digger", "warden"],
            )]),
            fresh_store(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.step().await.unwrap(), SeedOutcome::Committed);

        let after = fixture.mailbox.snapshot().await.unwrap();
        assert_eq!(after.revision, before.revision + 1);
        assert_eq!(after.phase, WorldPhase::Draft, "a seed never activates");
        for label in ["Sere digger", "Sere warden"] {
            let subject = after
                .subjects
                .iter()
                .find(|subject| subject.label == label)
                .expect("the declared subject");
            assert!(subject.controller_id.is_some());
            assert!(!subject.affordances.is_empty());
            assert_eq!(subject.position, Some(fixture.sere));
            assert!(
                subject
                    .commitments
                    .iter()
                    .any(|held| held.kind == CommitmentKind::Goal)
            );
            assert!(subject.qualified, "{label} does not reduce the deficit");
        }
        assert_eq!(root_deficit(&after, fixture.sere), 4);

        // The commit is the owner's own act, and that is not a convention: the
        // only unconfined Draft author is `Principal(owner)`, so a port built
        // on anyone else's evidence is refused by the reducer.
        let stranger = SeedPort::new(
            fixture.mailbox.clone(),
            crate::VerifiedPrincipalEvidence::fixture(
                "not-the-owner",
                Utc::now() + chrono::Duration::hours(1),
            ),
        );
        let refused = stranger
            .submit_seed(
                CommandId::new(),
                after.world_id,
                WorldPatch {
                    declarations: vec![Declaration::Entity(EntityDeclaration {
                        handle: DraftHandle::new("shed"),
                        label: "A Shed".into(),
                        kind: EntityKind::Place,
                        container: None,
                        scale: None,
                    })],
                    operations: Vec::new(),
                    evidence: Vec::new(),
                },
            )
            .await;
        assert!(
            matches!(
                refused,
                Err(MailboxError::Kernel(KernelError::Unauthorized))
            ),
            "{refused:?}"
        );
        drop(stranger);

        drop(runner);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Spec test 5. Termination is derived: the deficit falls as patches land
    /// and the sweep stops at zero without spending a further inference call.
    #[tokio::test]
    async fn the_deficit_falls_as_patches_land_and_the_sweep_stops_at_zero() {
        let fixture = seed_mailbox(6).await;
        assert_eq!(
            root_deficit(&fixture.mailbox.snapshot().await.unwrap(), fixture.sere),
            6
        );
        let scripted = seed_script(vec![
            author_persons("r0", fixture.sere, fixture.speak, &["a1", "a2"]),
            author_persons("r1", fixture.sere, fixture.speak, &["b1", "b2"]),
            author_persons("r2", fixture.sere, fixture.speak, &["c1", "c2"]),
        ]);
        let runner = seed_runner(
            &fixture,
            scripted.clone(),
            fresh_store(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.sweep(pool(1), 8).await.unwrap(), SeedOutcome::Clean);
        assert_eq!(
            root_deficit(&fixture.mailbox.snapshot().await.unwrap(), fixture.sere),
            0
        );
        assert_eq!(
            scripted.seen.lock().unwrap().len(),
            3,
            "the fourth step is clean and must spend nothing"
        );

        drop(runner);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Spec test 6. A commit that does not strictly lower its row is a fixed
    /// point, not a retry.
    #[tokio::test]
    async fn a_committed_patch_that_does_not_move_the_deficit_stops_the_row() {
        let fixture = seed_mailbox(6).await;
        let scripted = seed_script(vec![tool_round(
            vec![
                (
                    "declare_place",
                    json!({"handle": "shed", "label": "A Shed", "container": null}),
                ),
                ("submit", json!({})),
            ],
            "r0",
        )]);
        let runner = seed_runner(
            &fixture,
            scripted.clone(),
            fresh_store(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.sweep(pool(1), 4).await.unwrap(), SeedOutcome::NoProgress);
        assert_eq!(
            scripted.seen.lock().unwrap().len(),
            1,
            "a fixed point spun against the endpoint"
        );

        drop(runner);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Spec test 7. Seeding is Draft's lane, refused twice: the runner's own
    /// phase gate spends nothing, and `SeedPort::submit_seed` refuses the
    /// submission directly, because it takes its own snapshot and refuses
    /// outright once the phase has moved off Draft — before it ever asks what
    /// the patch declares.
    #[tokio::test]
    async fn a_seed_patch_cannot_be_admitted_in_active_by_the_seed_lane() {
        let fixture = seed_mailbox(6).await;
        let mut snapshot = fixture.mailbox.snapshot().await.unwrap();
        let authenticated =
            AuthenticatedCaller::fixture(CallerId::Principal(fixture.owner.clone()));
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            fixture
                .mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: snapshot.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(fixture.owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = fixture.mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);

        let store = fresh_store();
        let scripted = seed_script(vec![author_persons(
            "r0",
            fixture.sere,
            fixture.speak,
            &["late"],
        )]);
        let runner = seed_runner(
            &fixture,
            scripted.clone(),
            store.clone(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.step().await.unwrap(), SeedOutcome::NotDraft);
        assert!(scripted.seen.lock().unwrap().is_empty());
        assert!(store.work.lock().unwrap().is_empty());

        let refused = seed_port(&fixture)
            .submit_seed(
                CommandId::new(),
                snapshot.world_id,
                WorldPatch {
                    declarations: vec![Declaration::Entity(EntityDeclaration {
                        handle: DraftHandle::new("shed"),
                        label: "A Shed".into(),
                        kind: EntityKind::Place,
                        container: None,
                        scale: None,
                    })],
                    operations: Vec::new(),
                    evidence: Vec::new(),
                },
            )
            .await;
        assert!(
            matches!(
                refused,
                Err(MailboxError::Kernel(KernelError::WrongPhase {
                    expected: WorldPhase::Draft,
                    actual: WorldPhase::Active,
                }))
            ),
            "{refused:?}"
        );

        drop(runner);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Spec test 8. `SeedPort` has two methods. Approve, activate, the clock,
    /// the operator log, and the agency graph are not among them, so reaching
    /// for one fails to compile rather than failing a test; what runs here is
    /// the other half — the body is hardcoded, so the lane cannot express any
    /// command but an unanswered `AdmitPatch`, and a commit through it moves
    /// neither the phase, nor the approvals, nor the clock.
    #[tokio::test]
    async fn the_seed_lane_cannot_approve_or_activate() {
        let fixture = seed_mailbox(6).await;
        let port = seed_port(&fixture);
        let snapshot = port.snapshot().await.unwrap();
        assert_eq!(snapshot.phase, WorldPhase::Draft);
        assert!(snapshot.draft_approvals.is_empty());

        port.submit_seed(
            CommandId::new(),
            snapshot.world_id,
            WorldPatch {
                declarations: vec![Declaration::Entity(EntityDeclaration {
                    handle: DraftHandle::new("shed"),
                    label: "A Shed".into(),
                    kind: EntityKind::Place,
                    container: None,
                    scale: None,
                })],
                operations: Vec::new(),
                evidence: Vec::new(),
            },
        )
        .await
        .unwrap();
        let after = port.snapshot().await.unwrap();
        assert_eq!(after.revision, snapshot.revision + 1);
        assert_eq!(after.phase, WorldPhase::Draft);
        assert!(after.draft_approvals.is_empty());
        assert_eq!(after.now, snapshot.now, "the lane moved the clock");

        drop(port);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Spec test 9. Provenance's owner is the runner. A citation outside the
    /// round's retrieved set is dropped before the kernel sees it, so the
    /// canonical fact that named it is refused; the same fact citing a
    /// reference the Vault did return commits.
    #[tokio::test]
    async fn a_citation_outside_the_retrieved_set_is_dropped_and_an_uncited_fact_is_refused() {
        let retrieved = EvidenceReceipt {
            reference: EvidenceRef::new("Public/Places/Low Sere.md"),
            excerpt: "The sere runs dry nine months a year.".into(),
            source: "Low Sere".into(),
        };
        let fact = |reference: &str| {
            tool_round(
                vec![
                    (
                        "declare_fact",
                        json!({
                            "handle": "dry",
                            "label": "The Dry Season",
                            "statement": "The sere runs dry nine months a year.",
                            "standing": {"standing": "canonical", "evidence": reference},
                        }),
                    ),
                    ("submit", json!({})),
                ],
                "r0",
            )
        };

        let forged = seed_mailbox(6).await;
        let before = forged.mailbox.snapshot().await.unwrap().revision;
        let refused = seed_runner(
            &forged,
            seed_script(vec![fact("Public/Places/Nowhere.md")]),
            fresh_store(),
            Arc::new(FixtureVault {
                receipts: vec![retrieved.clone()],
            }),
        );
        assert_eq!(refused.step().await.unwrap(), SeedOutcome::Rejected);
        assert_eq!(
            forged.mailbox.snapshot().await.unwrap().revision,
            before,
            "a forged citation minted canon"
        );
        drop(refused);
        drop(forged.mailbox);
        forged.task.await.unwrap();

        let cited = seed_mailbox(6).await;
        let before = cited.mailbox.snapshot().await.unwrap().revision;
        let admitted = seed_runner(
            &cited,
            seed_script(vec![fact("Public/Places/Low Sere.md")]),
            fresh_store(),
            Arc::new(FixtureVault {
                receipts: vec![retrieved],
            }),
        );
        // It commits; it declares nobody alive, so the row does not move and
        // the outcome is the honest fixed point rather than a rejection.
        assert_eq!(admitted.step().await.unwrap(), SeedOutcome::NoProgress);
        assert_eq!(
            cited.mailbox.snapshot().await.unwrap().revision,
            before + 1,
            "the cited fact was refused"
        );
        drop(admitted);
        drop(cited.mailbox);
        cited.task.await.unwrap();
    }

    /// Spec test 10. A rejection reopens the same derived id with the kernel's
    /// complete mismatch set, and a fresh runner over the same store resumes it
    /// rather than opening a second session.
    #[tokio::test]
    async fn a_seed_session_resumes_its_checkpoint_under_the_same_derived_id() {
        let fixture = seed_mailbox(6).await;
        let store = fresh_store();
        let entry = serde_json::to_value(fixture.speak).unwrap();
        let scripted = seed_script(vec![
            // A subject standing in a handle nothing declares.
            tool_round(
                vec![
                    (
                        "declare_subject",
                        json!({
                            "handle": "digger",
                            "label": "Sere digger",
                            "kind": "person",
                            "controller": {"type": "narrative_persona"},
                            "affordances": [{"ref": "existing", "value": entry}],
                            "position": {"ref": "draft", "value": "nowhere"},
                        }),
                    ),
                    ("submit", json!({})),
                ],
                "r0",
            ),
            author_persons("r1", fixture.sere, fixture.speak, &["digger"]),
        ]);
        let first = seed_runner(
            &fixture,
            scripted.clone(),
            store.clone(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(first.step().await.unwrap(), SeedOutcome::Rejected);
        drop(first);

        let (command_id, prompt, input) = {
            let stored = store.work.lock().unwrap();
            assert_eq!(stored.len(), 1, "one session, one row");
            let ControllerWork::Seed(SeedCheckpoint::SeedInFlight {
                command_id,
                refusals,
                agent_prompt,
                completed,
                invocation,
                ..
            }) = stored.values().next().unwrap().clone()
            else {
                panic!("the rejection did not reopen the session for repair");
            };
            assert_eq!(refusals.len(), 1, "one refusal reopens the session");
            assert!(!refusals[0].mismatches.is_empty(), "the repair set is empty");
            assert_eq!(completed.len(), 1, "the refused round was not kept");
            (
                command_id,
                agent_prompt,
                serde_json::to_string(&invocation.invocation.request.input).unwrap(),
            )
        };
        assert!(
            input.contains("The world refused the patch you submitted"),
            "{input}"
        );
        assert!(prompt.contains("You are seeding a world before it opens"));
        assert!(prompt.contains("holds a goal commitment"));

        let second = seed_runner(
            &fixture,
            scripted,
            store.clone(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(second.step().await.unwrap(), SeedOutcome::Committed);
        {
            let stored = store.work.lock().unwrap();
            assert_eq!(stored.len(), 1, "the resume opened a second row");
            assert_eq!(stored.values().next().unwrap().command_id(), command_id);
        }

        drop(second);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Spec test 16. A v9 row is refused at open beside the pinned v8 and v7
    /// refusals; a seed checkpoint written over another lane's row under one
    /// command id is a mode conflict; cross-lane progression is false; and a
    /// first write that is not the lane's initial stage is refused.
    #[tokio::test]
    async fn a_controller_work_row_written_before_this_pass_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let command_id = CommandId::new();
        let opportunity = fixture_opportunity(ControllerMode::OperationalAgent);
        let work = operational_in_flight(
            command_id,
            &opportunity,
            "Hold the bridge.",
            "operational-model",
            vec![],
        );
        // The version immediately before this pass, and the one before that.
        // Each is refused at open; none is migrated and none is dual-read.
        for version in ["v10", "v9"] {
            let path = directory
                .path()
                .join(format!("controller-work-{version}.cc"));
            {
                let mut store = OwnedRedbMessagePackBackingStore::new(&path).unwrap();
                store
                    .push(&CultCacheEnvelope {
                        key: store_key(command_id).unwrap(),
                        r#type: format!("controller_work.{version}"),
                        payload: rmp_serde::to_vec_named(&work).unwrap(),
                        stored_at: Utc::now().to_rfc3339(),
                        schema_id: Some(format!("ghostlight.controller_work.{version}")),
                    })
                    .unwrap();
            }
            let Err(error) = CultCacheControllerWorkStore::open(&path) else {
                panic!("a {version} row was accepted by the {CONTROLLER_WORK_ROW} store");
            };
            assert!(matches!(error, ControllerWorkStoreError::Fault { .. }));
        }

        // A real seed row, taken from a session that committed.
        let fixture = seed_mailbox(6).await;
        let store = fresh_store();
        let runner = seed_runner(
            &fixture,
            seed_script(vec![author_persons(
                "r0",
                fixture.sere,
                fixture.speak,
                &["digger"],
            )]),
            store.clone(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.step().await.unwrap(), SeedOutcome::Committed);
        drop(runner);
        let seed_row = store.work.lock().unwrap().values().next().unwrap().clone();
        let seed_command = seed_row.command_id();

        // Another lane's row under the same command id. The store is seeded
        // directly, because what is under test is the conflict on write and not
        // the other lane's own entry path.
        let other = operational_in_flight(
            seed_command,
            &opportunity,
            "Hold the bridge.",
            "operational-model",
            vec![],
        );
        let conflicted = fresh_store();
        conflicted
            .work
            .lock()
            .unwrap()
            .insert(seed_command, other.clone());
        assert!(matches!(
            conflicted.persist(&seed_row).await,
            Err(ControllerWorkStoreError::CommandModeConflict)
        ));
        assert!(!valid_controller_work_progression(&other, &seed_row));
        assert!(!valid_controller_work_progression(&seed_row, &other));

        // The row the committing session left is `ReadyToSubmit`, which is not
        // the lane's initial stage, so a store that has never seen the session
        // refuses it.
        assert!(matches!(
            seed_row,
            ControllerWork::Seed(SeedCheckpoint::ReadyToSubmit { .. })
        ));
        assert!(fresh_store().persist(&seed_row).await.is_err());

        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Spec test 17. The whole road: a world is created with a two-root scale
    /// intent, seeded to zero deficit, approved, activated, elaborated, ticked,
    /// and then replayed from its own journal to the same state digest.
    #[tokio::test]
    async fn a_world_is_created_seeded_approved_activated_and_replays() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("world.cc");
        let owner = PrincipalId::new("seed-owner");
        let principal = crate::VerifiedPrincipalEvidence::fixture(
            "seed-owner",
            Utc::now() + chrono::Duration::hours(1),
        );
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let (mailbox, task) = WorldMailbox::open(&path).unwrap();
        mailbox
            .create(
                CreateWorldIntent {
                    lens_weights: crate::tests::stock_weights(),
                    era: None,
                    id: CommandId::new(),
                    title: "The Whole Road".into(),
                    brief: String::new(),
                    human_subject_label: "The Owner".into(),
                    narrative_persona_label: None,
                    operational_agent_label: None,
                    targets: BTreeMap::from([(SubjectKind::Person, 4)]),
                    jurisdictions: vec![
                        CreateJurisdictionIntent {
                            handle: "sere".into(),
                            label: "The Low Sere".into(),
                            permille: 500,
                        },
                        CreateJurisdictionIntent {
                            handle: "gate".into(),
                            label: "The Rain Gate".into(),
                            permille: 500,
                        },
                    ],
                    detail_profile: None,
                },
                &principal,
            )
            .await
            .unwrap();
        let genesis = mailbox.snapshot().await.unwrap();
        assert_eq!(genesis.scale_deficit.len(), 2, "one row per declared root");
        assert!(
            genesis
                .scale_deficit
                .iter()
                .all(|row| row.target == 2 && row.deficit == 2)
        );
        let root = |label: &str| {
            genesis
                .places
                .iter()
                .find(|place| place.label == label)
                .expect("the declared root")
                .id
        };
        let (sere, gate) = (root("The Low Sere"), root("The Rain Gate"));
        let speak = genesis
            .affordances
            .iter()
            .find(|entry| entry.entry.kind.0 == "speak")
            .unwrap()
            .id;

        let runner = SeedRunner::new(
            SeedPort::new(mailbox.clone(), principal.clone()),
            // One patch fills both roots. Which row the runner selects first is
            // the snapshot's order and not this test's business; a session that
            // answers both cannot pick wrong.
            seed_script(vec![author_across(
                "r0",
                speak,
                &[(sere, &["s1", "s2"]), (gate, &["g1", "g2"])],
            )]),
            Arc::new(NullEvidenceSource),
            fresh_store(),
            models().elaborator,
            None,
        );
        assert_eq!(runner.sweep(pool(1), 3).await.unwrap(), SeedOutcome::Clean);
        let seeded = mailbox.snapshot().await.unwrap();
        assert!(
            seeded.scale_deficit.iter().all(|row| row.deficit == 0),
            "{:?}",
            seeded.scale_deficit
        );
        for label in ["Sere s1", "Sere s2", "Sere g1", "Sere g2"] {
            assert!(
                seeded
                    .subjects
                    .iter()
                    .any(|subject| subject.label == label && subject.qualified)
            );
        }
        drop(runner);

        let mut snapshot = seeded;
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: snapshot.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);
        // The seeded goals have no counterparty who can command or litigate
        // them, which is exactly the boundary the elaborator exists to answer.
        assert!(
            !snapshot.boundaries.is_empty(),
            "the seed manufactured nothing for the elaborator"
        );

        let elaborator = ElaborationRunner::new(
            ElaborationPort::new(mailbox.clone()),
            // One text-only round per jurisdiction: the sweep reaches every
            // root the intent named plus the uncovered residual, and each ends
            // in `NoPatch` without a tool call. What is under test here is that
            // the elaborator has something to be given, not what it does with
            // it.
            seed_script(
                (0..4)
                    .map(|round| {
                        output(
                            vec![InferenceEvent::Text("nothing to add".into())],
                            &format!("e{round}"),
                        )
                    })
                    .collect(),
            ),
            Arc::new(NullEvidenceSource),
            fresh_store(),
            models().elaborator,
        );
        elaborator
            .sweep(Arc::new(tokio::sync::Semaphore::new(1)), usize::MAX, &Focus::default())
            .await
            .unwrap();
        drop(elaborator);

        mailbox
            .submit_clock(CommandId::new(), TickMinutes::new(60).unwrap())
            .await
            .unwrap();
        let final_snapshot = mailbox.snapshot().await.unwrap();
        assert!(final_snapshot.now.0 >= 60);
        drop(mailbox);
        task.await.unwrap();

        // Replay: the journal alone reproduces the state, digest for digest.
        let (reopened, replay_task) = WorldMailbox::open(&path).unwrap();
        let replayed = reopened.snapshot().await.unwrap();
        assert_eq!(replayed.state_digest, final_snapshot.state_digest);
        assert_eq!(replayed.revision, final_snapshot.revision);
        assert_eq!(replayed.subjects.len(), final_snapshot.subjects.len());
        assert_eq!(replayed.scale_deficit, final_snapshot.scale_deficit);
        drop(reopened);
        replay_task.await.unwrap();
    }

    /// Spec test 2. A create naming two roots yields a world whose places
    /// include both, whose deficit carries one row per `(kind, root)`, and
    /// whose weights divide the target. The two ways to author a bad intent are
    /// refused by the resolver, in its complete mismatch set, rather than
    /// pre-checked at ingress.
    #[tokio::test]
    async fn the_intents_roots_are_declared_and_covered() {
        let directory = tempfile::tempdir().unwrap();
        let owner = PrincipalId::new("seed-owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let genesis = |intent: WorldScaleIntentRef, roots: &[&str]| CreateWorld {
            lens_weights: crate::tests::stock_weights(),
            id: CommandId::new(),
            owner: owner.clone(),
            title: "Two Roots".into(),
            brief: String::new(),
            patch: WorldPatch {
                declarations: std::iter::once(Declaration::Entity(EntityDeclaration {
                    handle: DraftHandle::new("commons"),
                    label: "The Commons".into(),
                    kind: EntityKind::Place,
                    container: None,
                    scale: None,
                }))
                .chain(roots.iter().map(|handle| {
                    Declaration::Entity(EntityDeclaration {
                        handle: DraftHandle::new(*handle),
                        label: format!("The {handle}"),
                        kind: EntityKind::Place,
                        container: None,
                        scale: None,
                    })
                }))
                .chain(std::iter::once(Declaration::Subject(SubjectDeclaration {
                    handle: DraftHandle::new("first-person"),
                    label: "The Owner".into(),
                    kind: SubjectKind::Person,
                    controller: NewController::Human {
                        principal: owner.clone(),
                    },
                    affordances: kernel_speak_grant(),
                    position: Some(Ref::Draft(DraftHandle::new("commons"))),
                    import_key: None,
                })))
                .collect(),
                operations: Vec::new(),
                evidence: Vec::new(),
            },
            scale_intent: intent,
            grammar: None,
            era: None,
            detail_profile: None,
        };

        let (mailbox, task) = WorldMailbox::open(directory.path().join("two-roots.cc")).unwrap();
        mailbox
            .create_fixture(
                genesis(
                    WorldScaleIntentRef {
                        targets: BTreeMap::from([(SubjectKind::Person, 10)]),
                        jurisdictions: BTreeMap::from([
                            (DraftHandle::new("sere"), 700),
                            (DraftHandle::new("gate"), 300),
                        ]),
                    },
                    &["sere", "gate"],
                ),
                &authenticated,
            )
            .await
            .unwrap();
        let snapshot = mailbox.snapshot().await.unwrap();
        for label in ["The sere", "The gate"] {
            assert!(snapshot.places.iter().any(|place| place.label == label));
        }
        assert_eq!(snapshot.scale_deficit.len(), 2);
        let mut targets: Vec<u32> = snapshot
            .scale_deficit
            .iter()
            .map(|row| {
                assert_eq!(row.kind, SubjectKind::Person);
                assert_eq!(row.deficit, row.target, "nothing is alive at genesis");
                row.target
            })
            .collect();
        targets.sort_unstable();
        assert_eq!(targets, vec![3, 7], "the weights did not divide the target");
        drop(mailbox);
        task.await.unwrap();

        // A root the genesis patch does not declare.
        let (mailbox, task) = WorldMailbox::open(directory.path().join("unknown.cc")).unwrap();
        let refused = mailbox
            .create_fixture(
                genesis(
                    WorldScaleIntentRef {
                        targets: BTreeMap::from([(SubjectKind::Person, 10)]),
                        jurisdictions: BTreeMap::from([(DraftHandle::new("nowhere"), 1000)]),
                    },
                    &["sere"],
                ),
                &authenticated,
            )
            .await;
        let Err(MailboxError::Kernel(KernelError::PatchRejected(mismatches))) = refused else {
            panic!("an undeclared jurisdiction root was admitted");
        };
        assert!(
            mismatches.iter().any(|mismatch| matches!(
                mismatch,
                crate::Mismatch::UnknownJurisdictionRoot { .. }
            )),
            "{mismatches:?}"
        );
        drop(mailbox);
        task.await.unwrap();

        // Weights distribute the target and never raise it.
        let (mailbox, task) = WorldMailbox::open(directory.path().join("heavy.cc")).unwrap();
        let refused = mailbox
            .create_fixture(
                genesis(
                    WorldScaleIntentRef {
                        targets: BTreeMap::from([(SubjectKind::Person, 10)]),
                        jurisdictions: BTreeMap::from([
                            (DraftHandle::new("sere"), 700),
                            (DraftHandle::new("gate"), 700),
                        ]),
                    },
                    &["sere", "gate"],
                ),
                &authenticated,
            )
            .await;
        let Err(MailboxError::Kernel(KernelError::PatchRejected(mismatches))) = refused else {
            panic!("permille weights over the whole were admitted");
        };
        assert!(
            mismatches.iter().any(|mismatch| matches!(
                mismatch,
                crate::Mismatch::ScaleWeightsExceedWhole
            )),
            "{mismatches:?}"
        );
        drop(mailbox);
        task.await.unwrap();
    }

    /// Spec test 3. The world's first person belongs to no jurisdiction's
    /// population target: it stands in the commons, which no declared root
    /// covers, so it counts in `Uncovered` and reduces nothing.
    #[tokio::test]
    async fn the_owner_subject_lands_uncovered() {
        let fixture = seed_mailbox(6).await;
        let before = fixture.mailbox.snapshot().await.unwrap();
        let owner_subject = before
            .subjects
            .iter()
            .find(|subject| subject.label == "The Owner")
            .expect("the first person");
        assert!(
            !owner_subject.qualified,
            "the first person holds no goal and cannot count yet"
        );
        assert_eq!(before.scale_deficit.len(), 1, "one root, one row");

        // Give it a goal through the same lane a seed uses, and it appears in
        // the residual rather than in the root's row.
        let runner = seed_runner(
            &fixture,
            seed_script(vec![tool_round(
                vec![
                    (
                        "create_commitment",
                        json!({
                            "subject": {"ref": "existing", "value": serde_json::to_value(owner_subject.id).unwrap()},
                            "counterparty": null,
                            "kind": "goal",
                            "due": 600,
                            "period": null,
                            "checks": [],
                            "statement": "Keep the cistern gate turning through the dry season.",
                        }),
                    ),
                    ("submit", json!({})),
                ],
                "r0",
            )]),
            fresh_store(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.step().await.unwrap(), SeedOutcome::NoProgress);
        let after = fixture.mailbox.snapshot().await.unwrap();
        let residual = after
            .scale_deficit
            .iter()
            .find(|row| row.jurisdiction == JurisdictionKey::Uncovered)
            .expect("the uncovered residual");
        assert_eq!(residual.qualified, 1);
        assert_eq!(residual.target, 0, "the first person raised a target");
        assert_eq!(
            root_deficit(&after, fixture.sere),
            6,
            "the first person reduced a root's shortfall"
        );

        drop(runner);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    // ---- Soul: the seed lane under falsification ------------------------

    /// The lane's claim is that Active is refused twice: once by the runner's
    /// phase gate and once by `SeedPort::submit_seed` itself, "if that check is
    /// ever removed [from the runner]". An operations-only patch is the case
    /// that used to falsify the second gate: `require_answer`'s
    /// `(Active, None) if declares` arm never fires for it, because `declares`
    /// is `!(declarations.is_empty() && evidence.is_empty())` and operations
    /// are not in it — that is correct, not a bug, because the owner's hand is
    /// legitimate in Active. `submit_seed` now owns its own Draft-only phase
    /// check, taken from a fresh snapshot at submission time, so the second
    /// gate no longer depends on what the patch happens to declare.
    ///
    /// This is not an authority escalation: the owner may write in Active. It
    /// falsifies the old defence-in-depth claim about `require_answer`, not
    /// the ownership one.
    #[tokio::test]
    async fn soul_the_seed_lane_admits_an_operations_only_patch_in_active() {
        let fixture = seed_mailbox(6).await;
        let authenticated =
            AuthenticatedCaller::fixture(CallerId::Principal(fixture.owner.clone()));
        let mut snapshot = fixture.mailbox.snapshot().await.unwrap();
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            fixture
                .mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: snapshot.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(fixture.owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = fixture.mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);
        let owner_subject = snapshot
            .subjects
            .iter()
            .find(|subject| subject.label == "The Owner")
            .expect("the first person")
            .id;

        let admitted = seed_port(&fixture)
            .submit_seed(
                CommandId::new(),
                snapshot.world_id,
                WorldPatch {
                    declarations: Vec::new(),
                    operations: vec![crate::patch::ComponentOp::CreateCommitment {
                        subject: Ref::Existing(owner_subject),
                        counterparty: None,
                        kind: CommitmentKind::Goal,
                        due: crate::FictionalMinutes(600),
                        period: None,
                        checks: Vec::new(),
                        statement: Statement::new("What was promised, as the promisor would say it.").unwrap(),
                    }],
                    evidence: Vec::new(),
                },
            )
            .await;
        let after = fixture.mailbox.snapshot().await.unwrap();
        assert!(
            admitted.is_err(),
            "an Active seed submission committed: revision {} -> {}, owner qualified {}",
            snapshot.revision,
            after.revision,
            after
                .subjects
                .iter()
                .any(|subject| subject.id == owner_subject && subject.qualified)
        );

        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Soul. What the deleted phase clause used to be blamed for, checked
    /// directly: `require_answer` still refuses every Draft answer, and still
    /// demands one from every Active patch that declares — that is exercised
    /// here against the general owner path, `submit_fixture`, which carries no
    /// Draft-only gate of its own. `SeedPort::submit_seed` meets a stricter
    /// bar than `require_answer` alone: it never reaches Active at all, because
    /// it takes its own snapshot and refuses outright once the phase has moved,
    /// whatever the patch would or would not have declared.
    #[tokio::test]
    async fn soul_require_answer_still_owns_the_phase_rule_the_clause_did_not() {
        let fixture = seed_mailbox(6).await;
        let authenticated =
            AuthenticatedCaller::fixture(CallerId::Principal(fixture.owner.clone()));
        let mut snapshot = fixture.mailbox.snapshot().await.unwrap();
        let shed = || WorldPatch {
            declarations: vec![Declaration::Entity(EntityDeclaration {
                handle: DraftHandle::new("shed"),
                label: "A Shed".into(),
                kind: EntityKind::Place,
                container: None,
                scale: None,
            })],
            operations: Vec::new(),
            evidence: Vec::new(),
        };

        // Draft refuses an answer outright, whatever the answer names.
        let refused = fixture
            .mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: CommandId::new(),
                    world_id: snapshot.world_id,
                    expected_revision: snapshot.revision,
                    caller: CallerId::Principal(fixture.owner.clone()),
                    body: CommandBody::AdmitPatch {
                        answers: Some(crate::PatchAnswer::Deficit(
                            JurisdictionKey::PlaceSubtree(fixture.sere),
                        )),
                        patch: shed(),
                    },
                },
                &authenticated,
            )
            .await;
        assert!(
            matches!(
                refused,
                Err(MailboxError::Kernel(KernelError::AnswerNotDerived))
            ),
            "{refused:?}"
        );
        assert_eq!(
            fixture.mailbox.snapshot().await.unwrap().revision,
            snapshot.revision
        );

        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            fixture
                .mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: snapshot.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(fixture.owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = fixture.mailbox.snapshot().await.unwrap();
        }

        // The general owner path still meets `require_answer`'s Active gate: a
        // declaring patch with no answer is refused whether or not a phase
        // clause exists to name the phase.
        let refused = fixture
            .mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: CommandId::new(),
                    world_id: snapshot.world_id,
                    expected_revision: snapshot.revision,
                    caller: CallerId::Principal(fixture.owner.clone()),
                    body: CommandBody::AdmitPatch {
                        answers: None,
                        patch: shed(),
                    },
                },
                &authenticated,
            )
            .await;
        assert!(
            matches!(
                refused,
                Err(MailboxError::Kernel(KernelError::AnswerRequired))
            ),
            "{refused:?}"
        );
        assert_eq!(
            fixture.mailbox.snapshot().await.unwrap().revision,
            snapshot.revision
        );

        // The seed lane's own port refuses the same submission earlier still:
        // it never gets far enough to ask what the patch declares.
        let refused = seed_port(&fixture)
            .submit_seed(CommandId::new(), snapshot.world_id, shed())
            .await;
        assert!(
            matches!(
                refused,
                Err(MailboxError::Kernel(KernelError::WrongPhase {
                    expected: WorldPhase::Draft,
                    actual: WorldPhase::Active,
                }))
            ),
            "{refused:?}"
        );

        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Soul, revised on the road. The seed lane's round loop is bounded by
    /// `SEED_ROUND_BUDGET`; a model that keeps declaring and never submits
    /// stops there and the draft as authored is submitted rather than
    /// discarded, because what it authored is a patch the resolver decides.
    #[tokio::test]
    async fn soul_a_session_that_never_submits_is_bounded_and_its_draft_is_submitted() {
        // `elaboration::SEED_ROUND_BUDGET`, file-private to the lane that owns
        // it, restated so raising it fails this bound loudly.
        const SEED_ROUND_BUDGET: usize = 24;

        let fixture = seed_mailbox(6).await;
        let genesis = fixture.mailbox.snapshot().await.unwrap().revision;
        let store = fresh_store();
        let scripted = seed_script(
            (0..SEED_ROUND_BUDGET + 4)
                .map(|round| {
                    tool_round(
                        vec![(
                            "declare_place",
                            json!({
                                "handle": format!("shed{round}"),
                                "label": "A Shed",
                                "container": null
                            }),
                        )],
                        &format!("r{round}"),
                    )
                })
                .collect(),
        );
        let runner = seed_runner(
            &fixture,
            scripted.clone(),
            store.clone(),
            Arc::new(NullEvidenceSource),
        );
        // Sheds qualify nobody, so the outcome may report no progress on the
        // row; the revision and the places prove the draft was submitted.
        let outcome = runner.step().await.unwrap();
        assert!(
            matches!(outcome, SeedOutcome::Committed | SeedOutcome::NoProgress),
            "the draft as authored was not submitted: {outcome:?}"
        );
        assert_eq!(
            scripted.seen.lock().unwrap().len(),
            SEED_ROUND_BUDGET,
            "the round loop is not bounded by the seed budget"
        );
        let after = fixture.mailbox.snapshot().await.unwrap();
        assert_eq!(
            after.revision,
            genesis + 1,
            "the authored draft was not submitted once"
        );
        assert_eq!(
            after
                .places
                .iter()
                .filter(|place| place.label == "A Shed")
                .count(),
            SEED_ROUND_BUDGET,
            "every declaration authored before the budget ended must land"
        );

        drop(runner);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Soul. A session that only records gaps has authored nothing; the budget
    /// ends it as `NoPatch`, the world does not move, and a second sweep over
    /// the same store finds that row and spends no round.
    #[tokio::test]
    async fn soul_a_session_that_authors_nothing_is_a_fixed_point() {
        const SEED_ROUND_BUDGET: usize = 24;

        let fixture = seed_mailbox(6).await;
        let genesis = fixture.mailbox.snapshot().await.unwrap().revision;
        let store = fresh_store();
        let scripted = seed_script(
            (0..SEED_ROUND_BUDGET + 4)
                .map(|round| {
                    tool_round(
                        vec![(
                            "record_gap",
                            json!({"detail": format!("nothing yet {round}")}),
                        )],
                        &format!("r{round}"),
                    )
                })
                .collect(),
        );
        let runner = seed_runner(
            &fixture,
            scripted.clone(),
            store.clone(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.step().await.unwrap(), SeedOutcome::NoPatch);
        assert_eq!(scripted.seen.lock().unwrap().len(), SEED_ROUND_BUDGET);
        assert_eq!(fixture.mailbox.snapshot().await.unwrap().revision, genesis);
        let resumed = seed_runner(
            &fixture,
            scripted.clone(),
            store.clone(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(resumed.sweep(pool(1), 4).await.unwrap(), SeedOutcome::NoPatch);
        assert_eq!(
            scripted.seen.lock().unwrap().len(),
            SEED_ROUND_BUDGET,
            "a NoPatch row was reopened against the endpoint"
        );
        assert_eq!(store.work.lock().unwrap().len(), 1, "one row per session");

        drop(runner);
        drop(resumed);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Soul. The derived id is the whole idempotency story, so it has to hold
    /// at the ledger and not only at the store: the same id submitted twice
    /// commits once.
    #[tokio::test]
    async fn soul_one_derived_seed_id_commits_once() {
        let fixture = seed_mailbox(6).await;
        let port = seed_port(&fixture);
        let snapshot = port.snapshot().await.unwrap();
        let command_id = CommandId::new();
        let shed = || WorldPatch {
            declarations: vec![Declaration::Entity(EntityDeclaration {
                handle: DraftHandle::new("shed"),
                label: "A Shed".into(),
                kind: EntityKind::Place,
                container: None,
                scale: None,
            })],
            operations: Vec::new(),
            evidence: Vec::new(),
        };
        let first = port
            .submit_seed(command_id, snapshot.world_id, shed())
            .await
            .unwrap();
        let after = port.snapshot().await.unwrap();
        assert_eq!(after.revision, snapshot.revision + 1);
        let again = port
            .submit_seed(command_id, snapshot.world_id, shed())
            .await
            .unwrap();
        let (SubmitReceipt::Applied(landed), SubmitReceipt::AlreadyApplied(replayed)) =
            (&first, &again)
        else {
            panic!("a replayed seed id was not recognised: {first:?} then {again:?}");
        };
        assert_eq!(
            landed, replayed,
            "a replayed seed id returned a different commit"
        );
        assert_eq!(
            port.snapshot().await.unwrap().revision,
            after.revision,
            "one derived id committed twice"
        );

        drop(port);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Soul. Two rows in one Draft world, answered in sequence, leave two store
    /// rows under two ids. The ancestry in the key is what makes each landed
    /// patch open a fresh session rather than resubmitting one id.
    #[tokio::test]
    async fn soul_two_seed_sessions_in_one_world_hold_two_ids() {
        let fixture = seed_mailbox(2).await;
        let store = fresh_store();
        let scripted = seed_script(vec![
            author_persons("r0", fixture.sere, fixture.speak, &["a1"]),
            author_persons("r1", fixture.sere, fixture.speak, &["a2"]),
        ]);
        let runner = seed_runner(
            &fixture,
            scripted,
            store.clone(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.sweep(pool(1), 4).await.unwrap(), SeedOutcome::Clean);
        let ids: BTreeSet<CommandId> = store.work.lock().unwrap().keys().copied().collect();
        assert_eq!(ids.len(), 2, "two landed sessions shared one derived id");

        drop(runner);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Soul. `valid_seed_progression` is what stops a resumed session from
    /// rewriting its own history. The forward extension is allowed; a repair
    /// with an empty mismatch set, a rewritten row, and every transition out of
    /// the terminal stage are not.
    #[tokio::test]
    async fn soul_valid_seed_progression_refuses_every_backward_transition() {
        let fixture = seed_mailbox(6).await;
        let store = fresh_store();
        let runner = seed_runner(
            &fixture,
            seed_script(vec![tool_round(
                vec![
                    (
                        "declare_subject",
                        json!({
                            "handle": "digger",
                            "label": "Sere digger",
                            "kind": "person",
                            "controller": {"type": "narrative_persona"},
                            "affordances": [{
                                "ref": "existing",
                                "value": serde_json::to_value(fixture.speak).unwrap()
                            }],
                            "position": {"ref": "draft", "value": "nowhere"},
                        }),
                    ),
                    ("submit", json!({})),
                ],
                "r0",
            )]),
            store.clone(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.step().await.unwrap(), SeedOutcome::Rejected);
        drop(runner);

        let stored = store.work.lock().unwrap().values().next().unwrap().clone();
        let ControllerWork::Seed(repair) = stored else {
            panic!("the rejection left no seed row");
        };
        let SeedCheckpoint::SeedInFlight {
            command_id,
            session,
            agent_prompt,
            refusals,
            completed,
            invocation,
        } = repair.clone()
        else {
            panic!("a rejection must reopen the session in flight");
        };
        assert_eq!(refusals.len(), 1);
        assert_eq!(completed.len(), 1);

        let ready = SeedCheckpoint::ReadyToSubmit {
            command_id,
            session: session.clone(),
            agent_prompt: agent_prompt.clone(),
            refusals: refusals.clone(),
            completed: completed.clone(),
        };
        let unrepaired = SeedCheckpoint::SeedInFlight {
            command_id,
            session: session.clone(),
            agent_prompt: agent_prompt.clone(),
            refusals: Vec::new(),
            completed: completed.clone(),
            invocation: invocation.clone(),
        };
        let no_patch = SeedCheckpoint::NoPatch {
            command_id,
            session: session.clone(),
            agent_prompt: agent_prompt.clone(),
            refusals: refusals.clone(),
            completed: completed.clone(),
            gaps: Vec::new(),
        };
        let other_row = SeedCheckpoint::SeedInFlight {
            command_id,
            session: {
                let mut moved = session.clone();
                moved.target += 1;
                moved
            },
            agent_prompt,
            refusals,
            completed,
            invocation,
        };

        // A submitted session reopens only with a repair set.
        assert!(!valid_seed_progression(&ready, &unrepaired));
        // Nothing follows the terminal stage.
        assert!(!valid_seed_progression(&no_patch, &repair));
        assert!(!valid_seed_progression(&no_patch, &ready));
        // The row a session bound to is not rewritable.
        assert!(!valid_seed_progression(&repair, &other_row));
        // And the forward move the lane actually needs is still allowed.
        assert!(valid_seed_progression(&repair, &ready));

        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// It is the obligations that hand the Active elaborator a boundary, never
    /// the goals: `derive_boundaries` skips a commitment with no counterparty,
    /// and a goal cannot carry one (`patch::resolve_patch` refuses a `Goal`
    /// declared with one). A world seeded to full strength out of goals alone
    /// therefore activates with nothing for the elaborator to answer — a
    /// structural fact this session's script proves directly, by declaring
    /// only goals and no obligations. `SEED_INSTRUCTIONS` now requires an
    /// obligation with a counterparty from every subject a compliant session
    /// authors; this test's point is that nothing at the kernel layer stops a
    /// session that ignores that instruction from producing exactly this
    /// boundary-less world, so activation itself must not be the thing
    /// guaranteeing a boundary exists.
    #[tokio::test]
    async fn soul_a_world_seeded_out_of_goals_alone_hands_the_elaborator_nothing() {
        let fixture = seed_mailbox(2).await;
        let entry = serde_json::to_value(fixture.speak).unwrap();
        let place = serde_json::to_value(fixture.sere).unwrap();
        let mut calls: Vec<(&str, Value)> = Vec::new();
        for handle in ["a1", "a2"] {
            calls.push((
                "declare_subject",
                json!({
                    "handle": handle,
                    "label": format!("Sere {handle}"),
                    "kind": "person",
                    "controller": {"type": "narrative_persona"},
                    "affordances": [{"ref": "existing", "value": entry}],
                    "position": {"ref": "existing", "value": place},
                }),
            ));
            calls.push((
                "create_commitment",
                json!({
                    "subject": {"ref": "draft", "value": handle},
                    "counterparty": null,
                    "kind": "goal",
                    "due": 600,
                    "period": null,
                    "checks": [],
                    "statement": "Keep the cistern gate turning through the dry season.",
                }),
            ));
        }
        calls.push(("submit", json!({})));
        let runner = seed_runner(
            &fixture,
            seed_script(vec![tool_round(calls, "r0")]),
            fresh_store(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.sweep(pool(1), 4).await.unwrap(), SeedOutcome::Clean);
        drop(runner);

        let authenticated =
            AuthenticatedCaller::fixture(CallerId::Principal(fixture.owner.clone()));
        let mut snapshot = fixture.mailbox.snapshot().await.unwrap();
        assert!(snapshot.scale_deficit.iter().all(|row| row.deficit == 0));
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            fixture
                .mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: snapshot.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(fixture.owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = fixture.mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);
        assert!(
            snapshot.boundaries.is_empty(),
            "a goals-only seed handed the elaborator a boundary it derives no boundary from: {:?}",
            snapshot.boundaries
        );

        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    /// Soul. The custody discriminator has to see the new lane, or a seed row
    /// is a row nobody counts.
    #[tokio::test]
    async fn soul_the_custody_probe_counts_a_seed_row() {
        let fixture = seed_mailbox(6).await;
        let store = fresh_store();
        assert_eq!(
            store.custody_probe().await.unwrap(),
            ControllerWorkCustody::Owned {
                narrative_commands: 0,
                operational_commands: 0,
                elaboration_commands: 0,
                seed_commands: 0,
            }
        );
        let runner = seed_runner(
            &fixture,
            seed_script(vec![author_persons(
                "r0",
                fixture.sere,
                fixture.speak,
                &["digger"],
            )]),
            store.clone(),
            Arc::new(NullEvidenceSource),
        );
        assert_eq!(runner.step().await.unwrap(), SeedOutcome::Committed);
        assert_eq!(
            store.custody_probe().await.unwrap(),
            ControllerWorkCustody::Owned {
                narrative_commands: 0,
                operational_commands: 0,
                elaboration_commands: 0,
                seed_commands: 1,
            }
        );

        drop(runner);
        drop(fixture.mailbox);
        fixture.task.await.unwrap();
    }

    // ---------------------------------------------------------------- step 9
    use crate::{ControllerAssignment, ScopePreimage, digest as world_digest};
    use ghostlight_persona_projection::PersonaTurnIntegrityError;
    use std::sync::atomic::AtomicUsize;

    // The interruption pass. A scope digest that moved between a subject's
    // prose and its commit is one event with one detector — the kernel — and
    // one handler, which renews the turn's binding without re-running the
    // Persona and lowers the same prose a second time.

    /// What lands on the world in the window between a turn's prose and its
    /// commit. Both shapes move the acting subject's own components; only the
    /// first is something it may perceive as having an author.
    enum MidTurnCommit {
        /// A co-located neighbour speaks. `fan_out` gives the fact to the actor,
        /// so its `knows` grows and its digest moves.
        Speech { speaker: SubjectId, text: String },
        /// A co-located neighbour does something visible and says nothing.
        /// The same fan-out, a `Seen { by }` row, and an overheard row that
        /// names the actor as seen and never as heard.
        Display { actor: SubjectId, text: String },
        /// An owner patch creates a commitment on the actor. Its `commitments`
        /// move and nothing names a mover anywhere in the components.
        Commitment { subject: SubjectId },
        /// An owner patch carrying arbitrary component operations. One arm for
        /// every remaining un-authored cause: a transfer out of a neighbour's
        /// custody, a route closing under the actor's feet, a grant revoked out
        /// from under it, a commitment that names a counterparty.
        Ops(Vec<crate::patch::ComponentOp>),
        /// An owner patch witnessing a pre-declared fact over `place`. Unlike a
        /// neighbour's speech, this names no speaker and writes no `minted_at`
        /// row: `KnowledgeSource::Witnessed` is not `Told`, so
        /// `overheard_since` finds nothing and the section renders only the
        /// anonymous `knows` line.
        Witness { fact: EntityId, place: EntityId },
    }

    async fn apply_mid_turn(mailbox: &WorldMailbox, commit: &MidTurnCommit) {
        let snapshot = mailbox.snapshot().await.unwrap();
        match commit {
            MidTurnCommit::Speech { speaker, text } => {
                let opportunity = snapshot
                    .opportunities
                    .iter()
                    .find(|entry| entry.scope.subject_id == *speaker)
                    .expect("the speaker has a live opportunity")
                    .clone();
                let entry = snapshot
                    .affordances
                    .iter()
                    .find(|entry| {
                        entry.entry.kind.0 == SPEAK_KIND
                            && opportunity.affordance_ids.contains(&entry.id)
                    })
                    .expect("the speaker was granted speech");
                mailbox
                    .submit_controller(
                        CommandId::new(),
                        &opportunity,
                        DecisionInvocation {
                            affordance: entry.id,
                            bindings: Vec::new(),
                            proposed: Vec::new(),
                            speech: Some(Statement::new(text.clone()).unwrap()),
                            display: None,
                        },
                    )
                    .await
                    .expect("the mid-turn speech committed");
            }
            MidTurnCommit::Display { actor, text } => {
                let opportunity = snapshot
                    .opportunities
                    .iter()
                    .find(|entry| entry.scope.subject_id == *actor)
                    .expect("the actor has a live opportunity")
                    .clone();
                let entry = snapshot
                    .affordances
                    .iter()
                    .find(|entry| {
                        entry.entry.kind.0 == SPEAK_KIND
                            && opportunity.affordance_ids.contains(&entry.id)
                    })
                    .expect("the actor was granted speech");
                mailbox
                    .submit_controller(
                        CommandId::new(),
                        &opportunity,
                        DecisionInvocation {
                            affordance: entry.id,
                            bindings: Vec::new(),
                            proposed: Vec::new(),
                            speech: None,
                            display: Some(Statement::new(text.clone()).unwrap()),
                        },
                    )
                    .await
                    .expect("the mid-turn display committed");
            }
            MidTurnCommit::Commitment { subject } => {
                let owner = PrincipalId::new("owner");
                let authenticated =
                    AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
                mailbox
                    .submit_fixture(
                        CommandEnvelope {
                            id: CommandId::new(),
                            world_id: snapshot.world_id,
                            expected_revision: snapshot.revision,
                            caller: CallerId::Principal(owner),
                            body: CommandBody::AdmitPatch {
                                answers: None,
                                patch: WorldPatch {
                                    declarations: Vec::new(),
                                    operations: vec![
                                        crate::patch::ComponentOp::CreateCommitment {
                                            subject: Ref::Existing(*subject),
                                            counterparty: None,
                                            kind: CommitmentKind::Goal,
                                            due: crate::FictionalMinutes(600),
                                            period: None,
                                            checks: Vec::new(),
                                            statement: Statement::new("What was promised, as the promisor would say it.").unwrap(),
                                        },
                                    ],
                                    evidence: Vec::new(),
                                },
                            },
                        },
                        &authenticated,
                    )
                    .await
                    .expect("the mid-turn patch committed");
            }
            MidTurnCommit::Ops(operations) => {
                let owner = PrincipalId::new("owner");
                let authenticated =
                    AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
                mailbox
                    .submit_fixture(
                        CommandEnvelope {
                            id: CommandId::new(),
                            world_id: snapshot.world_id,
                            expected_revision: snapshot.revision,
                            caller: CallerId::Principal(owner),
                            body: CommandBody::AdmitPatch {
                                answers: None,
                                patch: WorldPatch {
                                    declarations: Vec::new(),
                                    operations: operations.clone(),
                                    evidence: Vec::new(),
                                },
                            },
                        },
                        &authenticated,
                    )
                    .await
                    .expect("the mid-turn operations committed");
            }
            MidTurnCommit::Witness { fact, place } => {
                let owner = PrincipalId::new("owner");
                let authenticated =
                    AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
                mailbox
                    .submit_fixture(
                        CommandEnvelope {
                            id: CommandId::new(),
                            world_id: snapshot.world_id,
                            expected_revision: snapshot.revision,
                            caller: CallerId::Principal(owner),
                            body: CommandBody::AdmitPatch {
                                answers: None,
                                patch: WorldPatch {
                                    declarations: Vec::new(),
                                    operations: vec![crate::patch::ComponentOp::Witness {
                                        fact: Ref::Existing(*fact),
                                        place: Ref::Existing(*place),
                                        confidence: Confidence::Certain,
                                    }],
                                    evidence: Vec::new(),
                                },
                            },
                        },
                        &authenticated,
                    )
                    .await
                    .expect("the mid-turn witness committed");
            }
        }
    }

    /// An inference port that lands a real commit on the world at chosen call
    /// indexes. The interruption a test produces is therefore the kernel's own
    /// refusal over real committed state, not a hand-built digest.
    struct InterruptingPort {
        mailbox: WorldMailbox,
        outputs: Mutex<Vec<Result<InferenceOutput, InferenceFault>>>,
        calls: Arc<AtomicUsize>,
        /// `(call index, what to commit)`, applied just before that call
        /// returns.
        commits: Vec<(usize, MidTurnCommit)>,
        /// Every prompt this port was asked to run, in order.
        seen: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl InferencePort for InterruptingPort {
        fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, request)
        }

        async fn infer(
            &self,
            request: PreparedInference,
        ) -> Result<InferenceOutput, InferenceFault> {
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen
                .lock()
                .unwrap()
                .push(serde_json::to_string(&request.invocation.request.input).unwrap());
            for (at, commit) in &self.commits {
                if *at == index {
                    apply_mid_turn(&self.mailbox, commit).await;
                }
            }
            let mut outputs = self.outputs.lock().unwrap();
            if outputs.is_empty() {
                // A round the fixture did not script leaves the run pending
                // against its persisted row, which is what a test that inspects
                // that row wants.
                return Err(InferenceFault::retryable("the fixture script ran out"));
            }
            outputs.remove(0)
        }
    }

    /// The first line of the interruption section. `build_interpreter_prompt`
    /// names `Interrupted:` unconditionally in its instructions, so a test that
    /// split on the bare word would find the instruction and not the section.
    const SECTION_HEADER: &str =
        "Interrupted: the world moved after this turn's prose was written.";

    /// The interruption section of a prompt, or `None` when it carries none.
    fn interruption_section_of(prompt: &str) -> Option<String> {
        prompt.split(SECTION_HEADER).nth(1).map(str::to_owned)
    }

    /// The Interpreter's whole conversation for one round: capture the quoted
    /// span, then finish.
    fn speak_span(
        source: &str,
        speech: &str,
        receipt: &str,
    ) -> Result<InferenceOutput, InferenceFault> {
        assert!(source.contains(speech), "the fixture prose quotes itself");
        output(
            vec![
                InferenceEvent::ToolCall {
                    call_id: format!("call_speak_{receipt}"),
                    name: INTERPRETER_SPEAK_TOOL.into(),
                    arguments: json!({ "source_quote": speech }).to_string(),
                },
                InferenceEvent::ToolCall {
                    call_id: format!("call_finish_{receipt}"),
                    name: FINISH_INTERPRETATION_TOOL.into(),
                    arguments: "{}".into(),
                },
            ],
            receipt,
        )
    }

    struct InterruptedTurn {
        runner: ControllerRunner,
        store: Arc<RecordingWorkStore>,
        calls: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<String>>>,
    }

    /// One narrative turn whose prose is `source` and whose Interpreter quotes
    /// `speech` on every round, with `commits` landing on the world at the given
    /// inference indexes: 0 is the Projector, 1 the Persona, 2 the first
    /// Interpreter round, 3 the re-lowered one.
    fn interrupted_turn(
        mailbox: &WorldMailbox,
        source: &str,
        speech: &str,
        rounds: usize,
        commits: Vec<(usize, MidTurnCommit)>,
    ) -> InterruptedTurn {
        let mut outputs = vec![
            output(
                vec![InferenceEvent::Text("The room holds its breath.".into())],
                "projector",
            ),
            output(vec![InferenceEvent::Text(source.into())], "persona"),
        ];
        for round in 0..rounds {
            outputs.push(speak_span(source, speech, &format!("interpreter-{round}")));
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let port = Arc::new(InterruptingPort {
            mailbox: mailbox.clone(),
            outputs: Mutex::new(outputs),
            calls: calls.clone(),
            commits,
            seen: seen.clone(),
        });
        let store = Arc::new(RecordingWorkStore {
            persisted: Arc::new(AtomicBool::new(true)),
            work: Mutex::new(BTreeMap::new()),
        });
        InterruptedTurn {
            runner: ControllerRunner::open(mailbox.clone(), port, store.clone(), models())
                .expect("the fixture ports open"),
            store,
            calls,
            seen,
        }
    }

    fn narrative_row(store: &RecordingWorkStore) -> NarrativeCheckpoint {
        let stored = store.work.lock().unwrap();
        assert_eq!(stored.len(), 1, "one turn, one row");
        let ControllerWork::Narrative(checkpoint) = stored.values().next().unwrap().clone() else {
            panic!("the narrative turn left another lane's row")
        };
        checkpoint
    }

    fn row_scope_digest(store: &RecordingWorkStore) -> String {
        match narrative_row(store) {
            NarrativeCheckpoint::ReadyToSubmit { opportunity, .. }
            | NarrativeCheckpoint::NoProposal { opportunity, .. }
            | NarrativeCheckpoint::InterpreterInFlight { opportunity, .. } => {
                opportunity.scope_digest.as_str().to_owned()
            }
            _ => panic!("the turn's row never reached the Interpreter"),
        }
    }

    /// The acting subject and the opportunity the driver would bind for it.
    async fn narrative_opportunity(mailbox: &WorldMailbox) -> (SubjectId, DecisionOpportunity) {
        let snapshot = mailbox.snapshot().await.unwrap();
        let subject = snapshot
            .subjects
            .iter()
            .find(|subject| subject.controller_mode == Some(ControllerMode::NarrativePersona))
            .expect("a narrative subject")
            .id;
        let opportunity = snapshot
            .opportunities
            .iter()
            .find(|entry| entry.scope.subject_id == subject)
            .expect("a live opportunity")
            .clone();
        (subject, opportunity)
    }

    /// A co-located neighbour does something visible, silently, between the
    /// turn and its submit. The re-lowering's section reports it as seen, by
    /// the actor's label, and never as something said.
    #[tokio::test]
    async fn a_neighbours_display_between_the_turn_and_submit_is_reported_as_seen() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::OperationalAgent,
        ])
        .await;
        let (actor, opportunity) = narrative_opportunity(&mailbox).await;
        let neighbour = mailbox
            .snapshot()
            .await
            .unwrap()
            .subjects
            .iter()
            .find(|subject| subject.id != actor)
            .expect("a neighbour")
            .id;
        let source = "I say, \"The western brace is giving way.\"";
        let turn = interrupted_turn(
            &mailbox,
            source,
            "The western brace is giving way.",
            2,
            vec![(
                2,
                MidTurnCommit::Display {
                    actor: neighbour,
                    text: "I set the ledger face down.".into(),
                },
            )],
        );
        let run = turn
            .runner
            .run_narrative(CommandId::new(), &opportunity)
            .await
            .unwrap();
        assert!(matches!(run, NarrativeRun::Completed(_)));
        let seen = turn.seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        let section = interruption_section_of(&seen[3]).expect("the re-lowered prompt has no section");
        for expected in [
            "- what this person knows changed",
            "What was said or done before this person since:",
            "Subject 1, seen doing:",
            "I set the ledger face down.",
        ] {
            assert!(
                section.contains(expected),
                "the interruption section dropped `{expected}`: {section}"
            );
        }
        assert!(!section.contains("said:"), "a display was reported as speech: {section}");
        drop(seen);
        task.abort();
    }

    /// Tests 1 and 4. A co-located speaker commits after the Persona turn is
    /// recorded and before the subject's submit. The prose is lowered exactly
    /// once more, the section names the speaker and the statement, the renewed
    /// binding carries the one it replaced, and the act commits against the
    /// fresh digest.
    #[tokio::test]
    async fn a_neighbours_speech_between_the_turn_and_submit_is_re_lowered_once() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::OperationalAgent,
        ])
        .await;
        let (actor, opportunity) = narrative_opportunity(&mailbox).await;
        let neighbour = mailbox
            .snapshot()
            .await
            .unwrap()
            .subjects
            .iter()
            .find(|subject| subject.id != actor)
            .expect("a neighbour")
            .id;

        let source = "I say, \"The western brace is giving way.\"";
        let speech = "The western brace is giving way.";
        let turn = interrupted_turn(
            &mailbox,
            source,
            speech,
            2,
            vec![(
                2,
                MidTurnCommit::Speech {
                    speaker: neighbour,
                    text: "The tollhouse ledger is short.".into(),
                },
            )],
        );
        let run = turn
            .runner
            .run_narrative(CommandId::new(), &opportunity)
            .await
            .unwrap();
        let NarrativeRun::Completed(decision) = run else {
            panic!("the interrupted turn did not commit")
        };

        // Exactly one extra Interpreter inference: Projector, Persona, and two
        // Interpreter rounds.
        assert_eq!(turn.calls.load(Ordering::SeqCst), 4);

        // The Persona is never re-run: the prose and both inference receipts are
        // carried, and the binding is the only thing renewed.
        let renewed = decision.persona_turn().binding().clone();
        let prior = renewed
            .interrupted_from
            .as_deref()
            .expect("the committed turn does not record its interruption")
            .clone();
        assert_eq!(decision.persona_turn().source_prose(), source);
        assert_eq!(
            renewed.projector_receipt_digest,
            prior.projector_receipt_digest
        );
        assert_eq!(
            renewed.persona_inference_receipt_digest,
            prior.persona_inference_receipt_digest
        );
        assert_eq!(prior.scope_digest, opportunity.scope_digest.as_str());
        assert_ne!(renewed.scope_digest, prior.scope_digest);
        assert!(prior.interrupted_from.is_none());
        assert!(decision.persona_turn().receipt_is_valid());
        // The operator's record of the re-lowering is the receipt's own pair.
        assert_eq!(
            decision.re_lowering(),
            Some(ReLowering {
                bound_scope_digest: prior.scope_digest.clone(),
                renewed_scope_digest: renewed.scope_digest.clone(),
            })
        );

        // The commit is bound to the fresh digest the row holds, and the world
        // took the act exactly once.
        assert_eq!(renewed.scope_digest, row_scope_digest(&turn.store));
        let log = mailbox.operator_log().await.unwrap();
        assert_eq!(log.len(), 2, "the neighbour spoke once and the actor once");
        assert_eq!(log[1].speaker, actor);

        // The second prompt is the first plus the interruption section, and it
        // names the speaker and the statement and nothing else.
        let seen = turn.seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        let first_interpreter = seen[2].clone();
        let second_interpreter = seen[3].clone();
        drop(seen);
        assert!(
            interruption_section_of(&first_interpreter).is_none(),
            "the first lowering was born interrupted"
        );
        let section = interruption_section_of(&second_interpreter)
            .expect("the re-lowered prompt has no section");
        for expected in [
            "- what this person knows changed",
            "What was said or done before this person since:",
            "Subject 1 said:",
            "The tollhouse ledger is short.",
        ] {
            assert!(
                section.contains(expected),
                "the interruption section dropped `{expected}`: {section}"
            );
        }
        // No fact id, no revision, no digest, and no `minted_at`.
        for leaked in ["minted_at", "sha256:", "revision", "scope_digest"] {
            assert!(
                !section.contains(leaked),
                "the interruption section leaked `{leaked}`"
            );
        }

        drop(turn.runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Tests 2 and 3. A patch landing mid-turn moves a component that names no
    /// actor anywhere. The section carries the anonymous line for the moved
    /// field and no `What was said or done before this person since:` block at all.
    #[tokio::test]
    async fn a_change_with_no_author_is_re_lowered_with_no_overheard_block() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::OperationalAgent,
        ])
        .await;
        let (actor, opportunity) = narrative_opportunity(&mailbox).await;

        let source = "I say, \"Then we go by the lower stair.\"";
        let speech = "Then we go by the lower stair.";
        let turn = interrupted_turn(
            &mailbox,
            source,
            speech,
            2,
            vec![(2, MidTurnCommit::Commitment { subject: actor })],
        );
        let run = turn
            .runner
            .run_narrative(CommandId::new(), &opportunity)
            .await
            .unwrap();
        assert!(matches!(run, NarrativeRun::Completed(_)));
        assert_eq!(turn.calls.load(Ordering::SeqCst), 4);

        let seen = turn.seen.lock().unwrap();
        let second_interpreter = seen[3].clone();
        drop(seen);
        let section = interruption_section_of(&second_interpreter)
            .expect("the re-lowered prompt has no section");
        assert!(section.contains("- what this person owes changed"));
        assert!(
            !section.contains("What was said or done before this person since:"),
            "an anonymous change produced an overheard block: {section}"
        );
        for leaked in ["Subject 1", " said:", "came to know"] {
            assert!(
                !section.contains(leaked),
                "the anonymous section leaked `{leaked}`"
            );
        }

        drop(turn.runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Test 5. The digest moves again during the re-lowered submit. The bound of
    /// one re-lowering is already spent, so the turn ends carrying the overtaken
    /// gap with zero further inference and nothing submitted.
    #[tokio::test]
    async fn a_second_scope_change_after_the_re_lowering_spends_nothing() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::OperationalAgent,
        ])
        .await;
        let (actor, opportunity) = narrative_opportunity(&mailbox).await;

        let source = "I say, \"Hold the line at the gate.\"";
        let speech = "Hold the line at the gate.";
        let turn = interrupted_turn(
            &mailbox,
            source,
            speech,
            2,
            vec![
                (2, MidTurnCommit::Commitment { subject: actor }),
                (3, MidTurnCommit::Commitment { subject: actor }),
            ],
        );
        let run = turn
            .runner
            .run_narrative(CommandId::new(), &opportunity)
            .await
            .unwrap();
        let NarrativeRun::Interrupted(interruption) = run else {
            panic!("a spent re-lowering did not end the turn")
        };
        assert_eq!(interruption.gap().kind, TranslationGapKind::Unresolved);
        assert_eq!(interruption.gap().detail, OVERTAKEN_DETAIL);
        assert_eq!(interruption.subject(), actor);
        assert_eq!(
            interruption.bound_scope_digest(),
            row_scope_digest(&turn.store),
            "the report names a digest the row does not hold"
        );
        // The bound was read before any selection, so no fresh digest was taken.
        assert_eq!(interruption.fresh_scope_digest(), None);
        assert_eq!(interruption.persona_turn().source_prose(), source);
        // Four inferences, exactly as the single re-lowering allows.
        assert_eq!(turn.calls.load(Ordering::SeqCst), 4);
        // Two patches landed; the actor never reached the world.
        let log = mailbox.operator_log().await.unwrap();
        assert!(log.is_empty(), "an overtaken turn reached the world");

        drop(turn.runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The same genesis as `active_cell_mailbox`, plus one canonical fact
    /// declared and evidenced at genesis (so it needs no post-genesis
    /// `PatchAnswer`) that nobody yet knows: a live `EntityId` a mid-turn
    /// `Witness` can land over the commons without declaring anything itself.
    async fn witness_cell_mailbox() -> (
        tempfile::TempDir,
        WorldMailbox,
        tokio::task::JoinHandle<()>,
        EntityId,
        EntityId,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let ledger = EvidenceRef::new("the fixture's own witnessed bell");
        let declarations = vec![
            Declaration::Entity(EntityDeclaration {
                handle: DraftHandle::new("commons"),
                label: "The Commons".into(),
                kind: EntityKind::Place,
                container: None,
                scale: None,
            }),
            Declaration::Fact(crate::patch::FactDeclaration {
                handle: DraftHandle::new("bell"),
                label: "A bell rings over the yard".into(),
                statement: Statement::new("A bell rings over the yard.").unwrap(),
                standing: crate::patch::FactStandingRef::Canonical {
                    evidence: ledger.clone(),
                },
            }),
            Declaration::Subject(SubjectDeclaration {
                handle: DraftHandle::new("subject0"),
                label: "Subject 0".into(),
                kind: SubjectKind::Person,
                controller: NewController::NarrativePersona,
                affordances: kernel_speak_grant(),
                position: Some(Ref::Draft(DraftHandle::new("commons"))),
                import_key: None,
            }),
            Declaration::Subject(SubjectDeclaration {
                handle: DraftHandle::new("subject1"),
                label: "Subject 1".into(),
                kind: SubjectKind::Person,
                controller: NewController::OperationalAgent,
                affordances: kernel_speak_grant(),
                position: Some(Ref::Draft(DraftHandle::new("commons"))),
                import_key: None,
            }),
        ];
        let creation = mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights: crate::tests::stock_weights(),
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Witness Fixture".into(),
                    brief: String::new(),
                    patch: WorldPatch {
                        declarations,
                        // Genesis is Draft phase, exempt from the post-genesis
                        // `PatchAnswer` a declaring `AdmitPatch` would need, so
                        // Subject 1 (never the narrative actor) is handed the
                        // fact here rather than through a second patch — a
                        // live `EntityId` to read back, not a fact this test's
                        // actor is meant to already know.
                        operations: vec![crate::patch::ComponentOp::AcquireKnowledge {
                            subject: Ref::Draft(DraftHandle::new("subject1")),
                            fact: Ref::Draft(DraftHandle::new("bell")),
                            source: crate::patch::AuthoredSource::Witnessed,
                            confidence: Confidence::Certain,
                        }],
                        evidence: vec![ledger],
                    },
                    scale_intent: WorldScaleIntentRef::default(),
                    grammar: None,
                    era: None,
                    detail_profile: None,
                },
                &authenticated,
            )
            .await
            .unwrap();
        let mut snapshot = mailbox.snapshot().await.unwrap();
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: creation.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);
        let commons = snapshot.places[0].id;
        let bell = snapshot
            .subjects
            .iter()
            .find(|subject| subject.label == "Subject 1")
            .and_then(|subject| subject.knowledge.first())
            .map(|entry| entry.fact)
            .expect("Subject 1 was handed the bell at genesis");
        (directory, mailbox, task, bell, commons)
    }

    /// Soul's follow-up on the witness pass (step 10): a `Witness` landing
    /// between the actor's bound narrative turn and its submit re-lowers like
    /// every other un-authored cause, over the same anonymous `knows` line as
    /// `every_un_authored_cause_is_re_lowered_with_no_actor_and_no_value`'s own
    /// `AcquireKnowledge`-shaped causes. Unlike a neighbour's speech, the row a
    /// witness writes carries no `minted_at` (`KnowledgeSource::Witnessed` is
    /// not `Told`), so `overheard_since` finds nothing this turn's binding
    /// postdates, and the section must carry no `Overheard` block at all — not
    /// even an empty one.
    #[tokio::test]
    async fn a_witness_between_the_turn_and_submit_carries_no_overheard_row() {
        let (_directory, mailbox, task, bell, commons) = witness_cell_mailbox().await;
        let (_actor, opportunity) = narrative_opportunity(&mailbox).await;

        let source = "I say, \"The western brace is giving way.\"";
        let speech = "The western brace is giving way.";
        let turn = interrupted_turn(
            &mailbox,
            source,
            speech,
            2,
            vec![(
                2,
                MidTurnCommit::Witness {
                    fact: bell,
                    place: commons,
                },
            )],
        );
        let run = turn
            .runner
            .run_narrative(CommandId::new(), &opportunity)
            .await
            .unwrap();
        assert!(
            matches!(run, NarrativeRun::Completed(_)),
            "a witness did not re-lower to a commit: {run:?}"
        );
        // Exactly one extra Interpreter inference, the one re-lowering owed.
        assert_eq!(turn.calls.load(Ordering::SeqCst), 4);

        let seen = turn.seen.lock().unwrap();
        let second_interpreter = seen[3].clone();
        drop(seen);
        let section = interruption_section_of(&second_interpreter)
            .expect("the re-lowered prompt has no section");
        assert!(
            section.contains("- what this person knows changed"),
            "the witness cause did not report the anonymous knows line: {section}"
        );
        assert!(
            !section.contains("What was said or done before this person since:"),
            "a witness produced an overheard block: {section}"
        );
        for leaked in [
            "Subject 0",
            "Subject 1",
            " said:",
            "came to know",
            "minted_at",
        ] {
            assert!(
                !section.contains(leaked),
                "the witness section leaked `{leaked}`: {section}"
            );
        }

        drop(turn.runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Test 6. The row a re-lowering persists rebuilds its own request byte for
    /// byte from `(turn, prompt, completed)` at the derived round and takes no
    /// snapshot to do it — which is exactly what a resumed runner does with it.
    #[tokio::test]
    async fn a_checkpoint_resumed_mid_re_lowering_rebuilds_the_same_request() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::OperationalAgent,
        ])
        .await;
        let (actor, opportunity) = narrative_opportunity(&mailbox).await;
        let source = "I say, \"Wait for the bell.\"";
        let speech = "Wait for the bell.";
        // One scripted Interpreter round only, so the run stops with the
        // re-lowered row persisted and unanswered.
        let turn = interrupted_turn(
            &mailbox,
            source,
            speech,
            1,
            vec![(2, MidTurnCommit::Commitment { subject: actor })],
        );
        let outcome = turn
            .runner
            .run_narrative(CommandId::new(), &opportunity)
            .await;
        assert!(
            matches!(outcome, Ok(NarrativeRun::Pending(_))),
            "the re-lowered round did not leave its row pending"
        );

        let checkpoint = narrative_row(&turn.store);
        let NarrativeCheckpoint::InterpreterInFlight {
            turn: renewed,
            interruption,
            completed,
            invocation,
            ..
        } = checkpoint.clone()
        else {
            panic!("the re-lowering did not persist an in-flight row")
        };
        let interruption = interruption.expect("the re-lowered row records no interruption");
        assert!(
            completed.is_empty(),
            "the re-lowering restarted carrying evidence"
        );
        assert_eq!(
            interruption.discarded.len(),
            1,
            "the first round was dropped"
        );
        assert!(renewed.binding().interrupted_from.is_some());
        // The round continues the row's numbering, so two conversations under
        // one command id cannot collide.
        assert_eq!(interpreter_round(&Some(interruption), &completed), 1);
        assert!(
            invocation
                .invocation
                .request
                .conversation_id
                .ends_with("-interpreter-1"),
            "the re-lowering reused the first conversation: {}",
            invocation.invocation.request.conversation_id
        );
        // The whole rebuild, byte for byte.
        assert!(ControllerWork::Narrative(checkpoint).integrity_is_valid());

        drop(turn.runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Test 7. Three forgeries, each refused at the gate that owns it: an
    /// ancestry no row ever held, a chained re-lowering, and a row whose
    /// interruption and turn disagree about the same fact.
    #[test]
    fn a_forged_interruption_ancestry_is_refused() {
        let opportunity = fixture_opportunity(ControllerMode::NarrativePersona);
        let mut moved = opportunity.clone();
        moved.scope_digest = ScopeDigest::fixture("sha256:fixture-state-moved");
        let source = "I say, \"The brace is giving way.\"";
        let command_id = CommandId::new();
        let first = fixture_persona_turn(&opportunity, source);

        let ready = NarrativeCheckpoint::ReadyToSubmit {
            command_id,
            turn: first.clone(),
            interpreter_prompt: "prompt".into(),
            components: fixture_components(),
            interruption: None,
            opportunity: opportunity.clone(),
            granted: vec![speak_snapshot(opportunity.affordance_ids[0])],
            completed: Vec::new(),
        };
        let renewed_binding = |prior: &PersonaTurnBinding| PersonaTurnBinding {
            scope_digest: moved.scope_digest.as_str().to_owned(),
            opportunity_digest: moved.digest().unwrap(),
            interrupted_from: Some(Box::new(prior.clone())),
            ..prior.clone()
        };
        let interruption = Interruption {
            components: fixture_components(),
            overheard: Vec::new(),
            discarded: Vec::new(),
        };
        let in_flight = |turn: PersonaTurn, interruption: Option<Interruption>| {
            NarrativeCheckpoint::InterpreterInFlight {
                command_id,
                turn,
                interpreter_prompt: "prompt".into(),
                components: fixture_components(),
                interruption,
                opportunity: moved.clone(),
                granted: vec![speak_snapshot(moved.affordance_ids[0])],
                completed: Vec::new(),
                invocation: PreparedInference::prepare("ghostlight-controller-test", 4_102_444_800_000, 
                    interpreter_request(command_id, 1, "interpreter", Vec::new()).unwrap(),
                )
                .unwrap(),
            }
        };

        // An ancestry naming a binding this row's turn never held.
        let stranger = fixture_persona_turn(&moved, source);
        let forged = PersonaTurn::record(renewed_binding(stranger.binding()), source);
        assert!(
            !valid_narrative_progression(&ready, &in_flight(forged, Some(interruption.clone()))),
            "a fabricated ancestry was admitted"
        );

        // A re-lowered turn whose predecessor was itself re-lowered.
        let once = renewed_binding(first.binding());
        let twice = PersonaTurn::record(renewed_binding(&once), source);
        assert!(!twice.receipt_is_valid());
        assert_eq!(
            PersonaTurn::rehydrate(
                twice.binding().clone(),
                twice.source_prose(),
                twice.source_digest(),
                twice.receipt_digest(),
            ),
            Err(PersonaTurnIntegrityError::InterruptionChained)
        );

        // The two records of one fact may not disagree, in either direction.
        let honest = PersonaTurn::record(once, source);
        assert!(
            !in_flight(first, Some(interruption)).integrity_is_valid(),
            "a row claimed an interruption its turn does not carry"
        );
        assert!(
            !in_flight(honest, None).integrity_is_valid(),
            "a re-lowered turn's row dropped its interruption"
        );
    }

    /// Test 8. The leak proof over the delta surface, in the idiom of
    /// `a_subject_does_not_perceive_speech_it_was_not_in_reach_of` and over real
    /// committed state. An actor out of the listener's reach speaks; the
    /// listener is interrupted by something else entirely, and neither that
    /// actor's label nor its utterance may appear on the listener's surface.
    #[tokio::test]
    async fn the_interruption_section_names_no_actor_it_was_not_told_by() {
        let (_directory, mailbox, task) = apart_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::OperationalAgent,
        ])
        .await;
        let (listener, opportunity) = narrative_opportunity(&mailbox).await;
        let far = mailbox
            .snapshot()
            .await
            .unwrap()
            .subjects
            .iter()
            .find(|subject| subject.id != listener)
            .expect("a subject out of reach")
            .id;

        let source = "I say, \"The stair is sound.\"";
        let speech = "The stair is sound.";
        let turn = interrupted_turn(
            &mailbox,
            source,
            speech,
            2,
            vec![
                (
                    1,
                    MidTurnCommit::Speech {
                        speaker: far,
                        text: "The vault seal is broken.".into(),
                    },
                ),
                (2, MidTurnCommit::Commitment { subject: listener }),
            ],
        );
        let run = turn
            .runner
            .run_narrative(CommandId::new(), &opportunity)
            .await
            .unwrap();
        assert!(matches!(run, NarrativeRun::Completed(_)));

        let seen = turn.seen.lock().unwrap();
        let second_interpreter = seen[3].clone();
        drop(seen);
        let section = interruption_section_of(&second_interpreter)
            .expect("the re-lowered prompt has no section");
        assert!(section.contains("- what this person owes changed"));
        assert!(!section.contains("What was said or done before this person since:"));
        for leaked in [
            "The vault seal is broken.",
            "Subject 1",
            encoded_id(&far).unwrap().as_str(),
        ] {
            assert!(
                !section.contains(leaked),
                "the interruption section leaked `{leaked}`"
            );
        }
        // Nor does the out-of-reach utterance reach any surface of this turn.
        assert!(!second_interpreter.contains("The vault seal is broken."));

        drop(turn.runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Test 11, the negative check the deleted stage detectors owe. A digest
    /// that moves before the Persona inference is lowered rather than aborted:
    /// the run proceeds and the interruption is reported once at submit, not
    /// three times and not as `NoOpportunity`.
    #[tokio::test]
    async fn a_scope_that_moves_before_the_persona_inference_is_lowered_not_aborted() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::OperationalAgent,
        ])
        .await;
        let (actor, opportunity) = narrative_opportunity(&mailbox).await;
        let source = "I say, \"We leave before the bell.\"";
        let speech = "We leave before the bell.";
        // The commit lands during the Projector round, before the Persona has
        // been asked anything at all.
        let turn = interrupted_turn(
            &mailbox,
            source,
            speech,
            2,
            vec![(0, MidTurnCommit::Commitment { subject: actor })],
        );
        let run = turn
            .runner
            .run_narrative(CommandId::new(), &opportunity)
            .await
            .unwrap();
        let NarrativeRun::Completed(decision) = run else {
            panic!("an early scope change aborted the turn")
        };
        assert_eq!(
            turn.calls.load(Ordering::SeqCst),
            4,
            "one re-lowering, no more"
        );
        assert!(
            decision.persona_turn().binding().interrupted_from.is_some(),
            "the turn committed without recording the interruption"
        );
        let log = mailbox.operator_log().await.unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].speaker, actor);

        drop(turn.runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Test 13. This pass adds `Deserialize` to `ScopeComponents` and no field,
    /// so `ScopePreimage`'s serialization is unchanged and every scope digest is
    /// byte-identical. The pin is over a hand-built preimage with fixed ids, so
    /// any future field, order, or serde-attribute change on either type fails
    /// here rather than silently reissuing every bound proposal in every live
    /// world.
    #[test]
    fn the_scope_digest_is_unchanged_by_this_pass() {
        let fixed = |value: &str| Value::String(value.into());
        let world: WorldId =
            serde_json::from_value(fixed("33333333-3333-4333-8333-333333333333")).unwrap();
        let subject: SubjectId =
            serde_json::from_value(fixed("44444444-4444-4444-8444-444444444444")).unwrap();
        let controller: ControllerId =
            serde_json::from_value(fixed("55555555-5555-4555-8555-555555555555")).unwrap();
        let affordance: AffordanceId =
            serde_json::from_value(fixed("66666666-6666-4666-8666-666666666666")).unwrap();
        let assignment = ControllerAssignment::NarrativePersona {
            controller_id: controller,
        };
        let entry = kernel_speak_entry();
        let components = fixture_components();
        let digest = world_digest(&ScopePreimage {
            world_id: world,
            subject_id: subject,
            controller: &assignment,
            affordances: BTreeMap::from([(affordance, &entry)]),
            components: &components,
        })
        .unwrap();
        assert_eq!(digest, PINNED_SCOPE_DIGEST);
    }

    /// The value `the_scope_digest_is_unchanged_by_this_pass` guards.
    const PINNED_SCOPE_DIGEST: &str =
        "sha256:39c881f8052be4e1fb278e78d20dcf9e081750affebafa33bd244de11ae18c9e";

    // ------------------------------------------- Soul falsification, step 9
    //
    // The pass proves the leak invariant over two causes: a speech the subject
    // was told, and an owner patch moving its commitments. These carry it over
    // the rest of the causes the handler claims to serve, over the values the
    // persisted row actually holds, and over the asymmetry the deleted stage
    // detectors left between the two detail lanes.

    use crate::patch::{AuthorityGrantRef, AuthorityTargetRef, RouteDeclaration};
    use crate::{AccessKind, AuthorityKindName, AuthorityTarget};

    /// An Active world carrying the furniture every un-authored cause needs: a
    /// route the actor stands on, a resource its neighbour holds, and a
    /// jurisdiction the actor is granted. `active_cell_mailbox` has none of
    /// these, so its subjects can only ever be interrupted through `knows` and
    /// `commitments`.
    struct InterruptionWorld {
        actor: SubjectId,
        neighbour: SubjectId,
        ramp: EdgeId,
        tithe: EntityId,
        hall: EntityId,
    }

    async fn interruption_world() -> (
        tempfile::TempDir,
        WorldMailbox,
        tokio::task::JoinHandle<()>,
        InterruptionWorld,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (mailbox, task) = WorldMailbox::open(directory.path().join("world.cc")).unwrap();
        let owner = PrincipalId::new("owner");
        let authenticated = AuthenticatedCaller::fixture(CallerId::Principal(owner.clone()));
        let place = |handle: &str, label: &str, container: Option<&str>| {
            Declaration::Entity(EntityDeclaration {
                handle: DraftHandle::new(handle),
                label: label.into(),
                kind: EntityKind::Place,
                container: container.map(|inside| Ref::Draft(DraftHandle::new(inside))),
                scale: None,
            })
        };
        let inhabitant = |handle: &str, label: &str, controller: NewController| {
            Declaration::Subject(SubjectDeclaration {
                handle: DraftHandle::new(handle),
                label: label.into(),
                kind: SubjectKind::Person,
                controller,
                affordances: kernel_speak_grant(),
                position: Some(Ref::Draft(DraftHandle::new("commons"))),
                import_key: None,
            })
        };
        let ledger = EvidenceRef::new("the fixture ledger");
        let creation = mailbox
            .create_fixture(
                CreateWorld {
                    lens_weights: crate::tests::stock_weights(),
                    id: CommandId::new(),
                    owner: owner.clone(),
                    title: "Interruption Fixture".into(),
                    brief: String::new(),
                    patch: WorldPatch {
                        declarations: vec![
                            place("commons", "The Commons", None),
                            // Inside the commons, and empty: the deficit that
                            // gives an elaborator session something to author
                            // under `PlaceSubtree(commons)`.
                            place("road", "The Road", Some("commons")),
                            place("hall", "The Hall", None),
                            Declaration::Entity(EntityDeclaration {
                                handle: DraftHandle::new("tithe"),
                                label: "The Rhythm Tithe".into(),
                                kind: EntityKind::Resource,
                                container: None,
                                scale: None,
                            }),
                            Declaration::Route(RouteDeclaration {
                                handle: DraftHandle::new("ramp"),
                                label: "The Yard Ramp".into(),
                                from: Ref::Draft(DraftHandle::new("commons")),
                                to: Ref::Draft(DraftHandle::new("road")),
                                access: AccessKind::Public,
                                cost: Cost(4),
                            }),
                            inhabitant("actor", "Subject 0", NewController::NarrativePersona),
                            inhabitant("neighbour", "Subject 1", NewController::OperationalAgent),
                        ],
                        operations: vec![
                            crate::patch::ComponentOp::Admit {
                                holder: Ref::Draft(DraftHandle::new("neighbour")),
                                resource: Ref::Draft(DraftHandle::new("tithe")),
                                qty: Quantity(5),
                                evidence: ledger.clone(),
                            },
                            crate::patch::ComponentOp::GrantAuthority {
                                holder: Ref::Draft(DraftHandle::new("actor")),
                                grant: AuthorityGrantRef {
                                    kind: AuthorityKindName("levy".into()),
                                    over: AuthorityTargetRef::PlaceSubtree(Ref::Draft(
                                        DraftHandle::new("hall"),
                                    )),
                                },
                            },
                        ],
                        evidence: vec![ledger],
                    },
                    scale_intent: WorldScaleIntentRef::default(),
                    grammar: None,
                    era: None,
                    detail_profile: None,
                },
                &authenticated,
            )
            .await
            .unwrap();
        let mut snapshot = mailbox.snapshot().await.unwrap();
        for body in [CommandBody::ApproveDraft, CommandBody::ActivateWorld] {
            mailbox
                .submit_fixture(
                    CommandEnvelope {
                        id: CommandId::new(),
                        world_id: creation.world_id,
                        expected_revision: snapshot.revision,
                        caller: CallerId::Principal(owner.clone()),
                        body,
                    },
                    &authenticated,
                )
                .await
                .unwrap();
            snapshot = mailbox.snapshot().await.unwrap();
        }
        assert_eq!(snapshot.phase, WorldPhase::Active);
        let of = |label: &str| {
            snapshot
                .subjects
                .iter()
                .find(|subject| subject.label == label)
                .unwrap_or_else(|| panic!("the fixture declares {label}"))
        };
        let actor = of("Subject 0");
        let neighbour = of("Subject 1");
        let furniture = InterruptionWorld {
            actor: actor.id,
            neighbour: neighbour.id,
            ramp: *actor
                .components
                .routes
                .keys()
                .next()
                .expect("the actor stands on a route"),
            tithe: *neighbour
                .components
                .holdings
                .keys()
                .next()
                .expect("the neighbour holds the tithe"),
            hall: match actor
                .components
                .authority
                .iter()
                .next()
                .expect("the actor is granted a jurisdiction")
                .over
            {
                AuthorityTarget::PlaceSubtree(place) => place,
                AuthorityTarget::Subject(_) => panic!("the fixture grants over a place"),
            },
        };
        (directory, mailbox, task, furniture)
    }

    /// One interrupted narrative turn over `interruption_world`, driven to the
    /// re-lowering and stopped there with its row persisted: `rounds` of 1 means
    /// the re-lowered Interpreter call finds no script and leaves the row for
    /// the test to read. Returns the turn and the prompt bytes the port saw.
    async fn interrupted_by(
        mailbox: &WorldMailbox,
        source: &str,
        speech: &str,
        rounds: usize,
        commit: MidTurnCommit,
    ) -> (
        InterruptedTurn,
        Vec<String>,
        Result<NarrativeRun, ControllerError>,
    ) {
        let (_, opportunity) = narrative_opportunity(mailbox).await;
        let turn = interrupted_turn(mailbox, source, speech, rounds, vec![(2, commit)]);
        let run = turn
            .runner
            .run_narrative(CommandId::new(), &opportunity)
            .await;
        let seen = turn.seen.lock().unwrap().clone();
        (turn, seen, run)
    }

    /// Priority one, the leak invariant, over the causes the pass leaves
    /// untested: a transfer out of a neighbour's custody, a route closed under
    /// the actor's feet, the actor's own grant revoked, and an elaborator patch
    /// admitted under its root. Each moves a different component; each is
    /// something no subject may perceive as having an author. The section must
    /// carry the anonymous line for the field that moved, no `What was said`
    /// block at all, and no label, id, or value belonging to anyone.
    #[tokio::test]
    async fn every_un_authored_cause_is_re_lowered_with_no_actor_and_no_value() {
        type Cause = fn(&InterruptionWorld) -> MidTurnCommit;
        let causes: [(&str, &str, Cause); 3] = [
            (
                "a transfer",
                "- what this person holds changed",
                (|world| {
                    MidTurnCommit::Ops(vec![crate::patch::ComponentOp::Transfer {
                        from: Ref::Existing(world.neighbour),
                        to: Ref::Existing(world.actor),
                        resource: Ref::Existing(world.tithe),
                        qty: Quantity(2),
                    }])
                }) as Cause,
            ),
            ("a closed route", "- a way out of here changed", |world| {
                MidTurnCommit::Ops(vec![crate::patch::ComponentOp::CloseRoute {
                    route: Ref::Existing(world.ramp),
                }])
            }),
            (
                "a revoked grant",
                "- what this person is authorized over changed",
                |world| {
                    MidTurnCommit::Ops(vec![crate::patch::ComponentOp::RevokeAuthority {
                        holder: Ref::Existing(world.actor),
                        grant: AuthorityGrantRef {
                            kind: AuthorityKindName("levy".into()),
                            over: AuthorityTargetRef::PlaceSubtree(Ref::Existing(world.hall)),
                        },
                    }])
                },
            ),
        ];

        for (name, expected_line, cause) in causes {
            let (_directory, mailbox, task, world) = interruption_world().await;
            let source = "I say, \"The western brace is giving way.\"";
            let (turn, seen, run) = interrupted_by(
                &mailbox,
                source,
                "The western brace is giving way.",
                2,
                cause(&world),
            )
            .await;
            assert!(
                matches!(run, Ok(NarrativeRun::Completed(_))),
                "{name} did not re-lower to a commit: {run:?}"
            );
            assert_eq!(
                turn.calls.load(Ordering::SeqCst),
                4,
                "{name} spent something other than one re-lowering"
            );
            let section = interruption_section_of(&seen[3])
                .unwrap_or_else(|| panic!("{name} produced no interruption section"));
            assert!(
                section.contains(expected_line),
                "{name} did not report `{expected_line}`: {section}"
            );
            assert!(
                !section.contains("What was said or done before this person since:"),
                "{name} produced an overheard block: {section}"
            );
            // Nothing that could name a mover, a value, or a thing: the section
            // renders fixed English per changed field and nothing else.
            for leaked in [
                "Subject 0",
                "Subject 1",
                "The Rhythm Tithe",
                "The Yard Ramp",
                "The Roadside Shed",
                "The Hall",
                "levy",
                encoded_id(&world.neighbour).unwrap().as_str(),
                encoded_id(&world.actor).unwrap().as_str(),
                encoded_id(&world.tithe).unwrap().as_str(),
                encoded_id(&world.ramp).unwrap().as_str(),
                encoded_id(&world.hall).unwrap().as_str(),
            ] {
                assert!(
                    !section.contains(leaked),
                    "{name} leaked `{leaked}` into the interruption section: {section}"
                );
            }
            drop(turn.runner);
            drop(mailbox);
            task.await.unwrap();
        }
    }

    /// The membrane's exact boundary, and the sharpest thing to falsify here:
    /// the persisted `Interruption` carries a whole `ScopeComponents`, and a
    /// commitment inside it names its counterparty by id. That value is the
    /// subject's own digest-bound state and belongs in the row. It must reach
    /// no prompt byte, because the renderer takes values and emits only the
    /// name of the field that moved.
    #[tokio::test]
    async fn the_row_carries_a_counterparty_the_prompt_never_names() {
        let (_directory, mailbox, task, world) = interruption_world().await;
        let source = "I say, \"Then it is agreed.\"";
        // One scripted round only, so the re-lowered row is left persisted.
        let (turn, seen, run) = interrupted_by(
            &mailbox,
            source,
            "Then it is agreed.",
            1,
            MidTurnCommit::Ops(vec![crate::patch::ComponentOp::CreateCommitment {
                subject: Ref::Existing(world.actor),
                counterparty: Some(Ref::Existing(world.neighbour)),
                kind: CommitmentKind::Obligation,
                due: crate::FictionalMinutes(900),
                period: None,
                checks: Vec::new(),
                statement: Statement::new("What was promised, as the promisor would say it.").unwrap(),
            }]),
        )
        .await;
        assert!(
            matches!(run, Ok(NarrativeRun::Pending(_))),
            "the re-lowered round did not leave its row pending: {run:?}"
        );

        let NarrativeCheckpoint::InterpreterInFlight { interruption, .. } =
            narrative_row(&turn.store)
        else {
            panic!("the re-lowering did not persist an in-flight row")
        };
        let interruption = interruption.expect("the re-lowered row records no interruption");
        assert!(
            interruption
                .components
                .commitments
                .values()
                .any(|commitment| commitment.counterparty == Some(world.neighbour)),
            "the row does not carry the counterparty this test is about"
        );

        let section =
            interruption_section_of(&seen[3]).expect("the re-lowered prompt has no section");
        assert!(section.contains("- what this person owes changed"));
        for leaked in [
            "Subject 1",
            encoded_id(&world.neighbour).unwrap().as_str(),
            "obligation",
            "900",
        ] {
            assert!(
                !section.contains(leaked),
                "the section rendered `{leaked}` out of the components it diffs: {section}"
            );
        }

        drop(turn.runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// Fork B's claim, checked against the digest rather than against itself.
    /// `the_scope_digest_is_unchanged_by_this_pass` pins the serialization over
    /// a hand-built preimage; this asserts the other half — that the value the
    /// snapshot now hands the lane *is* what the kernel hashed for that subject
    /// at that revision. Rebuilding the preimage from the view alone and
    /// reproducing the live opportunity's digest is what "view and digest cannot
    /// drift" has to mean, and it is the property the five deleted projections
    /// used to spread across five fields.
    #[tokio::test]
    async fn the_snapshot_component_field_reproduces_every_live_scope_digest() {
        let (_directory, mailbox, task, world) = interruption_world().await;
        // Checked once on the fixture as declared, then again after a transfer
        // and a route closure have moved two more component kinds.
        for cause in [
            MidTurnCommit::Ops(vec![crate::patch::ComponentOp::Transfer {
                from: Ref::Existing(world.neighbour),
                to: Ref::Existing(world.actor),
                resource: Ref::Existing(world.tithe),
                qty: Quantity(1),
            }]),
            MidTurnCommit::Ops(vec![crate::patch::ComponentOp::CloseRoute {
                route: Ref::Existing(world.ramp),
            }]),
        ] {
            let snapshot = mailbox.snapshot().await.unwrap();
            assert_eq!(snapshot.opportunities.len(), 2, "two subjects hold a turn");
            for opportunity in &snapshot.opportunities {
                let subject = snapshot
                    .subjects
                    .iter()
                    .find(|subject| subject.id == opportunity.scope.subject_id)
                    .expect("every opportunity names a subject in the view");
                let controller_id = opportunity.controller_id;
                let assignment = match opportunity.controller_mode {
                    ControllerMode::NarrativePersona => {
                        ControllerAssignment::NarrativePersona { controller_id }
                    }
                    ControllerMode::OperationalAgent => {
                        ControllerAssignment::OperationalAgent { controller_id }
                    }
                    ControllerMode::Human => continue,
                };
                let entries = snapshot
                    .affordances
                    .iter()
                    .filter(|entry| opportunity.affordance_ids.contains(&entry.id))
                    .map(|entry| (entry.id, &entry.entry))
                    .collect::<BTreeMap<_, _>>();
                assert_eq!(
                    world_digest(&ScopePreimage {
                        world_id: snapshot.world_id,
                        subject_id: subject.id,
                        controller: &assignment,
                        affordances: entries,
                        components: &subject.components,
                    })
                    .unwrap(),
                    opportunity.scope_digest.as_str(),
                    "the view's components do not hash to the digest the kernel published"
                );
            }
            apply_mid_turn(&mailbox, &cause).await;
        }

        drop(mailbox);
        task.await.unwrap();
    }

    /// Fork A's cut, taken at the exact call sites it deleted, and the
    /// asymmetry it leaves behind. Both halves resume a persisted in-flight row
    /// after the world moved under it, which is where `ensure_scope_unchanged`
    /// used to stand in each lane. The operational lane still aborts there and
    /// spends nothing. The narrative lane no longer does: it spends its
    /// Interpreter round on a binding already known to be stale, is refused at
    /// submit, re-lowers, and commits. That extra round is the price the fork
    /// accepts, and it is bounded at one.
    #[tokio::test]
    async fn a_resumed_row_aborts_in_one_lane_and_is_lowered_in_the_other() {
        let (_directory, mailbox, task, world) = interruption_world().await;
        let (_, narrative) = narrative_opportunity(&mailbox).await;
        let operational = mailbox
            .snapshot()
            .await
            .unwrap()
            .opportunities
            .iter()
            .find(|entry| entry.scope.subject_id == world.neighbour)
            .expect("the neighbour has a live opportunity")
            .clone();
        let source = "I say, \"We leave by the upper stair.\"";
        let speech = "We leave by the upper stair.";

        // Each lane is driven to a persisted in-flight row and left there by a
        // script that runs out.
        let narrative_command = CommandId::new();
        let first = interrupted_turn(&mailbox, source, speech, 0, Vec::new());
        assert!(matches!(
            first
                .runner
                .run_narrative(narrative_command, &narrative)
                .await,
            Ok(NarrativeRun::Pending(_))
        ));
        assert!(matches!(
            narrative_row(&first.store),
            NarrativeCheckpoint::InterpreterInFlight { .. }
        ));
        let operational_command = CommandId::new();
        let opening_store = Arc::new(RecordingWorkStore {
            persisted: Arc::new(AtomicBool::new(true)),
            work: Mutex::new(BTreeMap::new()),
        });
        let opening_calls = Arc::new(AtomicUsize::new(0));
        let opening = ControllerRunner::open(
            mailbox.clone(),
            // No scripted round at all: the opening call faults retryably, so
            // the lane leaves its `AgentInFlight` row persisted and unanswered.
            Arc::new(InterruptingPort {
                mailbox: mailbox.clone(),
                outputs: Mutex::new(Vec::new()),
                calls: opening_calls.clone(),
                commits: Vec::new(),
                seen: Arc::new(Mutex::new(Vec::new())),
            }),
            opening_store.clone(),
            models(),
        )
        .expect("the fixture ports open");
        let opened = opening
            .run_operational(operational_command, &operational)
            .await;
        assert!(
            matches!(opened, Ok(OperationalRun::Pending(_))),
            "the operational opening round did not leave a row pending: {opened:?}"
        );
        assert_eq!(
            opening_calls.load(Ordering::SeqCst),
            1,
            "the operational opening round never reached the port"
        );
        drop(first.runner);
        drop(opening);

        // Then the world moves under both rows.
        apply_mid_turn(
            &mailbox,
            &MidTurnCommit::Ops(vec![crate::patch::ComponentOp::CloseRoute {
                route: Ref::Existing(world.ramp),
            }]),
        )
        .await;

        // The operational lane checks the digest at the top of its loop and
        // stops without asking the provider anything.
        let operational_calls = Arc::new(AtomicUsize::new(0));
        let refused = ControllerRunner::open(
            mailbox.clone(),
            Arc::new(InterruptingPort {
                mailbox: mailbox.clone(),
                outputs: Mutex::new(vec![output(
                    vec![InferenceEvent::Text("Nothing further.".into())],
                    "operational-resume",
                )]),
                calls: operational_calls.clone(),
                commits: Vec::new(),
                seen: Arc::new(Mutex::new(Vec::new())),
            }),
            opening_store.clone(),
            models(),
        )
        .expect("the fixture ports open")
        .run_operational(operational_command, &operational)
        .await;
        assert!(
            matches!(refused, Err(ControllerError::ScopeMoved)),
            "the operational lane stopped holding its early abort: {refused:?}"
        );
        assert_eq!(
            operational_calls.load(Ordering::SeqCst),
            0,
            "a lane with nothing to preserve spent an inference on a doomed turn"
        );

        // The narrative lane has prose to preserve, so it runs on.
        let narrative_calls = Arc::new(AtomicUsize::new(0));
        let run = ControllerRunner::open(
            mailbox.clone(),
            Arc::new(InterruptingPort {
                mailbox: mailbox.clone(),
                outputs: Mutex::new(vec![
                    speak_span(source, speech, "resume-zero"),
                    speak_span(source, speech, "resume-one"),
                ]),
                calls: narrative_calls.clone(),
                commits: Vec::new(),
                seen: Arc::new(Mutex::new(Vec::new())),
            }),
            first.store.clone(),
            models(),
        )
        .expect("the fixture ports open")
        .run_narrative(narrative_command, &narrative)
        .await
        .expect("a resumed narrative row on a moved scope is no longer an error");
        let NarrativeRun::Completed(decision) = run else {
            panic!("the resumed narrative row did not re-lower to a commit")
        };
        assert!(
            decision.persona_turn().binding().interrupted_from.is_some(),
            "the turn committed without recording the interruption"
        );
        assert_eq!(
            narrative_calls.load(Ordering::SeqCst),
            2,
            "fork A's accepted cost is one extra Interpreter round, no more"
        );

        drop(mailbox);
        task.await.unwrap();
    }

    /// The lookup-first tests use two subjects in one room, so one subject's
    /// act moves the other's scope digest as well as its own.
    fn fresh_opportunity(snapshot: &WorldSnapshot, subject: SubjectId) -> DecisionOpportunity {
        snapshot
            .opportunities
            .iter()
            .find(|opportunity| opportunity.scope.subject_id == subject)
            .expect("the subject still holds an opportunity")
            .clone()
    }

    fn operational_speaks(text: &str, receipt: &str) -> Result<InferenceOutput, InferenceFault> {
        output(
            vec![InferenceEvent::ToolCall {
                call_id: "speak".into(),
                name: INTERPRETER_SPEAK_TOOL.into(),
                arguments: json!({ "text": text }).to_string(),
            }],
            receipt,
        )
    }

    fn narrative_turn_outputs(
        tag: &str,
        speech: &str,
    ) -> Vec<Result<InferenceOutput, InferenceFault>> {
        vec![
            output(
                vec![InferenceEvent::Text(format!("{tag} watches the water."))],
                &format!("{tag}-projector"),
            ),
            output(
                vec![InferenceEvent::Text(format!("I say, \"{speech}\""))],
                &format!("{tag}-persona"),
            ),
            output(
                vec![
                    InferenceEvent::ToolCall {
                        call_id: "call_speak".into(),
                        name: INTERPRETER_SPEAK_TOOL.into(),
                        arguments: json!({ "source_quote": speech }).to_string(),
                    },
                    InferenceEvent::ToolCall {
                        call_id: "call_finish".into(),
                        name: FINISH_INTERPRETATION_TOOL.into(),
                        arguments: "{}".into(),
                    },
                ],
                &format!("{tag}-interpreter"),
            ),
        ]
    }

    #[tokio::test]
    async fn a_committed_operational_row_is_answered_with_its_receipt_after_its_scope_moved() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        // Exactly two provider answers: a third call would panic the port.
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![
                operational_speaks("The hinge is flooding.", "first"),
                operational_speaks("Then we close the span.", "second"),
            ],
        );
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let first_command = CommandId::new();
        let OperationalRun::Completed(committed) = runner
            .run_operational(first_command, &first)
            .await
            .unwrap()
        else {
            panic!("the first act remained pending")
        };
        let SubmissionDisposition::Completed(SubmitReceipt::Applied(original)) =
            committed.submission
        else {
            panic!("the first act did not commit")
        };
        // Another subject speaks in the commons.
        let after_first = mailbox.snapshot().await.unwrap();
        let second_now = fresh_opportunity(&after_first, second.scope.subject_id);
        assert!(matches!(
            runner
                .run_operational(CommandId::new(), &second_now)
                .await
                .unwrap(),
            OperationalRun::Completed(_)
        ));

        let moved = mailbox.snapshot().await.unwrap();
        let fresh = fresh_opportunity(&moved, first.scope.subject_id);
        assert_ne!(fresh.scope_digest, first.scope_digest, "the scope did not move");
        let OperationalRun::Completed(answered) = runner
            .run_operational(first_command, &fresh)
            .await
            .unwrap()
        else {
            panic!("the committed row was not answered")
        };
        assert!(
            matches!(
                &answered.submission,
                SubmissionDisposition::PreviouslyConfirmed(receipt) if *receipt == original
            ),
            "{:?}",
            answered.submission
        );
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 2);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_committed_narrative_row_is_answered_with_its_receipt_after_its_scope_moved() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::NarrativePersona,
        ])
        .await;
        let mut outputs = narrative_turn_outputs("Mara", "The rain has teeth tonight.");
        outputs.extend(narrative_turn_outputs("Tobin", "Then we close the span."));
        let (runner, _store) = grouped_runner(&mailbox, outputs);
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let first_command = CommandId::new();
        let NarrativeRun::Completed(committed) = runner
            .run_narrative(first_command, &first)
            .await
            .unwrap()
        else {
            panic!("the first turn remained pending")
        };
        let SubmissionDisposition::Completed(SubmitReceipt::Applied(original)) =
            committed.submission
        else {
            panic!("the first turn did not commit")
        };
        let after_first = mailbox.snapshot().await.unwrap();
        let second_now = fresh_opportunity(&after_first, second.scope.subject_id);
        assert!(matches!(
            runner
                .run_narrative(CommandId::new(), &second_now)
                .await
                .unwrap(),
            NarrativeRun::Completed(_)
        ));

        let moved = mailbox.snapshot().await.unwrap();
        let fresh = fresh_opportunity(&moved, first.scope.subject_id);
        assert_ne!(fresh.scope_digest, first.scope_digest, "the scope did not move");
        let NarrativeRun::Completed(answered) = runner
            .run_narrative(first_command, &fresh)
            .await
            .unwrap()
        else {
            panic!("the committed row was not answered")
        };
        assert!(
            matches!(
                &answered.submission,
                SubmissionDisposition::PreviouslyConfirmed(receipt) if *receipt == original
            ),
            "{:?}",
            answered.submission
        );
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 2);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_row_in_flight_whose_scope_moved_is_refused_before_inference() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        // The first call is pending, the second commits, and a third would
        // panic the port: the refused rerun must not reach the provider.
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![
                Err(InferenceFault::retryable("the provider is busy")),
                operational_speaks("Then we close the span.", "second"),
            ],
        );
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let first_command = CommandId::new();
        assert!(matches!(
            runner
                .run_operational(first_command, &first)
                .await
                .unwrap(),
            OperationalRun::Pending(_)
        ));
        assert!(matches!(
            runner
                .run_operational(CommandId::new(), &second)
                .await
                .unwrap(),
            OperationalRun::Completed(_)
        ));
        let moved = mailbox.snapshot().await.unwrap();
        let fresh = fresh_opportunity(&moved, first.scope.subject_id);
        assert_ne!(fresh.scope_digest, first.scope_digest, "the scope did not move");
        let error = runner
            .run_operational(first_command, &fresh)
            .await
            .unwrap_err();
        assert!(matches!(error, ControllerError::ScopeMoved), "{error:?}");
        // The row's own stale opportunity reads the same: the world decides.
        let error = runner
            .run_operational(first_command, &first)
            .await
            .unwrap_err();
        assert!(matches!(error, ControllerError::ScopeMoved), "{error:?}");
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 1);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_committed_row_is_never_read_for_another_decision() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![operational_speaks("The hinge is flooding.", "first")],
        );
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let other = snapshot.opportunities[1].clone();
        let command = CommandId::new();
        assert!(matches!(
            runner.run_operational(command, &first).await.unwrap(),
            OperationalRun::Completed(_)
        ));
        let error = runner.run_operational(command, &other).await.unwrap_err();
        assert!(matches!(error, ControllerError::OpportunityMismatch));
        let mut foreign = first.clone();
        foreign.world_id = WorldId::issue();
        let error = runner.run_operational(command, &foreign).await.unwrap_err();
        assert!(matches!(error, ControllerError::OpportunityMismatch));

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_grouped_member_the_world_refuses_is_named_in_refused() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        let Cell::Group { members, .. } = &cell else {
            panic!("the cell is not coarse")
        };
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![output(
                vec![
                    speak_call("c0", "c0__speak", "The hinge is flooding."),
                    speak_call("c1", "c1__speak", "Then we close the span."),
                ],
                "two-acts",
            )],
        );
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert_eq!(run.submissions.len(), 1);
        let committed = run.submissions[0].subject;
        let refused_subject = members
            .iter()
            .map(|member| member.subject)
            .find(|subject| *subject != committed)
            .unwrap();
        assert_eq!(
            run.refused,
            vec![ConstituentRefusal {
                subject: refused_subject,
                reason: ConstituentRefusalReason::ScopeChanged,
            }]
        );
        assert!(run.needs.is_empty(), "{:?}", run.needs);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_grouped_member_whose_scope_moved_is_named_in_refused_as_scope_changed() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        let Cell::Group { id, tick, members } = cell else {
            panic!("the cell is not coarse")
        };
        // One member's bound opportunity is stale (its digest is not the
        // world's); the other is bound to the world as it is.
        let world = mailbox.snapshot().await.unwrap();
        let leaver = members[1].subject;
        let mut stale = members[1].opportunity.clone();
        stale.scope_digest = members[0].opportunity.scope_digest.clone();
        let bound = vec![
            Constituent {
                subject: members[0].subject,
                opportunity: fresh_opportunity(&world, members[0].subject),
            },
            Constituent {
                subject: leaver,
                opportunity: stale,
            },
        ];
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![output(
                vec![speak_call("c0", "c0__speak", "The hinge is flooding.")],
                "lone-act",
            )],
        );
        let cell = Cell::Group {
            id,
            tick,
            members: bound,
        };
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert_eq!(
            run.refused,
            vec![ConstituentRefusal {
                subject: leaver,
                reason: ConstituentRefusalReason::ScopeChanged,
            }]
        );
        assert!(run.needs.is_empty(), "{:?}", run.needs);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// `AmbiguousOpportunity` cannot be built through a live world (one
    /// opportunity per scope), so the mapping is pinned directly.
    #[test]
    fn selection_refusal_names_only_a_moved_scope_scope_changed() {
        assert_eq!(
            selection_refusal(&ControllerError::ScopeMoved),
            ConstituentRefusalReason::ScopeChanged
        );
        for left in [
            ControllerError::NoOpportunity {
                expected: ControllerMode::NarrativePersona,
            },
            ControllerError::AmbiguousOpportunity,
            ControllerError::OpportunityMismatch,
        ] {
            assert_eq!(
                selection_refusal(&left),
                ConstituentRefusalReason::LeftBeforeSelection
            );
        }
    }

    #[tokio::test]
    async fn a_grouped_member_that_truly_left_is_named_in_refused_as_left_before_selection() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let cell = one_group(&mailbox).await;
        let Cell::Group { id, tick, members } = cell else {
            panic!("the cell is not coarse")
        };
        // One member's subject is no longer in the world at all; the other is
        // bound to the world as it is.
        let world = mailbox.snapshot().await.unwrap();
        let leaver = SubjectId::issue();
        let mut gone = members[1].opportunity.clone();
        gone.scope.subject_id = leaver;
        let bound = vec![
            Constituent {
                subject: members[0].subject,
                opportunity: fresh_opportunity(&world, members[0].subject),
            },
            Constituent {
                subject: leaver,
                opportunity: gone,
            },
        ];
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![output(
                vec![speak_call("c0", "c0__speak", "The hinge is flooding.")],
                "lone-act",
            )],
        );
        let cell = Cell::Group {
            id,
            tick,
            members: bound,
        };
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert_eq!(
            run.refused,
            vec![ConstituentRefusal {
                subject: leaver,
                reason: ConstituentRefusalReason::LeftBeforeSelection,
            }]
        );
        assert!(run.needs.is_empty(), "{:?}", run.needs);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_grouped_cell_submits_exercises_in_attention_order() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let both_act = |tag: &str| {
            output(
                vec![
                    speak_call("c0", "c0__speak", "The hinge is flooding."),
                    speak_call("c1", "c1__speak", "Then we close the span."),
                ],
                tag,
            )
        };
        let (runner, _store) = grouped_runner(&mailbox, vec![both_act("one"), both_act("two")]);

        let first_cell = one_group(&mailbox).await;
        let Cell::Group { members, .. } = &first_cell else {
            panic!("the cell is not coarse")
        };
        let low = members[0].subject;
        let CellRun::Grouped(first) = runner.run_cell(&first_cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert_eq!(first.submissions.len(), 1);
        assert_eq!(first.refused.len(), 1);
        let refused_first = first.refused[0].subject;
        assert_eq!(first.submissions[0].subject, low);
        assert_ne!(refused_first, low);

        // Time passes; the refused member has waited, so the world attends it first.
        let owner = PrincipalId::new("owner");
        let before = mailbox.snapshot().await.unwrap();
        mailbox
            .submit_fixture(
                CommandEnvelope {
                    id: CommandId::new(),
                    world_id: before.world_id,
                    expected_revision: before.revision,
                    caller: CallerId::Principal(owner.clone()),
                    body: CommandBody::AdvanceTime {
                        minutes: crate::TickMinutes::new(60).unwrap(),
                    },
                },
                &AuthenticatedCaller::fixture(CallerId::Principal(owner)),
            )
            .await
            .unwrap();
        let second_cell = one_group(&mailbox).await;
        let CellRun::Grouped(second) = runner.run_cell(&second_cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert_eq!(second.submissions.len(), 1);
        assert_eq!(
            second.submissions[0].subject, refused_first,
            "the member refused last time did not land first this time"
        );

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// The same rows as the store sees them while its custody is uncertain.
    struct UncertainStore(Arc<RecordingWorkStore>);

    #[async_trait]
    impl ControllerWorkStore for UncertainStore {
        async fn lookup(
            &self,
            command_id: CommandId,
        ) -> Result<ControllerWorkLookup, ControllerWorkStoreError> {
            Ok(match self.0.lookup(command_id).await? {
                ControllerWorkLookup::Confirmed(work) => ControllerWorkLookup::CustodyUncertain(work),
                other => other,
            })
        }

        async fn persist(
            &self,
            work: &ControllerWork,
        ) -> Result<ControllerWorkWrite, ControllerWorkStoreError> {
            self.0.persist(work).await
        }

        async fn custody_probe(&self) -> Result<ControllerWorkCustody, ControllerWorkStoreError> {
            self.0.custody_probe().await
        }

        async fn elaboration_in_flight(
            &self,
        ) -> Result<Vec<(CommandId, ElaboratorSession)>, ControllerWorkStoreError> {
            self.0.elaboration_in_flight().await
        }
    }

    fn uncertain_runner(mailbox: &WorldMailbox, store: &Arc<RecordingWorkStore>) -> ControllerRunner {
        let port = Arc::new(RecordingPort {
            outputs: Mutex::new(Vec::new()),
            persisted_before_interpreter: Arc::new(AtomicBool::new(true)),
        });
        ControllerRunner::open(mailbox.clone(), port, Arc::new(UncertainStore(store.clone())), models())
            .expect("the fixture ports open")
    }

    #[tokio::test]
    async fn a_row_read_in_uncertain_custody_is_reported_pending_for_its_own_decision_only() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
            NewController::NarrativePersona,
            NewController::NarrativePersona,
        ])
        .await;
        let snapshot = mailbox.snapshot().await.unwrap();
        let by_mode = |mode: ControllerMode| {
            snapshot
                .opportunities
                .iter()
                .filter(|opportunity| opportunity.controller_mode == mode)
                .cloned()
                .collect::<Vec<_>>()
        };
        let operational = by_mode(ControllerMode::OperationalAgent);
        let narrative = by_mode(ControllerMode::NarrativePersona);
        let mut outputs = vec![operational_speaks("The hinge is flooding.", "operational")];
        outputs.extend(narrative_turn_outputs("Mara", "The rain has teeth tonight."));
        outputs.push(operational_speaks("Then we close the span.", "other"));
        let (runner, store) = grouped_runner(&mailbox, outputs);
        let operational_command = CommandId::new();
        let narrative_command = CommandId::new();
        runner
            .run_operational(operational_command, &operational[0])
            .await
            .unwrap();
        // The operational act moved the narrative subject's scope: bind it as
        // the world now holds it.
        let narrative_bound = fresh_opportunity(
            &mailbox.snapshot().await.unwrap(),
            narrative[0].scope.subject_id,
        );
        runner
            .run_narrative(narrative_command, &narrative_bound)
            .await
            .unwrap();
        // Another subject speaks in the commons, so every scope moves.
        let other_bound = fresh_opportunity(
            &mailbox.snapshot().await.unwrap(),
            operational[1].scope.subject_id,
        );
        runner
            .run_operational(CommandId::new(), &other_bound)
            .await
            .unwrap();

        let uncertain = uncertain_runner(&mailbox, &store);
        let moved = mailbox.snapshot().await.unwrap();
        let operational_now = fresh_opportunity(&moved, operational[0].scope.subject_id);
        let narrative_now = fresh_opportunity(&moved, narrative[0].scope.subject_id);
        assert_ne!(operational_now.scope_digest, operational[0].scope_digest);
        assert_ne!(narrative_now.scope_digest, narrative_bound.scope_digest);
        let OperationalRun::Pending(pending) = uncertain
            .run_operational(operational_command, &operational_now)
            .await
            .unwrap()
        else {
            panic!("an operational row in uncertain custody was not reported pending")
        };
        assert_eq!(pending.reason(), ControllerPendingReason::StoreReopenRequired);
        let NarrativeRun::Pending(pending) = uncertain
            .run_narrative(narrative_command, &narrative_now)
            .await
            .unwrap()
        else {
            panic!("a narrative row in uncertain custody was not reported pending")
        };
        assert_eq!(pending.reason(), ControllerPendingReason::StoreReopenRequired);

        let other_operational = fresh_opportunity(&moved, operational[1].scope.subject_id);
        let other_narrative = fresh_opportunity(&moved, narrative[1].scope.subject_id);
        assert!(matches!(
            uncertain
                .run_operational(operational_command, &other_operational)
                .await,
            Err(ControllerError::OpportunityMismatch)
        ));
        assert!(matches!(
            uncertain
                .run_narrative(narrative_command, &other_narrative)
                .await,
            Err(ControllerError::OpportunityMismatch)
        ));

        drop((runner, uncertain));
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_narrative_row_in_flight_whose_scope_moved_runs_to_the_kernel_and_re_lowers_once() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::NarrativePersona,
        ])
        .await;
        // The first turn's projector call is pending; the second subject's turn
        // commits and moves the first's scope.
        let mut outputs = vec![Err(InferenceFault::retryable("the provider is busy"))];
        outputs.extend(narrative_turn_outputs("Tobin", "Then we close the span."));
        let (runner, store) = grouped_runner(&mailbox, outputs);
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let command = CommandId::new();
        assert!(matches!(
            runner.run_narrative(command, &first).await.unwrap(),
            NarrativeRun::Pending(_)
        ));
        assert!(matches!(
            runner.run_narrative(CommandId::new(), &second).await.unwrap(),
            NarrativeRun::Completed(_)
        ));
        let moved = mailbox.snapshot().await.unwrap();
        let fresh = fresh_opportunity(&moved, first.scope.subject_id);
        assert_ne!(fresh.scope_digest, first.scope_digest, "the scope did not move");
        let log_before = mailbox.operator_log().await.unwrap().len();
        assert_eq!(log_before, 1);

        // The fresh caller names the row's decision, so the row runs on: the
        // three turn calls, the kernel's refusal, then one re-lowering. A fifth
        // answer is left over to show that no further call was made.
        let relowering = || narrative_turn_outputs("Mara", "The rain has teeth tonight.").remove(2);
        let mut resumed = narrative_turn_outputs("Mara", "The rain has teeth tonight.");
        resumed.push(relowering());
        resumed.push(relowering());
        let (resume, port) = runner_over(&mailbox, resumed, store.clone());
        let NarrativeRun::Completed(decision) =
            resume.run_narrative(command, &fresh).await.unwrap()
        else {
            panic!("the resumed narrative row did not re-lower to a commit")
        };
        assert!(
            decision.persona_turn().binding().interrupted_from.is_some(),
            "the turn committed without recording the interruption"
        );
        assert_eq!(
            port.outputs.lock().unwrap().len(),
            1,
            "the resume did not spend exactly four provider calls"
        );
        assert_eq!(mailbox.operator_log().await.unwrap().len(), log_before + 1);

        drop((runner, resume));
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_narrative_row_resumed_for_another_decision_is_refused_without_spend() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::NarrativePersona,
        ])
        .await;
        let mut outputs = vec![Err(InferenceFault::retryable("the provider is busy"))];
        outputs.extend(narrative_turn_outputs("Tobin", "Then we close the span."));
        let (runner, store) = grouped_runner(&mailbox, outputs);
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let command = CommandId::new();
        assert!(matches!(
            runner.run_narrative(command, &first).await.unwrap(),
            NarrativeRun::Pending(_)
        ));
        let (resume, port) =
            runner_over(&mailbox, narrative_turn_outputs("Mara", "Rain."), store.clone());
        assert!(matches!(
            resume.run_narrative(command, &second).await,
            Err(ControllerError::OpportunityMismatch)
        ));
        assert_eq!(port.outputs.lock().unwrap().len(), 3, "the refused resume spent a call");
        // The row's own decision still resumes: the refusal was identity alone.
        assert!(matches!(
            resume.run_narrative(command, &first).await.unwrap(),
            NarrativeRun::Completed(_)
        ));

        drop((runner, resume));
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_narrative_row_whose_scope_did_not_move_commits_without_re_lowering() {
        let (_directory, mailbox, task) =
            active_cell_mailbox(vec![NewController::NarrativePersona]).await;
        let mut outputs = vec![Err(InferenceFault::retryable("the provider is busy"))];
        outputs.extend(narrative_turn_outputs("Mara", "The rain has teeth tonight."));
        let (runner, _store) = grouped_runner(&mailbox, outputs);
        let opportunity = mailbox.snapshot().await.unwrap().opportunities[0].clone();
        let command = CommandId::new();
        assert!(matches!(
            runner.run_narrative(command, &opportunity).await.unwrap(),
            NarrativeRun::Pending(_)
        ));
        // The kernel accepts the unmoved scope, so nothing is refused and
        // `interrupted` is never reached: the move is the kernel's to decide.
        let NarrativeRun::Completed(decision) =
            runner.run_narrative(command, &opportunity).await.unwrap()
        else {
            panic!("an unmoved scope did not commit")
        };
        assert!(decision.persona_turn().binding().interrupted_from.is_none());

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    fn operational_declines(receipt: &str) -> Result<InferenceOutput, InferenceFault> {
        output(
            vec![
                InferenceEvent::ToolCall {
                    call_id: "need".into(),
                    name: RECORD_NEED_TOOL.into(),
                    arguments: json!({"detail":"No current intervention is warranted."})
                        .to_string(),
                },
                InferenceEvent::ToolCall {
                    call_id: "finish".into(),
                    name: FINISH_WITHOUT_PROPOSAL_TOOL.into(),
                    arguments: "{}".into(),
                },
            ],
            receipt,
        )
    }

    fn narrative_declines(tag: &str) -> Vec<Result<InferenceOutput, InferenceFault>> {
        let source = format!("{tag} lets the question pass.");
        vec![
            output(
                vec![InferenceEvent::Text(format!("{tag} watches the water."))],
                &format!("{tag}-projector"),
            ),
            output(
                vec![InferenceEvent::Text(source.clone())],
                &format!("{tag}-persona"),
            ),
            output(
                vec![
                    InferenceEvent::ToolCall {
                        call_id: "gap".into(),
                        name: INTERPRETER_RECORD_GAP_TOOL.into(),
                        arguments: json!({
                            "kind":"unresolved",
                            "source_quote":source,
                            "detail":"The prose expresses no supported world action."
                        })
                        .to_string(),
                    },
                    InferenceEvent::ToolCall {
                        call_id: "finish".into(),
                        name: FINISH_INTERPRETATION_TOOL.into(),
                        arguments: "{}".into(),
                    },
                ],
                &format!("{tag}-interpreter"),
            ),
        ]
    }

    #[tokio::test]
    async fn a_committed_operational_decline_is_answered_with_its_receipt_after_its_scope_moved() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        // Exactly two provider answers: a third call would panic the port.
        let (runner, _store) = grouped_runner(
            &mailbox,
            vec![
                operational_declines("first"),
                operational_speaks("Then we close the span.", "second"),
            ],
        );
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let first_command = CommandId::new();
        let OperationalRun::Completed(committed) = runner
            .run_operational(first_command, &first)
            .await
            .unwrap()
        else {
            panic!("the first decline remained pending")
        };
        let SubmissionDisposition::NoProposal(SubmitReceipt::Applied(original)) =
            committed.submission
        else {
            panic!("the first turn did not commit a decline")
        };
        let second_now =
            fresh_opportunity(&mailbox.snapshot().await.unwrap(), second.scope.subject_id);
        assert!(matches!(
            runner
                .run_operational(CommandId::new(), &second_now)
                .await
                .unwrap(),
            OperationalRun::Completed(_)
        ));
        let fresh = fresh_opportunity(&mailbox.snapshot().await.unwrap(), first.scope.subject_id);
        assert_ne!(fresh.scope_digest, first.scope_digest, "the scope did not move");
        let OperationalRun::Completed(answered) = runner
            .run_operational(first_command, &fresh)
            .await
            .unwrap()
        else {
            panic!("the committed decline was not answered")
        };
        assert!(
            matches!(
                &answered.submission,
                SubmissionDisposition::NoProposal(SubmitReceipt::AlreadyApplied(receipt))
                    if *receipt == original
            ),
            "{:?}",
            answered.submission
        );
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 1);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_committed_narrative_decline_is_answered_with_its_receipt_after_its_scope_moved() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::NarrativePersona,
        ])
        .await;
        let mut outputs = narrative_declines("Mara");
        outputs.extend(narrative_turn_outputs("Tobin", "Then we close the span."));
        let (runner, _store) = grouped_runner(&mailbox, outputs);
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let first_command = CommandId::new();
        let NarrativeRun::Completed(committed) = runner
            .run_narrative(first_command, &first)
            .await
            .unwrap()
        else {
            panic!("the first decline remained pending")
        };
        let SubmissionDisposition::NoProposal(SubmitReceipt::Applied(original)) =
            committed.submission
        else {
            panic!("the first turn did not commit a decline")
        };
        let second_now =
            fresh_opportunity(&mailbox.snapshot().await.unwrap(), second.scope.subject_id);
        assert!(matches!(
            runner
                .run_narrative(CommandId::new(), &second_now)
                .await
                .unwrap(),
            NarrativeRun::Completed(_)
        ));
        let fresh = fresh_opportunity(&mailbox.snapshot().await.unwrap(), first.scope.subject_id);
        assert_ne!(fresh.scope_digest, first.scope_digest, "the scope did not move");
        let NarrativeRun::Completed(answered) = runner
            .run_narrative(first_command, &fresh)
            .await
            .unwrap()
        else {
            panic!("the committed decline was not answered")
        };
        assert!(
            matches!(
                &answered.submission,
                SubmissionDisposition::NoProposal(SubmitReceipt::AlreadyApplied(receipt))
                    if *receipt == original
            ),
            "{:?}",
            answered.submission
        );
        assert_eq!(mailbox.operator_log().await.unwrap().len(), 1);

        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn select_scope_tells_a_moved_digest_from_a_gone_scope() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let mut moved = snapshot.clone();
        moved.opportunities[0].scope_digest = snapshot.opportunities[1].scope_digest.clone();
        assert_ne!(first.scope_digest, moved.opportunities[0].scope_digest);
        assert!(matches!(
            select_scope(&moved, &first, true),
            Err(ControllerError::ScopeMoved)
        ));
        assert!(select_scope(&moved, &first, false).is_ok());
        let mut gone = snapshot.clone();
        gone.opportunities.remove(0);
        assert!(matches!(
            select_scope(&gone, &first, true),
            Err(ControllerError::NoOpportunity { .. })
        ));
        let mut doubled = snapshot.clone();
        doubled.opportunities.push(first.clone());
        assert!(matches!(
            select_scope(&doubled, &first, true),
            Err(ControllerError::AmbiguousOpportunity)
        ));
        drop(mailbox);
        task.await.unwrap();
    }

    /// The probe's first case: the world moves under a run between its rounds.
    /// The check at the top of the next round refuses it, one provider call in
    /// total, and the driver would label it `ScopeMoved`.
    #[tokio::test]
    async fn an_operational_scope_move_between_rounds_is_refused_before_the_next_round() {
        let (_directory, mailbox, task, world) = interruption_world().await;
        let operational = mailbox
            .snapshot()
            .await
            .unwrap()
            .opportunities
            .iter()
            .find(|entry| entry.scope.subject_id == world.neighbour)
            .expect("the neighbour has a live opportunity")
            .clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let runner = ControllerRunner::open(
            mailbox.clone(),
            Arc::new(InterruptingPort {
                mailbox: mailbox.clone(),
                outputs: Mutex::new(vec![output(
                    vec![InferenceEvent::ToolCall {
                        call_id: "need".into(),
                        name: RECORD_NEED_TOOL.into(),
                        arguments: json!({ "detail": "no route" }).to_string(),
                    }],
                    "operational-need",
                )]),
                calls: calls.clone(),
                commits: vec![(
                    0,
                    MidTurnCommit::Ops(vec![crate::patch::ComponentOp::CloseRoute {
                        route: Ref::Existing(world.ramp),
                    }]),
                )],
                seen: Arc::new(Mutex::new(Vec::new())),
            }),
            Arc::new(RecordingWorkStore {
                persisted: Arc::new(AtomicBool::new(true)),
                work: Mutex::new(BTreeMap::new()),
            }),
            models(),
        )
        .expect("the fixture ports open");
        let result = runner.run_operational(CommandId::new(), &operational).await;
        assert!(
            matches!(result, Err(ControllerError::ScopeMoved)),
            "{result:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a doomed round spent inference");
        drop(runner);
        drop(mailbox);
        task.await.unwrap();
    }

    /// An in-flight operational row read in uncertain custody is pending for
    /// its own decision whatever digest the caller holds: nothing is spent
    /// there, and the world check runs at the point of spend after reopen.
    #[tokio::test]
    async fn an_operational_row_in_flight_in_uncertain_custody_is_pending_for_its_own_decision() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let (runner, store) = grouped_runner(
            &mailbox,
            vec![
                Err(InferenceFault::retryable("the provider is busy")),
                operational_speaks("Then we close the span.", "second"),
            ],
        );
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let command = CommandId::new();
        assert!(matches!(
            runner.run_operational(command, &first).await.unwrap(),
            OperationalRun::Pending(_)
        ));
        assert!(matches!(
            runner
                .run_operational(CommandId::new(), &second)
                .await
                .unwrap(),
            OperationalRun::Completed(_)
        ));
        let fresh = fresh_opportunity(&mailbox.snapshot().await.unwrap(), first.scope.subject_id);
        assert_ne!(fresh.scope_digest, first.scope_digest, "the scope did not move");
        let uncertain = uncertain_runner(&mailbox, &store);
        for caller in [&fresh, &first] {
            let OperationalRun::Pending(pending) =
                uncertain.run_operational(command, caller).await.unwrap()
            else {
                panic!("a row in uncertain custody was not reported pending")
            };
            assert_eq!(pending.reason(), ControllerPendingReason::StoreReopenRequired);
        }

        drop((runner, uncertain));
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_narrative_row_in_flight_in_uncertain_custody_is_pending_for_its_own_decision() {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::NarrativePersona,
        ])
        .await;
        let mut outputs = vec![Err(InferenceFault::retryable("the provider is busy"))];
        outputs.extend(narrative_turn_outputs("Tobin", "Then we close the span."));
        let (runner, store) = grouped_runner(&mailbox, outputs);
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let command = CommandId::new();
        assert!(matches!(
            runner.run_narrative(command, &first).await.unwrap(),
            NarrativeRun::Pending(_)
        ));
        assert!(matches!(
            runner
                .run_narrative(CommandId::new(), &second)
                .await
                .unwrap(),
            NarrativeRun::Completed(_)
        ));
        let fresh = fresh_opportunity(&mailbox.snapshot().await.unwrap(), first.scope.subject_id);
        assert_ne!(fresh.scope_digest, first.scope_digest, "the scope did not move");
        let uncertain = uncertain_runner(&mailbox, &store);
        for caller in [&fresh, &first] {
            let NarrativeRun::Pending(pending) =
                uncertain.run_narrative(command, caller).await.unwrap()
            else {
                panic!("a row of the caller's own decision was not reported pending")
            };
            assert_eq!(pending.reason(), ControllerPendingReason::StoreReopenRequired);
        }

        drop((runner, uncertain));
        drop(mailbox);
        task.await.unwrap();
    }

    /// A provider port that severs the world's owner task once the answer is
    /// in, so the next read of the world finds the mailbox unavailable. The
    /// fixture's only fault injection: production code has no such seam.
    struct SeversWorldAfterAnswer {
        inner: RecordingPort,
        world: tokio::task::AbortHandle,
    }

    #[async_trait]
    impl InferencePort for SeversWorldAfterAnswer {
        fn prepare(&self, request: InferenceRequest) -> Result<PreparedInference, InferenceFault> {
            self.inner.prepare(request)
        }

        async fn infer(
            &self,
            request: PreparedInference,
        ) -> Result<InferenceOutput, InferenceFault> {
            let answer = self.inner.infer(request).await;
            self.world.abort();
            tokio::task::yield_now().await;
            answer
        }
    }

    #[tokio::test]
    async fn a_grouped_cell_whose_world_cannot_be_read_at_submission_is_pending_with_nothing_submitted()
     {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let both_act = output(
            vec![
                speak_call("c0", "c0__speak", "The hinge is flooding."),
                speak_call("c1", "c1__speak", "Then we close the span."),
            ],
            "one",
        );
        let persisted = Arc::new(AtomicBool::new(true));
        let port = Arc::new(SeversWorldAfterAnswer {
            inner: RecordingPort {
                outputs: Mutex::new(vec![both_act]),
                persisted_before_interpreter: persisted.clone(),
            },
            world: task.abort_handle(),
        });
        let store = Arc::new(RecordingWorkStore {
            persisted,
            work: Mutex::new(BTreeMap::new()),
        });
        let runner = ControllerRunner::open(mailbox.clone(), port, store.clone(), models())
            .expect("the fixture ports open");
        let cell = one_group(&mailbox).await;
        let CellRun::Grouped(run) = runner.run_cell(&cell).await.unwrap() else {
            panic!("a coarse cell did not run the grouped lane")
        };
        assert_eq!(run.pending, Some(ControllerPendingReason::WorldUnavailable));
        assert!(run.submissions.is_empty(), "{:?}", run.submissions);
        assert!(run.refused.is_empty(), "{:?}", run.refused);
        assert!(
            !store.work.lock().unwrap().is_empty(),
            "the cell's row was not kept for the resume"
        );

        drop(runner);
        drop(mailbox);
        assert!(task.await.unwrap_err().is_cancelled());
    }

    /// A store that answers the write of a row that awaits the world with
    /// uncertain custody, so the run ends pending with the submission body
    /// persisted but never sent.
    struct NeverSentStore {
        inner: Arc<RecordingWorkStore>,
        armed: AtomicBool,
    }

    #[async_trait]
    impl ControllerWorkStore for NeverSentStore {
        async fn lookup(
            &self,
            command_id: CommandId,
        ) -> Result<ControllerWorkLookup, ControllerWorkStoreError> {
            self.inner.lookup(command_id).await
        }

        async fn persist(
            &self,
            work: &ControllerWork,
        ) -> Result<ControllerWorkWrite, ControllerWorkStoreError> {
            let written = self.inner.persist(work).await?;
            let awaiting = match work {
                ControllerWork::Narrative(row) => matches!(
                    row,
                    NarrativeCheckpoint::ReadyToSubmit { .. } | NarrativeCheckpoint::NoProposal { .. }
                ),
                ControllerWork::Operational(row) => matches!(
                    row,
                    OperationalCheckpoint::ReadyToSubmit { .. } | OperationalCheckpoint::NoProposal { .. }
                ),
                _ => false,
            };
            if awaiting && self.armed.load(Ordering::SeqCst) {
                return Ok(ControllerWorkWrite::CustodyUncertain);
            }
            Ok(written)
        }

        async fn custody_probe(&self) -> Result<ControllerWorkCustody, ControllerWorkStoreError> {
            self.inner.custody_probe().await
        }

        async fn elaboration_in_flight(
            &self,
        ) -> Result<Vec<(CommandId, ElaboratorSession)>, ControllerWorkStoreError> {
            self.inner.elaboration_in_flight().await
        }
    }

    fn runner_over(
        mailbox: &WorldMailbox,
        outputs: Vec<Result<InferenceOutput, InferenceFault>>,
        store: Arc<dyn ControllerWorkStore>,
    ) -> (ControllerRunner, Arc<RecordingPort>) {
        let port = Arc::new(RecordingPort {
            outputs: Mutex::new(outputs),
            persisted_before_interpreter: Arc::new(AtomicBool::new(true)),
        });
        (
            ControllerRunner::open(mailbox.clone(), port.clone(), store, models())
                .expect("the fixture ports open"),
            port,
        )
    }

    fn recording_store() -> Arc<RecordingWorkStore> {
        Arc::new(RecordingWorkStore {
            persisted: Arc::new(AtomicBool::new(true)),
            work: Mutex::new(BTreeMap::new()),
        })
    }

    /// An operational row that awaits the world but never reached it, then a
    /// neighbour moves the scope, then the same command is rerun against the
    /// scope as it now stands. The row is submitted and the world refuses its
    /// stale body: no provider call, nothing new in the log.
    async fn operational_row_never_sent_then_scope_moved(
        first_output: Result<InferenceOutput, InferenceFault>,
    ) {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::OperationalAgent,
            NewController::OperationalAgent,
        ])
        .await;
        let inner = recording_store();
        let never_sent = Arc::new(NeverSentStore {
            inner: inner.clone(),
            armed: AtomicBool::new(true),
        });
        let (a, _) = runner_over(&mailbox, vec![first_output], never_sent.clone());
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let command = CommandId::new();
        assert!(matches!(
            a.run_operational(command, &first).await,
            Ok(OperationalRun::Pending(_))
        ));
        never_sent.armed.store(false, Ordering::SeqCst);
        let (b, _) = runner_over(
            &mailbox,
            vec![operational_speaks("Then we close the span.", "second")],
            inner.clone(),
        );
        assert!(matches!(
            b.run_operational(CommandId::new(), &second).await.unwrap(),
            OperationalRun::Completed(_)
        ));
        let log_before = mailbox.operator_log().await.unwrap().len();
        let fresh = fresh_opportunity(&mailbox.snapshot().await.unwrap(), first.scope.subject_id);
        assert_ne!(fresh.scope_digest, first.scope_digest, "the scope did not move");
        let (c, port) = runner_over(&mailbox, Vec::new(), inner.clone());
        assert!(matches!(
            c.run_operational(command, &fresh).await,
            Err(ControllerError::World(KernelError::ScopeChanged { .. }))
        ));
        assert_eq!(mailbox.operator_log().await.unwrap().len(), log_before);
        assert!(port.outputs.lock().unwrap().is_empty());

        drop((a, b, c));
        drop(mailbox);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn an_operational_row_ready_to_submit_but_never_sent_is_refused_by_the_world_after_its_scope_moved()
     {
        operational_row_never_sent_then_scope_moved(operational_speaks(
            "The hinge is flooding.",
            "first",
        ))
        .await;
    }

    #[tokio::test]
    async fn an_operational_decline_never_sent_is_refused_by_the_world_after_its_scope_moved() {
        operational_row_never_sent_then_scope_moved(operational_declines("first")).await;
    }

    /// The narrative lane answers the same refusal with its one bounded
    /// re-lowering: one Interpreter call against the scope as it now stands,
    /// and the re-lowered act commits.
    #[tokio::test]
    async fn a_narrative_row_ready_to_submit_but_never_sent_is_lowered_once_more_after_its_scope_moved()
     {
        let (_directory, mailbox, task) = active_cell_mailbox(vec![
            NewController::NarrativePersona,
            NewController::NarrativePersona,
        ])
        .await;
        let inner = recording_store();
        let never_sent = Arc::new(NeverSentStore {
            inner: inner.clone(),
            armed: AtomicBool::new(true),
        });
        let (a, _) = runner_over(
            &mailbox,
            narrative_turn_outputs("Mara", "The rain has teeth tonight."),
            never_sent.clone(),
        );
        let snapshot = mailbox.snapshot().await.unwrap();
        let first = snapshot.opportunities[0].clone();
        let second = snapshot.opportunities[1].clone();
        let command = CommandId::new();
        assert!(matches!(
            a.run_narrative(command, &first).await,
            Ok(NarrativeRun::Pending(_))
        ));
        never_sent.armed.store(false, Ordering::SeqCst);
        let (b, _) = runner_over(
            &mailbox,
            narrative_turn_outputs("Tobin", "Then we close the span."),
            inner.clone(),
        );
        assert!(matches!(
            b.run_narrative(CommandId::new(), &second).await.unwrap(),
            NarrativeRun::Completed(_)
        ));
        let log_before = mailbox.operator_log().await.unwrap().len();
        let fresh = fresh_opportunity(&mailbox.snapshot().await.unwrap(), first.scope.subject_id);
        assert_ne!(fresh.scope_digest, first.scope_digest, "the scope did not move");
        // One answer is the bound; the second would be a second round.
        let relowering = || narrative_turn_outputs("Mara", "The rain has teeth tonight.").remove(2);
        let (c, port) = runner_over(&mailbox, vec![relowering(), relowering()], inner.clone());
        assert!(matches!(
            c.run_narrative(command, &fresh).await,
            Ok(NarrativeRun::Completed(_))
        ));
        assert_eq!(
            port.outputs.lock().unwrap().len(),
            1,
            "the re-lowering did not spend exactly one provider call"
        );
        assert_eq!(mailbox.operator_log().await.unwrap().len(), log_before + 1);

        drop((a, b, c));
        drop(mailbox);
        task.await.unwrap();
    }
}

#[cfg(test)]
mod regard_projection_tests {
    use super::*;
    use crate::attitude::{AttitudeBasisRef, AttitudeTowardRef, TraitName};
    use crate::tests::{auth_principal, creation, opportunity_for, operations, owner, speech_world, submit_owner};
    use crate::{ComponentOp, Ref, WorldKernel};

    /// The listener holds the speaker (the player, here) in hostility for a
    /// deed. The kernel derived it once; the Persona's own view, the
    /// storyteller's view of who stands with the player, and the table all
    /// carry that same reading and its cause.
    #[test]
    fn a_wronged_persona_and_the_narrator_are_handed_the_committed_regard() {
        let directory = tempfile::tempdir().unwrap();
        let mut kernel = WorldKernel::create(
            directory.path().join("world.cc"),
            creation(CommandId::new(), "Regard"),
            &auth_principal(owner()),
        )
        .unwrap()
        .0;
        let (speech, active) = speech_world(&mut kernel);
        submit_owner(
            &mut kernel,
            &active,
            operations(vec![
                ComponentOp::AdjustAttitude {
                    holder: Ref::Existing(speech.listener),
                    toward: Ref::Existing(speech.speaker),
                    delta: -60,
                    decay: None,
                },
                ComponentOp::DeclareAttitude {
                    holder: Ref::Existing(speech.bystander),
                    toward: AttitudeTowardRef::Trait(TraitName("outlander".into())),
                    delta: -50,
                    basis: AttitudeBasisRef::Prejudice,
                    decay: None,
                },
            ]),
        );
        let snapshot = kernel.snapshot().unwrap();
        let select = |subject| {
            let subject_snapshot = snapshot
                .subjects
                .iter()
                .find(|candidate| candidate.id == subject)
                .unwrap()
                .clone();
            SelectedDecision {
                opportunity: opportunity_for(&snapshot, subject),
                snapshot: snapshot.clone(),
                subject: subject_snapshot,
                granted: Vec::new(),
            }
        };

        // The wronged Persona sees how it holds the player, and why.
        let persona = select(speech.listener).projector_context().unwrap();
        assert!(persona.contains("\"you_regard_them_with\": \"hostility\""), "{persona}");
        assert!(persona.contains("\"strength\": -60"), "{persona}");
        assert!(persona.contains("a grievance (-60)"), "{persona}");

        // A subject nobody wronged is handed no regard, and the prejudiced one
        // has none yet: nobody has told it anyone is an outlander.
        for quiet in [speech.speaker, speech.bystander] {
            let context = select(quiet).projector_context().unwrap();
            assert!(context.contains("\"regard\": []"), "{context}");
        }

        // The narrator, over the player's slice, is told who regards the
        // player how, from the same derived opinion.
        let narrator = select(speech.speaker).narrator_context().unwrap();
        assert!(narrator.contains("\"regards_the_player_with\": \"hostility\""), "{narrator}");
        assert!(narrator.contains("a grievance (-60)"), "{narrator}");
    }
}

/// An institution's view carries a capped digest of the seats it constitutes
/// and nothing a member keeps to themselves. Built from the kernel's own
/// snapshot over a hand-assembled state, so the order under test is the
/// kernel's opportunity order and not a fixture's.
#[cfg(test)]
mod members_digest_tests {
    use super::*;
    use crate::hierarchy::tests::Fixture;
    use crate::patch::{
        AuthorityTarget, Commitment, CommitmentKey, CommitmentKind, EntityRecord, FactRecord,
        FactStanding, Knowledge, PersonaMaterial, PressureMagnitude, PressureSource,
    };
    use crate::{CommandId, FictionalMinutes, WorldPhase};

    fn said(text: &str) -> Statement {
        Statement::new(text).unwrap()
    }

    fn promise(counterparty: SubjectId, text: &str) -> Commitment {
        Commitment {
            kind: CommitmentKind::Obligation,
            counterparty: Some(counterparty),
            due: FictionalMinutes(500),
            period: None,
            checks: Vec::new(),
            statement: said(text),
        }
    }

    fn key(index: u32) -> CommitmentKey {
        CommitmentKey { command: CommandId::issue(), index }
    }

    struct Council {
        f: Fixture,
        council: SubjectId,
        town: EntityId,
        elsewhere: EntityId,
    }

    /// A council holding `town`, with `seats` incumbents standing in it.
    fn council(seats: usize) -> (Council, Vec<SubjectId>) {
        let mut f = Fixture::new();
        f.state.phase = WorldPhase::Active;
        let town = f.place("Town", None);
        let elsewhere = f.place("Elsewhere", None);
        let council = f.subject("Council", SubjectKind::Institution, None);
        f.grant(council, AuthorityTarget::PlaceSubtree(town));
        let members = (0..seats)
            .map(|index| {
                let member = f.subject(&format!("Member{index}"), SubjectKind::Person, Some(town));
                f.office(council, &format!("seat{index}"), member);
                member
            })
            .collect();
        (Council { f, council, town, elsewhere }, members)
    }

    fn view_of(world: &Council, subject: SubjectId) -> Value {
        // Every subject may speak, so every subject has an opportunity.
        let mut state = world.f.state.clone();
        let speak = AffordanceId::issue();
        state.affordance_catalog.insert(speak, crate::patch::kernel_speak_entry());
        for subject_id in state.subjects.keys().copied().collect::<Vec<_>>() {
            state
                .affordance_grants
                .entry(crate::DecisionScope { subject_id })
                .or_default()
                .insert(speak);
        }
        let snapshot = crate::snapshot(&state).unwrap();
        let opportunity = snapshot
            .opportunities
            .iter()
            .find(|opportunity| opportunity.scope.subject_id == subject)
            .expect("an opportunity")
            .clone();
        let selected = select_one(&snapshot, &opportunity).unwrap();
        serde_json::from_str(&selected.typed_view().unwrap()).unwrap()
    }

    fn press(world: &mut Council, member: SubjectId, source: PressureSource, by: u32) {
        world
            .f
            .state
            .pressures
            .entry(member)
            .or_default()
            .insert(source, PressureMagnitude(by));
    }

    #[test]
    fn the_digest_holds_party_state_only() {
        let (mut world, members) = council(2);
        let (alice, bob) = (members[0], members[1]);
        let third = world.f.subject("Outsider", SubjectKind::Person, Some(world.town));
        let council = world.council;
        // What the council is party to.
        world
            .f
            .state
            .commitments
            .entry(alice)
            .or_default()
            .insert(key(0), promise(council, "ALICE-OWES-THE-COUNCIL"));
        world
            .f
            .state
            .commitments
            .entry(council)
            .or_default()
            .insert(key(1), promise(alice, "COUNCIL-OWES-ALICE"));
        press(&mut world, alice, PressureSource::Subject(council), 7);
        // What it is not: a side deal, pressure from a third party, and
        // everything a member keeps to themselves.
        world
            .f
            .state
            .commitments
            .entry(alice)
            .or_default()
            .insert(key(2), promise(third, "ALICE-SIDE-DEAL"));
        press(&mut world, alice, PressureSource::Subject(third), 9);
        world.f.state.persona_material.insert(
            alice,
            PersonaMaterial {
                values: vec![said("VALUE-SECRET")],
                voice: said("VOICE-SECRET"),
                memories: vec![said("MEMORY-SECRET")],
                reads: BTreeMap::from([(bob, said("READ-SECRET"))]),
            },
        );
        let fact = EntityId::issue();
        world.f.state.entities.insert(
            fact,
            EntityRecord { label: "private".into(), kind: EntityKind::Fact, container: None, scale: None },
        );
        world.f.state.facts.insert(
            fact,
            FactRecord { statement: said("FACT-SECRET"), standing: FactStanding::Ruled },
        );
        world.f.state.knowledge.entry(alice).or_default().insert(
            fact,
            Knowledge {
                confidence: Confidence::Certain,
                source: KnowledgeSource::Witnessed,
                acquired_at: 0,
            },
        );
        // Bob stands outside every place the council holds.
        world.f.state.positions.insert(
            bob,
            crate::patch::Position { place: world.elsewhere },
        );

        let view = view_of(&world, council);
        let text = serde_json::to_string(&view["members"]).unwrap();
        assert!(text.contains("ALICE-OWES-THE-COUNCIL"), "{text}");
        assert!(text.contains("COUNCIL-OWES-ALICE"), "{text}");
        for private in [
            "ALICE-SIDE-DEAL",
            "VALUE-SECRET",
            "VOICE-SECRET",
            "MEMORY-SECRET",
            "READ-SECRET",
            "FACT-SECRET",
        ] {
            assert!(!text.contains(private), "{private} leaked: {text}");
        }
        assert!(!text.contains(&serde_json::to_string(&third).unwrap()), "{text}");
        let members = view["members"].as_array().unwrap();
        let of = |id: SubjectId| {
            members
                .iter()
                .find(|member| member["id"] == serde_json::to_value(id).unwrap())
                .unwrap()
        };
        assert_eq!(of(alice)["pressures"].as_array().unwrap().len(), 1, "{text}");
        assert_eq!(of(alice)["commitments"].as_array().unwrap().len(), 2, "{text}");
        assert_eq!(of(alice)["place"]["label"], "Town");
        assert_eq!(of(alice)["offices"], json!(["seat0"]));
        assert_eq!(of(bob)["place"], Value::Null, "outside every grant: {text}");
    }

    #[test]
    fn the_digest_is_capped_and_ordered_by_pressure() {
        let (mut world, members) = council(9);
        let council = world.council;
        for (index, member) in members.iter().enumerate() {
            press(&mut world, *member, PressureSource::Subject(council), index as u32 + 1);
        }
        let view = view_of(&world, council);
        let listed: Vec<Value> = view["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|member| member["id"].clone())
            .collect();
        let expected: Vec<Value> = members
            .iter()
            .rev()
            .take(MEMBERS_DIGEST_CAP)
            .map(|member| serde_json::to_value(member).unwrap())
            .collect();
        assert_eq!(MEMBERS_DIGEST_CAP, 6);
        assert_eq!(listed, expected);
    }

    #[test]
    fn a_persons_view_has_no_digest_and_ignores_the_institution_state() {
        let (mut world, members) = council(3);
        let council = world.council;
        let before = serde_json::to_string_pretty(&view_of(&world, members[0])).unwrap();
        assert!(view_of(&world, members[0]).get("members").is_none());
        press(&mut world, members[1], PressureSource::Subject(council), 5);
        world
            .f
            .state
            .commitments
            .entry(members[2])
            .or_default()
            .insert(key(0), promise(council, "ELSEWHERE-PROMISE"));
        let after = serde_json::to_string_pretty(&view_of(&world, members[0])).unwrap();
        assert_eq!(before, after);
    }
}
