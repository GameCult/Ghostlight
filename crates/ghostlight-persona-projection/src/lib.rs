use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_segmentation::UnicodeSegmentation;

pub const MEMBRANE_SCHEMA: &str = "ghostlight.persona_projection_membrane.v1";
pub const COGNITION_CONTROLLER_SCHEMA: &str = "ghostlight.decision_controller.v1";
pub const PERSONA_TURN_RECEIPT_SCHEMA: &str = "ghostlight.persona_turn_receipt.v3";
pub const RECORD_GAP_TOOL_NAME: &str = "record_gap";
pub const RECORD_GAP_TOOL_CONTRACT: &str = "record_gap(kind: ambiguity | missing_reference | missing_affordance | missing_primitive | unresolved, source_quote: string, detail: string)";

/// Selects how a decision owner thinks without making any claim about what
/// kind of subject it is or which scope it controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionControllerMode {
    /// A Projector supplies lived prose, a prose-only Persona responds, and a
    /// private Interpreter translates that response into typed proposals.
    NarrativePersona,
    /// One non-Persona agent reads a typed view and acts through typed tools.
    OperationalAgent,
}

/// A scope-neutral reference to a decision controller. Subject kind, political
/// scale, and jurisdiction are bindings owned by the world ontology, not by
/// this descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionControllerDescriptor {
    pub controller_id: String,
    pub mode: DecisionControllerMode,
}

impl DecisionControllerDescriptor {
    pub fn narrative_persona(controller_id: impl Into<String>) -> Self {
        Self {
            controller_id: controller_id.into(),
            mode: DecisionControllerMode::NarrativePersona,
        }
    }

    pub fn operational_agent(controller_id: impl Into<String>) -> Self {
        Self {
            controller_id: controller_id.into(),
            mode: DecisionControllerMode::OperationalAgent,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectorPrompt<'a> {
    pub identity: &'a str,
    pub typed_context: &'a str,
    pub visible_stimulus: &'a str,
    pub domain_guidance: &'a str,
    pub word_budget: usize,
}

/// What the storyteller is given to narrate a human player's own view. The
/// player is not a Persona: nothing here is lived from inside them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NarratorPrompt<'a> {
    pub player: &'a str,
    pub typed_context: &'a str,
    /// What the player wrote this turn: the player's own act, which is not in their own knowledge.
    pub player_turn: &'a str,
    pub visible_stimulus: &'a str,
    pub domain_guidance: &'a str,
    pub word_budget: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaPrompt<'a> {
    pub identity: &'a str,
    pub lived_stream: &'a str,
    pub domain_guidance: &'a str,
    pub word_budget: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterpreterPrompt<'a> {
    pub identity: &'a str,
    pub typed_context: &'a str,
    pub lived_stream: &'a str,
    pub persona_output: &'a str,
    pub output_schema: Option<&'a str>,
    pub domain_guidance: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationalAgentPrompt<'a> {
    pub identity: &'a str,
    pub typed_view: &'a str,
    pub available_tools: &'a str,
    pub decision_pressure: &'a str,
    pub domain_guidance: &'a str,
    pub step_budget: usize,
}

pub fn build_projector_prompt(input: &ProjectorPrompt<'_>) -> String {
    format!(
        "<!-- membrane:{MEMBRANE_SCHEMA}:projector -->\nYou are a private Projector. Render only what the permitted typed context and visible stimulus establish, as one plain lived stream in this person's own present: where they are, what they hold and owe and to whom, what they know and were told and by whom and saw others do, what presses on them, and what they may do. Anything absent from the context is unavailable: render suspicion or speculation as uncertainty, never as remembered or perceived fact. This person has no temperament, history, mood, fears, wants, or inner voice beyond what the context carries; if it carries none, render none, and say plainly what is unknown rather than filling it. Do not choose actions, emit schemas, expose field names, or claim world effects. No metaphor, no atmosphere, no recap. Say only what changes the decision.\n\nDomain guidance:\n{guidance}\n\nIdentity:\n{identity}\n\nPermitted typed context:\n{context}\n\nVisible stimulus:\n{stimulus}\n\nUse at most {word_budget} words; fewer is better, and a thin moment gets a thin stream. Return only the lived stream.",
        identity = input.identity,
        guidance = input.domain_guidance,
        context = input.typed_context,
        stimulus = input.visible_stimulus,
        word_budget = input.word_budget,
    )
}

/// The storyteller's contract: it tells the player, in second person, what just
/// happened and where they now stand, and is never the player or anyone else in
/// the story. It is handed facts and told to tell a story from them: the
/// context and stimulus are material, not a form to be read down.
pub fn build_narrator_prompt(input: &NarratorPrompt<'_>) -> String {
    format!(
        "<!-- membrane:{MEMBRANE_SCHEMA}:narrator -->
You are the storyteller of a long-running tale, telling the player what has just happened and where they now stand. The player's character is {player}. Speak to the player in the second person, present tense (\"You turn to Mira...\"); never in the first person, and never as {player} or any other character.

Tell it the way a storyteller at a table would, in a few short paragraphs of plain prose:
- Begin with what the player just did, in their own words where they spoke, as theirs (\"You ask...\"), then give what came of it. When people answered or acted, let them: render each reply in that person's own voice, quoting their words exactly as the visible stimulus gives them, with a gesture or a beat of stage business around it, never summarised. Do not invent replies; if no one has answered, say who is looking at you, waiting, or turning away.
- Then settle the scene: who is here and what they are doing, the feel of the place, and the ways out worked in naturally (\"the passage toward the Ironmarket\"), the way a person standing there would notice them.
- Tell only what the facts below establish. Name only the people, places and routes they name; invent none, and do not say what lies beyond an exit. What the facts leave out is simply not told: never remark that something is unknown, absent, empty or missing, never list what the player has, holds, lacks or has not promised, and never give a number, a count or a cost.
- Do not recite. Do not list what the player could do next or close on a menu of options; do not choose actions for the player, expose field names, or claim effects in the world.

Domain guidance:
{guidance}

Facts about where the player stands:
{context}

What the player did this turn, in their own words:
{player_turn}

What the player has seen and heard (rows marked new are the most recent):
{stimulus}

Use at most {word_budget} words; fewer is better. Return only the telling.",
        player = input.player,
        guidance = input.domain_guidance,
        context = input.typed_context,
        player_turn = input.player_turn,
        stimulus = input.visible_stimulus,
        word_budget = input.word_budget,
    )
}

pub fn build_persona_prompt(input: &PersonaPrompt<'_>) -> String {
    format!(
        "Everything below is prose from inside one person's life. Be that person and respond only from what the moment establishes. Treat asserted perceptions and memories as known. Let anything beyond them appear only as suspicion, conjecture, or deliberate invention by the character, and name it as such. Do not give yourself a temperament, a history, a mood, a relationship, or a turn of phrase the moment did not give you; if the moment gives you little, say little, or nothing. You may speak, remain silent, wonder, decide, or attempt something. Do not announce an outside consequence as already accomplished.\n\nVoice and setting guidance:\n{guidance}\n\nWho you are:\n{identity}\n\nWhat this moment is like for you:\n{stream}\n\nUse at most {word_budget} words; fewer is better. Return only the character's natural response in prose.",
        identity = input.identity,
        guidance = input.domain_guidance,
        stream = input.lived_stream,
        word_budget = input.word_budget,
    )
}

pub fn build_interpreter_prompt(input: &InterpreterPrompt<'_>) -> String {
    let proposal_contract = match input.output_schema {
        Some(schema) => format!(
            "Typed proposal payloads must match this current contract:\n{schema}"
        ),
        None => "The harness supplies the current legal typed proposal tools immediately before each step. Use only those current contracts; never reuse a contract remembered from an earlier step.".into(),
    };
    format!(
        "<!-- membrane:{MEMBRANE_SCHEMA}:interpreter -->\nYou are a private Interpreter. Translate a natural Persona turn into zero or more typed candidate proposals supported by the prose and permissioned context. The owning runtime validates and commits proposals; you never claim that a proposed consequence already happened. Do not invent knowledge, capability, custody, perception, identifiers, or state references.\n\nInterpretation is total: this turn cannot fail because some prose has no available translation. The harness has already preserved the Persona turn verbatim as noncanonical source prose. Capture every translation you can justify, quoting the exact words of that source verbatim in `source_quote`; the harness locates the quote in the preserved prose and binds the capture to it, so a quote that is not in the prose word for word is recorded as a gap. Spoken words become a typed speech proposal, cited one contiguous span at a time: when narration splits what is said, quote each spoken span in its own call and they join in prose order into the one thing said. A visible act another person in the same place could see (a gesture, a posture, a look, a movement, a silence held) becomes a typed display proposal the same way, each visible clause quoted alone in its own call; what the person hoped, meant, or felt while doing it is not visible and is not part of any quote. Wondering, deciding, attempting, and narration are neither. If a meaningful passage cannot be represented safely, call `{gap_tool}` instead of guessing. A report containing only source prose, or source prose plus gaps, is valid. If the step budget ends, the harness completes the report and records the unresolved source instead of failing.\n\nThe always-available gap tool is:\n{gap_contract}\nUse `ambiguity` when several translations remain live, `missing_reference` when the prose lacks an exact world reference, `missing_affordance` when the subject lacks a permitted way to attempt it, `missing_primitive` when the ontology has no suitable proposal vocabulary, and `unresolved` only when no narrower account fits.\n\nIf a section headed `Interrupted:` follows the Persona turn, the world moved after that prose was written and before it could take effect. The prose is not re-written and not re-authored; translate it again against what that section reports. You may capture a shorter or different span of the same prose, a different permitted action the prose supports, or call `{gap_tool}` with `unresolved` when the intent the prose carried has been overtaken. The reported change is not something this person said, did, or caused.\n\n{proposal_contract}\n\nDomain guidance and exact permissions:\n{guidance}\n\nIdentity:\n{identity}\n\nPermissioned typed context:\n{context}\n\nLived stream:\n{stream}\n\nPersona turn (already preserved verbatim as source evidence):\n{output}",
        identity = input.identity,
        guidance = input.domain_guidance,
        context = input.typed_context,
        stream = input.lived_stream,
        output = input.persona_output,
        gap_tool = RECORD_GAP_TOOL_NAME,
        gap_contract = RECORD_GAP_TOOL_CONTRACT,
    )
}

/// One constituent's block in a batched prompt. Built by calling the caller's
/// existing per-subject view builder once per constituent: there is no union
/// step anywhere in this type's construction, and a fact held by two
/// constituents appears twice, under each of their handles. That duplication is
/// the invariant, not waste.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabeledView<'a> {
    /// `c0`, `c1`, … — the constituent's index in its cell.
    pub handle: &'a str,
    pub identity: &'a str,
    /// Verbatim per-subject typed view, for this subject alone.
    pub typed_view: &'a str,
    /// This constituent's tool signatures, already handle-prefixed.
    pub tool_signatures: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GroupedAgentPrompt<'a> {
    pub views: &'a [LabeledView<'a>],
    pub decision_pressure: &'a str,
    pub domain_guidance: &'a str,
    pub step_budget: usize,
}

/// A distinct builder, not the singleton builder widened. The singleton prompt
/// must stay byte-identical or every persisted checkpoint's request-shape check
/// fails on resume, and a shared builder with a vector arity is how that drifts
/// by one byte.
///
/// The only shared text is the instruction and the attribution contract. There
/// is no shared header, no cell summary, no "who is present", and no
/// cross-reference between handles: each of those is a union with a friendly
/// name.
pub fn build_grouped_agent_prompt(input: &GroupedAgentPrompt<'_>) -> String {
    let blocks = input
        .views
        .iter()
        .map(|view| {
            format!(
                "### {handle} — {identity}\n{body}\nTools for {handle}: {tools}",
                handle = view.handle,
                identity = view.identity,
                body = view.typed_view,
                tools = view.tool_signatures,
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    format!(
        "<!-- membrane:{MEMBRANE_SCHEMA}:grouped-agent -->\nYou are an operational decision agent deciding for several subjects at once, not a Persona and not a prose roleplay surface. Each subject's view appears under its own handle. A subject knows only what appears under its own handle. Call at most one tool per handle. A handle you were not given does not exist. Do not invent identifiers, permissions, observations, resources, or completed consequences, and never propose for one handle out of another handle's view.\n\nDomain guidance and exact permissions:\n{guidance}\n\nCurrent decision pressure:\n{pressure}\n\n{blocks}\n\nUse at most {step_budget} tool steps, and emit every call you intend to make in the first step. Returning no proposal for a handle is valid.",
        guidance = input.domain_guidance,
        pressure = input.decision_pressure,
        step_budget = input.step_budget,
    )
}

pub fn build_operational_agent_prompt(input: &OperationalAgentPrompt<'_>) -> String {
    format!(
        "<!-- membrane:{MEMBRANE_SCHEMA}:operational-agent -->\nYou are an operational decision agent, not a Persona and not a prose roleplay surface. Read the permissioned typed view directly and use only the supplied typed tools. Choose proposals for this decision owner; the owning runtime validates and commits them. Do not invent identifiers, permissions, observations, resources, or completed consequences. Efficient structured reasoning is appropriate here.\n\nDomain guidance and exact permissions:\n{guidance}\n\nDecision owner:\n{identity}\n\nCurrent decision pressure:\n{pressure}\n\nPermissioned typed view:\n{view}\n\nAvailable typed tools:\n{tools}\n\nUse at most {step_budget} tool steps. Returning no proposal is valid.",
        identity = input.identity,
        guidance = input.domain_guidance,
        pressure = input.decision_pressure,
        view = input.typed_view,
        tools = input.available_tools,
        step_budget = input.step_budget,
    )
}

/// Exact authority references supplied by the NarrativePersona runner when it
/// persists a Persona turn. The world kernel later checks these claims against
/// its own decision opportunity; this projection membrane cannot grant them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaTurnBinding {
    pub world_id: String,
    pub controller_id: String,
    /// Digest of the complete canonical decision opportunity supplied to the
    /// Projector. It binds scope, controller mode, affordances, revision, and
    /// the scope digest as one value instead of inventing a second opportunity
    /// ID.
    pub opportunity_digest: String,
    pub world_revision: u64,
    pub scope_digest: String,
    pub projector_receipt_digest: String,
    pub persona_inference_receipt_digest: String,
    /// The binding this same prose was first receipted under. Present exactly
    /// on a re-lowered turn: the world moved between the prose and its commit,
    /// so the turn's binding was renewed against the fresh opportunity while the
    /// prose and both inference receipts were carried across unchanged. Its own
    /// `interrupted_from` is always `None` — prose is lowered at most twice, so
    /// a chain is not a shape this type admits.
    pub interrupted_from: Option<Box<PersonaTurnBinding>>,
}

/// Immutable source evidence persisted by the NarrativePersona runner before
/// interpretation begins. Its self-derived receipt digest binds every typed
/// reference above to the exact prose; callers cannot pair an unrelated digest
/// and string after construction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PersonaTurn {
    binding: PersonaTurnBinding,
    source_prose: String,
    source_digest: String,
    receipt_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersonaTurnIntegrityError {
    SourceDigestMismatch,
    ReceiptDigestMismatch,
    /// A re-lowered turn whose predecessor was itself re-lowered. One
    /// re-lowering per turn is a property of the type, not a counter.
    InterruptionChained,
}

impl std::fmt::Display for PersonaTurnIntegrityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceDigestMismatch => {
                formatter.write_str("Persona source prose does not match its persisted digest")
            }
            Self::ReceiptDigestMismatch => formatter
                .write_str("Persona turn binding or source does not match its persisted receipt"),
            Self::InterruptionChained => formatter
                .write_str("Persona prose was already re-lowered once and admits no second"),
        }
    }
}

impl std::error::Error for PersonaTurnIntegrityError {}

#[derive(Deserialize)]
struct PersistedPersonaTurn {
    binding: PersonaTurnBinding,
    source_prose: String,
    source_digest: String,
    receipt_digest: String,
}

impl<'de> Deserialize<'de> for PersonaTurn {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let persisted = PersistedPersonaTurn::deserialize(deserializer)?;
        Self::rehydrate(
            persisted.binding,
            persisted.source_prose,
            persisted.source_digest,
            persisted.receipt_digest,
        )
        .map_err(serde::de::Error::custom)
    }
}

impl PersonaTurn {
    pub fn record(binding: PersonaTurnBinding, source_prose: impl Into<String>) -> Self {
        let source_prose = source_prose.into();
        let source_digest = sha256(&source_prose);
        let receipt_digest = persona_turn_receipt_digest(&binding, &source_digest);
        Self {
            binding,
            source_prose,
            source_digest,
            receipt_digest,
        }
    }

    /// Rehydrates an exact persisted turn while refusing to manufacture a
    /// trusted receipt from altered prose or altered authority bindings.
    pub fn rehydrate(
        binding: PersonaTurnBinding,
        source_prose: impl Into<String>,
        source_digest: impl Into<String>,
        receipt_digest: impl Into<String>,
    ) -> Result<Self, PersonaTurnIntegrityError> {
        let source_prose = source_prose.into();
        let source_digest = source_digest.into();
        let receipt_digest = receipt_digest.into();
        if !interruption_is_unchained(&binding) {
            return Err(PersonaTurnIntegrityError::InterruptionChained);
        }
        if sha256(&source_prose) != source_digest {
            return Err(PersonaTurnIntegrityError::SourceDigestMismatch);
        }
        if persona_turn_receipt_digest(&binding, &source_digest) != receipt_digest {
            return Err(PersonaTurnIntegrityError::ReceiptDigestMismatch);
        }
        Ok(Self {
            binding,
            source_prose,
            source_digest,
            receipt_digest,
        })
    }

    pub fn receipt_is_valid(&self) -> bool {
        interruption_is_unchained(&self.binding)
            && sha256(&self.source_prose) == self.source_digest
            && persona_turn_receipt_digest(&self.binding, &self.source_digest)
                == self.receipt_digest
    }

    pub fn binding(&self) -> &PersonaTurnBinding {
        &self.binding
    }

    pub fn source_prose(&self) -> &str {
        &self.source_prose
    }

    pub fn source_digest(&self) -> &str {
        &self.source_digest
    }

    pub fn receipt_digest(&self) -> &str {
        &self.receipt_digest
    }
}

/// An exact UTF-8 byte range in the preserved Persona source prose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceSpan {
    start_byte: usize,
    end_byte: usize,
    verbatim: String,
}

impl SourceSpan {
    pub fn exact(source: &str, start_byte: usize, end_byte: usize) -> Option<Self> {
        if start_byte >= end_byte {
            return None;
        }
        source.get(start_byte..end_byte).map(|verbatim| Self {
            start_byte,
            end_byte,
            verbatim: verbatim.to_owned(),
        })
    }

    /// The first occurrence of `quote` in `source` that lands on a Unicode
    /// word boundary (UAX #29) at both ends. The model quotes words; the
    /// harness counts bytes. A model that counts bytes itself cut three of
    /// eight utterances mid-word on the first Claude road run — and a raw
    /// substring `find` has the same defect the other way: "I can" is a
    /// byte-exact match inside "I cannot go", but it is not the word the
    /// model claims to be quoting. Each end must be one of the boundary
    /// offsets `unicode-segmentation` reports for `source`, or `source.len()`;
    /// a first occurrence that fails either edge is skipped in favor of a
    /// later one.
    ///
    /// A valid span's own start and end are both boundary offsets, by
    /// definition, so the search below tests `quote` at each boundary
    /// `unicode-segmentation` already produced for `source` (`source.len()`
    /// included as the final one), in order: one linear pass over the
    /// boundary list, each candidate rejected in O(1) by a single first-byte
    /// check before ever calling `starts_with` (PA.f120), and the matching
    /// end boundary found by binary search over that same already-sorted
    /// `Vec` rather than a second `HashSet` copy of it allocated on every
    /// call. Real bound (PA.f120/PA.f132): boundaries × `quote.len()` byte
    /// comparisons in the worst case — the first-byte check is a constant
    /// factor over candidates that share no prefix with `quote` at all, not
    /// a change to that worst case; a source built from candidates sharing
    /// `quote`'s own long prefix still pays close to the full comparison at
    /// every one, since `starts_with` only rejects once the first
    /// differing byte is reached. See
    /// `locate_is_fast_over_many_boundaries_and_a_shared_prefix_quote` for
    /// the regression guard and its measured before/after timing. This also
    /// finds an overlapping later candidate whenever an earlier
    /// boundary-aligned candidate is rejected (PA.f89):
    /// `locate("Juno no no", "no no")` returns the boundary-valid match at
    /// byte 5, because boundary offset 5 is tested on its own, independent
    /// of whatever byte 2 (not itself a boundary here) would have matched. A
    /// span made only of whitespace or punctuation is unaffected: it is
    /// still accepted whenever its own edges land on a word boundary.
    pub fn locate(source: &str, quote: &str) -> Option<Self> {
        let quote_bytes = quote.as_bytes();
        // An empty quote has no first byte, so this same guard both refuses
        // it (PA.f121: an empty quote must never locate as `0..0`) and
        // drives the first-byte reject below.
        let Some(&first_byte) = quote_bytes.first() else {
            return None;
        };
        let mut boundaries: Vec<usize> = source.split_word_bound_indices().map(|(byte, _)| byte).collect();
        boundaries.push(source.len());
        let source_bytes = source.as_bytes();
        for start_byte in boundaries.iter().copied() {
            if source_bytes.get(start_byte) != Some(&first_byte) {
                continue;
            }
            let Some(candidate) = source.get(start_byte..) else {
                continue;
            };
            if !candidate.starts_with(quote) {
                continue;
            }
            let end_byte = start_byte + quote.len();
            if boundaries.binary_search(&end_byte).is_ok() {
                return Some(Self {
                    start_byte,
                    end_byte,
                    verbatim: quote.to_owned(),
                });
            }
        }
        None
    }

    pub fn whole(source: &str) -> Self {
        Self {
            start_byte: 0,
            end_byte: source.len(),
            verbatim: source.to_owned(),
        }
    }

    pub fn is_exact_in(&self, source: &str) -> bool {
        source.get(self.start_byte..self.end_byte) == Some(self.verbatim.as_str())
    }

    pub fn start_byte(&self) -> usize {
        self.start_byte
    }

    pub fn end_byte(&self) -> usize {
        self.end_byte
    }

    pub fn verbatim(&self) -> &str {
        &self.verbatim
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TypedProposalCapture<T> {
    /// The owning runtime's typed proposal enum. This membrane never converts
    /// an opaque string or JSON blob into world authority.
    proposal: T,
    source: SourceSpan,
}

impl<T> TypedProposalCapture<T> {
    pub fn proposal(&self) -> &T {
        &self.proposal
    }

    pub fn source(&self) -> &SourceSpan {
        &self.source
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranslationGapKind {
    Ambiguity,
    MissingReference,
    MissingAffordance,
    MissingPrimitive,
    Unresolved,
}

/// The typed form of the always-available `record_gap` tool call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordGapToolCall {
    pub kind: TranslationGapKind,
    /// The passage, quoted verbatim from the source prose.
    pub source_quote: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TranslationGap {
    kind: TranslationGapKind,
    source: SourceSpan,
    detail: String,
}

impl TranslationGap {
    pub fn kind(&self) -> TranslationGapKind {
        self.kind
    }

    pub fn source(&self) -> &SourceSpan {
        &self.source
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterpretationFinalization {
    InterpreterFinished,
    StepBudgetExhausted,
}

/// A total interpretation result. Both finalization variants are completed
/// reports; the variant records how capture stopped, not success or failure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InterpretationReport<T> {
    source: PersonaTurn,
    proposals: Vec<TypedProposalCapture<T>>,
    gaps: Vec<TranslationGap>,
    finalization: InterpretationFinalization,
}

/// Immediate feedback from a capture tool. Malformed evidence never rejects
/// the turn: the harness records an exact whole-source gap and reports that
/// fallback to the current Interpreter step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureToolFeedback {
    Accepted,
    RecordedAsGap { detail: String },
}

impl<T> InterpretationReport<T> {
    pub fn source(&self) -> &PersonaTurn {
        &self.source
    }

    pub fn proposals(&self) -> &[TypedProposalCapture<T>] {
        &self.proposals
    }

    pub fn gaps(&self) -> &[TranslationGap] {
        &self.gaps
    }

    pub fn finalization(&self) -> InterpretationFinalization {
        self.finalization
    }

    pub fn spans_are_exact(&self) -> bool {
        self.proposals
            .iter()
            .all(|proposal| proposal.source.is_exact_in(self.source.source_prose()))
            && self
                .gaps
                .iter()
                .all(|gap| gap.source.is_exact_in(self.source.source_prose()))
    }
}

/// Accumulates tool captures without giving the Interpreter a terminal error
/// state. Invalid tool arguments become exact gaps and never discard prior
/// work or source prose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterpretationAccumulator<T> {
    source: PersonaTurn,
    proposals: Vec<TypedProposalCapture<T>>,
    gaps: Vec<TranslationGap>,
}

impl<T> InterpretationAccumulator<T> {
    pub fn new(source: PersonaTurn) -> Self {
        Self {
            source,
            proposals: Vec::new(),
            gaps: Vec::new(),
        }
    }

    /// Binds a typed proposal to the source words it translates. The quote must
    /// occur verbatim in the preserved prose; otherwise the proposal is not
    /// captured and the whole source stays unresolved.
    pub fn capture_proposal(&mut self, proposal: T, source_quote: &str) -> CaptureToolFeedback {
        let Some(source) = SourceSpan::locate(self.source.source_prose(), source_quote) else {
            let detail = format!(
                "typed proposal quoted words that are not in the source prose (quote_digest={}); its meaning remains untranslated",
                sha256(source_quote)
            );
            self.record_whole_source_gap(TranslationGapKind::Unresolved, detail.clone());
            return CaptureToolFeedback::RecordedAsGap { detail };
        };
        self.proposals
            .push(TypedProposalCapture { proposal, source });
        CaptureToolFeedback::Accepted
    }

    pub fn record_gap(&mut self, call: RecordGapToolCall) -> CaptureToolFeedback {
        let Some(source) = SourceSpan::locate(self.source.source_prose(), &call.source_quote)
        else {
            let detail = format!(
                "{} [the quoted passage is not in the source prose, so the harness bound this gap to the complete source prose]",
                call.detail
            );
            self.record_whole_source_gap(call.kind, detail.clone());
            return CaptureToolFeedback::RecordedAsGap { detail };
        };
        self.gaps.push(TranslationGap {
            kind: call.kind,
            source,
            detail: call.detail,
        });
        CaptureToolFeedback::Accepted
    }

    /// Total ingress for a model action that could not be decoded into the
    /// current typed proposal or `record_gap` contract. The raw payload stays
    /// noncanonical attempt evidence; its digest makes the fallback traceable
    /// without asking a second model to repair it.
    pub fn record_tool_decode_failure(
        &mut self,
        tool_name: &str,
        raw_arguments: &str,
        decode_detail: &str,
    ) -> CaptureToolFeedback {
        let detail = format!(
            "tool `{tool_name}` arguments could not be decoded ({decode_detail}); raw_argument_digest={}",
            sha256(raw_arguments)
        );
        self.record_whole_source_gap(TranslationGapKind::Unresolved, detail.clone());
        CaptureToolFeedback::RecordedAsGap { detail }
    }

    fn record_whole_source_gap(&mut self, kind: TranslationGapKind, detail: String) {
        self.gaps.push(TranslationGap {
            kind,
            source: SourceSpan::whole(self.source.source_prose()),
            detail,
        });
    }

    pub fn finalize(mut self, finalization: InterpretationFinalization) -> InterpretationReport<T> {
        if finalization == InterpretationFinalization::StepBudgetExhausted {
            self.record_whole_source_gap(
                TranslationGapKind::Unresolved,
                "Interpreter step budget ended before explicit completion; the complete source prose remains unresolved evidence.".into(),
            );
        }
        InterpretationReport {
            source: self.source,
            proposals: self.proposals,
            gaps: self.gaps,
            finalization,
        }
    }

    /// Discards partial captures after an infrastructure interruption and
    /// yields the immutable source for a fresh attempt.
    pub fn into_pending_source(self) -> PersonaTurn {
        self.source
    }
}

pub fn sha256(value: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(value.as_bytes()))
}

/// One re-lowering, expressed as a shape rather than a count: the binding a
/// re-lowered turn replaced must itself be an original.
fn interruption_is_unchained(binding: &PersonaTurnBinding) -> bool {
    binding
        .interrupted_from
        .as_ref()
        .is_none_or(|prior| prior.interrupted_from.is_none())
}

fn persona_turn_receipt_digest(binding: &PersonaTurnBinding, source_digest: &str) -> String {
    // The prior binding's receipt over the *same* source digest is exactly the
    // receipt the first turn published, so a re-lowered turn's receipt commits
    // to the turn it replaced by value.
    let interrupted_from = binding
        .interrupted_from
        .as_ref()
        .map(|prior| persona_turn_receipt_digest(prior, source_digest))
        .unwrap_or_default();
    let mut digest = Sha256::new();
    for value in [
        PERSONA_TURN_RECEIPT_SCHEMA.as_bytes(),
        binding.world_id.as_bytes(),
        binding.controller_id.as_bytes(),
        binding.opportunity_digest.as_bytes(),
        binding.scope_digest.as_bytes(),
        binding.projector_receipt_digest.as_bytes(),
        binding.persona_inference_receipt_digest.as_bytes(),
        interrupted_from.as_bytes(),
        source_digest.as_bytes(),
    ] {
        digest.update((value.len() as u64).to_le_bytes());
        digest.update(value);
    }
    digest.update(binding.world_revision.to_le_bytes());
    format!("sha256:{:x}", digest.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum TestProposal {
        Speak {
            recipient_id: &'static str,
            utterance: &'static str,
        },
    }

    fn turn(source_prose: &str) -> PersonaTurn {
        let binding = PersonaTurnBinding {
            world_id: "world:test".into(),
            controller_id: "controller:mara".into(),
            opportunity_digest: "sha256:complete-opportunity".into(),
            world_revision: 12,
            scope_digest: "sha256:world-state".into(),
            projector_receipt_digest: "sha256:projector-receipt".into(),
            persona_inference_receipt_digest: "sha256:persona-inference-receipt".into(),
            interrupted_from: None,
        };
        PersonaTurn::record(binding, source_prose)
    }

    #[test]
    fn persona_prompt_is_prose_only() {
        let prompt = build_persona_prompt(&PersonaPrompt {
            identity: "John, an exhausted village smith.",
            lived_stream: "The forge is hot and the traveler looks worried.",
            domain_guidance: "Speak as a villager with dry patience.",
            word_budget: 140,
        });
        let lower = prompt.to_lowercase();
        let words: Vec<_> = lower
            .split(|character: char| !character.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        assert!(prompt.contains("The forge is hot"));
        for machine_word in [
            "id",
            "ids",
            "identifier",
            "json",
            "schema",
            "tool",
            "tools",
            "stage",
            "membrane",
            "typed",
            "contract",
        ] {
            assert!(
                !words.contains(&machine_word),
                "Persona-visible prompt leaked machine word `{machine_word}`"
            );
        }
        assert!(!prompt.contains("<!--"));
        assert!(!prompt.contains("world:test"));
        assert!(!prompt.contains("controller:mara"));
        assert!(!prompt.contains("sha256:"));
    }

    /// PA.f67: `SourceSpan::locate` used a raw substring `find`, so "I can"
    /// was accepted as a span of "I cannot go" — a byte-exact match that is
    /// not the word the model claims to quote. A located span must land on a
    /// word boundary at both ends.
    #[test]
    fn a_mid_word_quote_is_refused() {
        assert_eq!(SourceSpan::locate("I cannot go", "I can"), None);
    }

    #[test]
    fn a_whole_word_quote_is_accepted() {
        let source = "I cannot go";
        let located = SourceSpan::locate(source, "I cannot").expect("a whole-word quote locates");
        assert_eq!(located.start_byte(), 0);
        assert_eq!(located.end_byte(), "I cannot".len());
        assert_eq!(located.verbatim(), "I cannot");
    }

    #[test]
    fn a_span_equal_to_the_whole_source_is_accepted() {
        let source = "I cannot go";
        let located = SourceSpan::locate(source, source).expect("the whole source locates");
        assert_eq!(located.start_byte(), 0);
        assert_eq!(located.end_byte(), source.len());
    }

    /// The first occurrence of "cat" sits inside "subcat" — preceded by an
    /// alphanumeric character on the left, so it fails only the start-edge
    /// check. The second, standalone "cat" is boundary-valid on both edges
    /// and is what `locate` must return.
    #[test]
    fn a_later_boundary_valid_occurrence_is_found_after_an_invalid_first() {
        let source = "The subcat and the cat both purred.";
        let located = SourceSpan::locate(source, "cat").expect("the standalone word locates");
        let expected_start = source.rfind("cat").unwrap();
        assert_eq!(located.start_byte(), expected_start);
        assert_eq!(located.verbatim(), "cat");
    }

    /// Punctuation at a span's edges is not alphanumeric, so it is a valid
    /// boundary on either side without needing whitespace.
    #[test]
    fn a_span_with_punctuation_at_its_edges_is_handled() {
        let source = "She said, \"Wait for the bell,\" and left.";
        let located =
            SourceSpan::locate(source, "Wait for the bell").expect("a comma-bounded quote locates");
        assert_eq!(located.verbatim(), "Wait for the bell");
        assert!(located.is_exact_in(source));
    }

    /// PA.f78: the hand-written `is_alphanumeric`-neighbour rule accepted "I
    /// can" inside "I can't go" because an ASCII apostrophe does not read as
    /// alphanumeric — but UAX #29 keeps a MidLetter apostrophe glued to the
    /// letters on both sides, so "can't" is one word and "I can" must be
    /// refused.
    #[test]
    fn a_quote_split_by_an_apostrophe_contraction_is_refused() {
        assert_eq!(SourceSpan::locate("I can't go", "I can"), None);
    }

    /// The same rule under the curly apostrophe (U+2019), which the hand rule
    /// also treated as non-alphanumeric and therefore wrongly accepted.
    #[test]
    fn a_quote_split_by_a_curly_apostrophe_contraction_is_refused() {
        assert_eq!(SourceSpan::locate("I can\u{2019}t go", "I can"), None);
    }

    /// A combining acute accent (U+0301) after "e" is a word-internal Extend
    /// character under UAX #29: it never introduces a boundary, so "the
    /// cafe" ending before the mark is not a valid span even though the mark
    /// itself is not alphanumeric.
    #[test]
    fn a_quote_ending_before_a_combining_mark_is_refused() {
        let source = "the cafe\u{0301} is open";
        assert_eq!(SourceSpan::locate(source, "the cafe"), None);
    }

    /// An underscore is ExtendNumLet under UAX #29, so "run_fast" is one
    /// word and "run" alone does not end on a boundary.
    #[test]
    fn a_quote_ending_before_an_underscore_is_refused() {
        assert_eq!(SourceSpan::locate("run_fast", "run"), None);
    }

    /// CJK ideographs carry no spaces and are not `char::is_alphanumeric`
    /// exceptions under the old hand rule's assumptions, but UAX #29 breaks
    /// between adjacent ideographs, so each one is its own word and a
    /// leading two-character quote must be accepted.
    #[test]
    fn a_cjk_quote_with_no_surrounding_whitespace_is_accepted() {
        let source = "我不能去";
        let located = SourceSpan::locate(source, "我不").expect("ideographs break individually");
        assert_eq!(located.start_byte(), 0);
        assert_eq!(located.verbatim(), "我不");
    }

    /// A leading space is itself a word-boundary segment, so a quote that
    /// starts mid-source with its own leading space is still boundary-valid.
    #[test]
    fn a_quote_with_a_leading_space_is_accepted() {
        let source = "I cannot go";
        let located = SourceSpan::locate(source, " cannot").expect("a leading-space quote locates");
        assert_eq!(located.verbatim(), " cannot");
    }

    /// A hyphen is not glued to its neighbours under UAX #29 (it is not one
    /// of the Mid* classes), so it is itself a word boundary and "re" out of
    /// "re-enter" is accepted.
    #[test]
    fn a_quote_ending_before_a_hyphen_is_accepted() {
        let source = "please re-enter the code";
        let located = SourceSpan::locate(source, "re").expect("a hyphen-bounded quote locates");
        assert_eq!(located.verbatim(), "re");
    }

    /// "Stop." in "Stop.Now": a full stop between two letters is MidNumLet
    /// under UAX #29, so the crate glues the whole run into one word and
    /// this quote is refused. Recorded rather than asserted as an
    /// independently-motivated rule: the crate's UAX #29 behavior is the
    /// authority here, not a special case carved out for this input.
    #[test]
    fn a_quote_ending_before_a_period_between_letters_reports_the_crate_result() {
        assert_eq!(SourceSpan::locate("Stop.Now", "Stop."), None);
    }

    /// PA.f89: `match_indices` never reports overlapping matches, so the
    /// boundary-valid "no no" starting at byte 5 was unreachable once the
    /// boundary-invalid one starting at byte 2 (inside "Juno") was tried
    /// first and rejected — `locate` used to return `None` here. Mutation:
    /// reverting to `source.match_indices(quote).find(...)` fails this.
    #[test]
    fn an_overlapping_later_candidate_is_found_after_a_rejected_earlier_one() {
        let source = "Juno no no";
        let located = SourceSpan::locate(source, "no no").expect("the overlapping later candidate locates");
        assert_eq!(located.start_byte(), 5);
        assert_eq!(located.end_byte(), source.len());
        assert_eq!(located.verbatim(), "no no");
    }

    /// The same defect, checked against the spec's own second example.
    #[test]
    fn a_second_overlapping_candidate_is_found_after_a_rejected_first() {
        let source = "xab ab ab";
        let located = SourceSpan::locate(source, "ab ab").expect("the overlapping later candidate locates");
        assert_eq!(located.start_byte(), 4);
        assert_eq!(located.end_byte(), source.len());
        assert_eq!(located.verbatim(), "ab ab");
    }

    /// A span made only of whitespace still locates when its own edges land
    /// on a word boundary: the UAX #29 rule is unchanged by the overlap fix.
    #[test]
    fn a_whitespace_only_span_is_still_accepted() {
        let source = "left  right";
        let located = SourceSpan::locate(source, "  ").expect("a whitespace-only quote locates");
        assert_eq!(located.verbatim(), "  ");
    }

    /// A span made only of punctuation still locates when its own edges land
    /// on a word boundary: the UAX #29 rule is unchanged by the overlap fix.
    #[test]
    fn a_punctuation_only_span_is_still_accepted() {
        let source = "Wait... now";
        let located = SourceSpan::locate(source, "...").expect("a punctuation-only quote locates");
        assert_eq!(located.verbatim(), "...");
    }

    /// PA.f107 (Soul's own multibyte case): a raw substring match for
    /// "éé éé" starts mid-word at byte 1, right after the 1-byte "x" in
    /// "xéé éé éé" (each "é" is 2 UTF-8 bytes) — boundary-invalid, since
    /// byte 1 sits inside the word "xéé". The boundary-valid occurrence,
    /// starting after the leading space, must still be found. The
    /// equivalent mutation to the boundary-driven rewrite is iterating raw
    /// byte offsets instead of `unicode-segmentation`'s own boundary list:
    /// over this source that either finds the wrong (mid-word) span or
    /// panics slicing a non-char-boundary byte offset, since "é" is
    /// multibyte and not every raw byte offset is even a valid `&str` slice
    /// point.
    #[test]
    fn a_multibyte_overlapping_candidate_is_found_after_a_rejected_mid_word_one() {
        let source = "xéé éé éé";
        let located = SourceSpan::locate(source, "éé éé").expect("the boundary-valid occurrence locates");
        assert_eq!(located.end_byte(), source.len());
        assert_eq!(located.verbatim(), "éé éé");
        assert_ne!(located.start_byte(), 1, "the mid-word candidate right after the leading x must be rejected");
    }

    /// PA.f106: a regression guard against the quadratic shape the overlap
    /// fix used to have — a repeated `find` over a shrinking haystack,
    /// advancing by one char per rejected candidate. A 64k-char run of one
    /// letter is one single UAX #29 word (boundaries only at its two outer
    /// edges), so a repeated-`find` search rejects and re-searches almost
    /// every one of its interior positions — the same shape that took 2.2s
    /// in a debug build at 32k chars before this rewrite. No timing
    /// assertion: the point is that this test *completes* promptly under
    /// `cargo test`, not a wall-clock threshold that would flake under load.
    #[test]
    fn locate_completes_over_a_long_source() {
        let source = "a".repeat(64_000);
        assert_eq!(
            SourceSpan::locate(&source, "aa"),
            None,
            "no interior boundary exists inside one 64k-char word"
        );
    }

    /// PA.f132: the guard above (`quote` a repeated `z`, `source` built from
    /// no `z` at all) never exercises `starts_with` at all — every candidate
    /// shares no first byte with `quote`, so the O(1) first-byte reject
    /// alone accounts for the whole timing, and the guard would pass
    /// unchanged even if `starts_with` were quadratic in `quote`'s own
    /// length. The actual worst case the doc comment above now names is
    /// boundaries that *do* share `quote`'s own long prefix: 100
    /// boundary-aligned 20,000-byte words of `a`, searched for a
    /// 20,000-byte quote that is all `a` but its last byte, forces
    /// `starts_with` to scan nearly the full quote at every one of the 100
    /// candidates before rejecting on the final byte. No timing assertion,
    /// for the same reason as the guard above: the point is that this still
    /// completes promptly. Measured on this workstation (debug build, this
    /// exact test alone, `cargo test`'s own reported time): ~0.44s.
    #[test]
    fn locate_is_fast_over_many_boundaries_and_a_shared_prefix_quote() {
        let source = "a".repeat(20_000) + " ";
        let source = source.repeat(100);
        let quote = "a".repeat(19_999) + "b";
        assert_eq!(
            SourceSpan::locate(&source, &quote),
            None,
            "the quote never occurs in `source` (it diverges on its own last byte); \
             every shared-prefix boundary must still be rejected promptly"
        );
    }

    /// PA.f120: `locate` must return the *first* (leftmost) boundary-valid
    /// candidate, matching its own doc comment and every other test's
    /// assumption (`locate("Juno no no", "no no")` finding the earlier of
    /// two candidates). Three boundary-aligned occurrences of "cat" give a
    /// leftmost candidate distinct from the last one. Mutation: reversing
    /// the boundary walk (`boundaries.iter().rev()`) returns the last valid
    /// candidate instead, failing this.
    #[test]
    fn locate_returns_the_leftmost_boundary_valid_candidate() {
        let source = "cat cat cat";
        let located = SourceSpan::locate(source, "cat").expect("cat occurs boundary-aligned three times");
        assert_eq!(located.start_byte(), 0, "the leftmost candidate must win, not the last");
    }

    /// PA.f121: an empty quote must never locate at all, let alone as a
    /// vacuous `0..0` span — every boundary list's own first entry is
    /// `0`, and an empty string is a prefix of everything, so a `locate`
    /// that dropped this guard would report `source.get(0..0)` as a "found"
    /// quote for any source. Mutation: removing the empty-quote guard makes
    /// this return `Some` at `0..0` instead of `None`.
    #[test]
    fn locate_refuses_an_empty_quote() {
        assert_eq!(
            SourceSpan::locate("anything the source might hold", ""),
            None,
            "an empty quote must never locate, not even as the vacuous span 0..0"
        );
    }

    #[test]
    fn persisted_exact_turn_rehydrates_with_the_same_receipt() {
        let recorded = turn("I tell Mara, \"The western brace is giving way.\"");
        let restored = PersonaTurn::rehydrate(
            recorded.binding().clone(),
            recorded.source_prose(),
            recorded.source_digest(),
            recorded.receipt_digest(),
        )
        .expect("exact persisted turn must rehydrate");

        assert_eq!(restored, recorded);
        assert_eq!(restored.receipt_digest(), recorded.receipt_digest());
        assert!(restored.receipt_is_valid());
    }

    #[test]
    fn rehydration_rejects_altered_prose_or_opportunity_binding() {
        let recorded = turn("I tell Mara the western brace is giving way.");

        assert_eq!(
            PersonaTurn::rehydrate(
                recorded.binding().clone(),
                "I tell Mara the bridge is perfectly safe.",
                recorded.source_digest(),
                recorded.receipt_digest(),
            ),
            Err(PersonaTurnIntegrityError::SourceDigestMismatch)
        );

        let mut altered_binding = recorded.binding().clone();
        altered_binding.opportunity_digest = "sha256:another-complete-opportunity".into();
        assert_eq!(
            PersonaTurn::rehydrate(
                altered_binding,
                recorded.source_prose(),
                recorded.source_digest(),
                recorded.receipt_digest(),
            ),
            Err(PersonaTurnIntegrityError::ReceiptDigestMismatch)
        );
    }

    #[test]
    fn a_re_lowered_turn_commits_to_the_receipt_it_replaced_and_admits_no_chain() {
        let source = "I say, \"The western brace is giving way.\"";
        let first = turn(source);
        let mut renewed = first.binding().clone();
        renewed.scope_digest = "sha256:world-state-moved".into();
        renewed.interrupted_from = Some(Box::new(first.binding().clone()));
        let second = PersonaTurn::record(renewed.clone(), source);

        // The prose and both inference receipts are carried, never recomputed.
        assert_eq!(second.source_prose(), first.source_prose());
        assert_eq!(second.source_digest(), first.source_digest());
        assert_eq!(
            second.binding().projector_receipt_digest,
            first.binding().projector_receipt_digest
        );
        assert_eq!(
            second.binding().persona_inference_receipt_digest,
            first.binding().persona_inference_receipt_digest
        );
        // The second receipt commits to the first by value.
        assert_ne!(second.receipt_digest(), first.receipt_digest());
        assert_eq!(
            second.binding().interrupted_from.as_deref(),
            Some(first.binding())
        );
        assert!(second.receipt_is_valid());

        let mut chained = renewed.clone();
        chained.interrupted_from = Some(Box::new(renewed));
        let third = PersonaTurn::record(chained.clone(), source);
        assert!(!third.receipt_is_valid());
        assert_eq!(
            PersonaTurn::rehydrate(
                chained,
                third.source_prose(),
                third.source_digest(),
                third.receipt_digest(),
            ),
            Err(PersonaTurnIntegrityError::InterruptionChained)
        );
    }

    /// The receipt schema bumped because the binding's fields changed, and the
    /// pass keeps no compatibility path. A v2 receipt is rebuilt here exactly as
    /// the previous version computed it — the old schema string, and no
    /// `interrupted_from` value in the preimage — and it must not rehydrate.
    /// Written out rather than derived from the live function, so a future edit
    /// to the digest cannot quietly move both sides of the comparison together.
    #[test]
    fn a_receipt_written_before_this_pass_does_not_rehydrate() {
        let source = "I say, \"The western brace is giving way.\"";
        let live = turn(source);
        let binding = live.binding();
        let mut digest = Sha256::new();
        for value in [
            "ghostlight.persona_turn_receipt.v2".as_bytes(),
            binding.world_id.as_bytes(),
            binding.controller_id.as_bytes(),
            binding.opportunity_digest.as_bytes(),
            binding.scope_digest.as_bytes(),
            binding.projector_receipt_digest.as_bytes(),
            binding.persona_inference_receipt_digest.as_bytes(),
            live.source_digest().as_bytes(),
        ] {
            digest.update((value.len() as u64).to_le_bytes());
            digest.update(value);
        }
        let v2 = format!("sha256:{:x}", digest.finalize());

        assert_eq!(
            PERSONA_TURN_RECEIPT_SCHEMA,
            "ghostlight.persona_turn_receipt.v3"
        );
        assert_ne!(v2, live.receipt_digest(), "the bump moved no bytes");
        assert_eq!(
            PersonaTurn::rehydrate(
                binding.clone(),
                live.source_prose(),
                live.source_digest(),
                &v2,
            ),
            Err(PersonaTurnIntegrityError::ReceiptDigestMismatch)
        );
    }

    #[test]
    fn interpretation_is_total_at_step_exhaustion() {
        let source = "I say, \"Mara, the bridge is unsafe.\" Then I try the rusted western gate.";
        let mut interpretation = InterpretationAccumulator::new(turn(source));
        let warning = "Mara, the bridge is unsafe.";
        assert_eq!(
            interpretation.capture_proposal(
                TestProposal::Speak {
                    recipient_id: "actor:mara",
                    utterance: "Mara, the bridge is unsafe.",
                },
                warning,
            ),
            CaptureToolFeedback::Accepted
        );
        assert_eq!(
            interpretation.record_gap(RecordGapToolCall {
                kind: TranslationGapKind::MissingReference,
                source_quote: "try the rusted western gate".into(),
                detail: "No exact gate id is visible in the permissioned context.".into(),
            }),
            CaptureToolFeedback::Accepted
        );

        let report = interpretation.finalize(InterpretationFinalization::StepBudgetExhausted);
        assert_eq!(report.source().source_prose(), source);
        assert_eq!(report.proposals().len(), 1);
        assert_eq!(report.gaps().len(), 2);
        assert_eq!(
            report.finalization(),
            InterpretationFinalization::StepBudgetExhausted
        );
        assert_eq!(
            report.gaps()[0].kind(),
            TranslationGapKind::MissingReference
        );
        assert_eq!(report.gaps()[1].kind(), TranslationGapKind::Unresolved);
        assert!(report.spans_are_exact());
    }

    #[test]
    fn a_gap_quote_outside_the_prose_becomes_an_exact_gap_instead_of_losing_meaning() {
        let speech = "I appeal to whoever can hear me.";
        let mut interpretation = InterpretationAccumulator::<TestProposal>::new(turn(speech));
        let feedback = interpretation.record_gap(RecordGapToolCall {
            kind: TranslationGapKind::MissingAffordance,
            source_quote: "I appeal to the magistrate.".into(),
            detail: "No appeal channel is available.".into(),
        });

        assert!(matches!(
            feedback,
            CaptureToolFeedback::RecordedAsGap { .. }
        ));
        let report = interpretation.finalize(InterpretationFinalization::StepBudgetExhausted);
        assert_eq!(report.proposals().len(), 0);
        assert_eq!(report.gaps().len(), 2);
        assert_eq!(report.gaps()[0].source().verbatim(), speech);
        assert_eq!(report.gaps()[1].kind(), TranslationGapKind::Unresolved);
        assert_eq!(report.source().source_prose(), speech);
        assert!(report.spans_are_exact());
    }

    #[test]
    fn invalid_proposal_evidence_is_preserved_as_an_unresolved_gap() {
        let source = "I tell Mara the bridge is unsafe.";
        let mut interpretation = InterpretationAccumulator::new(turn(source));
        assert!(matches!(
            interpretation.capture_proposal(
                TestProposal::Speak {
                    recipient_id: "actor:mara",
                    utterance: "warning",
                },
                "warning",
            ),
            CaptureToolFeedback::RecordedAsGap { .. }
        ));

        let report = interpretation.finalize(InterpretationFinalization::InterpreterFinished);
        assert!(report.proposals().is_empty());
        assert_eq!(report.gaps().len(), 1);
        assert_eq!(report.gaps()[0].kind(), TranslationGapKind::Unresolved);
        assert_eq!(report.gaps()[0].source().verbatim(), source);
        assert!(report.spans_are_exact());
    }

    #[test]
    fn source_only_interpretation_is_a_completed_value() {
        let source = "The rain sounds different against copper.";
        let report = InterpretationAccumulator::<TestProposal>::new(turn(source))
            .finalize(InterpretationFinalization::InterpreterFinished);

        assert_eq!(report.source().source_prose(), source);
        assert_eq!(report.source().source_digest(), sha256(source));
        assert!(report.source().receipt_digest().starts_with("sha256:"));
        assert_eq!(report.source().binding().world_revision, 12);
        assert!(report.proposals().is_empty());
        assert!(report.gaps().is_empty());
        assert_eq!(
            report.finalization(),
            InterpretationFinalization::InterpreterFinished
        );
    }

    #[test]
    fn raw_tool_decode_failure_becomes_an_exact_gap() {
        let source = "I reach for the unfamiliar latch.";
        let mut interpretation = InterpretationAccumulator::<TestProposal>::new(turn(source));
        assert!(matches!(
            interpretation.record_tool_decode_failure(
                "attempt_action",
                r#"{"target":17,"oops"}"#,
                "unexpected end of input",
            ),
            CaptureToolFeedback::RecordedAsGap { .. }
        ));

        let report = interpretation.finalize(InterpretationFinalization::InterpreterFinished);
        assert_eq!(report.gaps().len(), 1);
        assert_eq!(report.gaps()[0].kind(), TranslationGapKind::Unresolved);
        assert_eq!(report.gaps()[0].source().verbatim(), source);
        assert!(
            report.gaps()[0]
                .detail()
                .contains("raw_argument_digest=sha256:")
        );
    }

    #[test]
    fn infrastructure_interruption_leaves_the_turn_pending() {
        let source = "I say, \"Wait here.\"";
        let mut interpretation = InterpretationAccumulator::new(turn(source));
        assert_eq!(
            interpretation.capture_proposal(
                TestProposal::Speak {
                    recipient_id: "actor:mara",
                    utterance: "Wait here.",
                },
                "Wait here.",
            ),
            CaptureToolFeedback::Accepted
        );

        let pending = interpretation.into_pending_source();
        assert_eq!(pending.source_prose(), source);
    }

    #[test]
    fn controller_modes_are_explicit_and_scope_neutral() {
        let persona = DecisionControllerDescriptor::narrative_persona("controller:john");
        let gestalt = DecisionControllerDescriptor::operational_agent("controller:rail-council");
        assert_eq!(persona.mode, DecisionControllerMode::NarrativePersona);
        assert_eq!(gestalt.mode, DecisionControllerMode::OperationalAgent);
        assert_ne!(persona, gestalt);
    }

    #[test]
    fn operational_agent_is_a_distinct_typed_surface() {
        let prompt = build_operational_agent_prompt(&OperationalAgentPrompt {
            identity: "The Rail Council gestalt",
            typed_view: "jurisdiction=region:capital; pressure=shortage",
            available_tools: "allocate(resource_id, destination_id, amount)",
            decision_pressure: "Restore grain flow without breaking custody.",
            domain_guidance: "Prefer reversible allocations.",
            step_budget: 4,
        });
        assert!(prompt.contains("not a Persona"));
        assert!(prompt.contains("Permissioned typed view"));
        assert!(prompt.contains("Available typed tools"));
    }
}
