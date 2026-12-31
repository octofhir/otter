//! Owned, default-off diagnostics for JIT compilation and side exits.
//!
//! # Contents
//! - [`JitDebugRequest`] — the immutable capture request copied into a compile
//!   request.
//! - [`JitDebugEvent`] and its helper enums — structured, serializable events
//!   for compilation, inlining, bails, generated-call deopts, and inline-frame
//!   materialization.
//! - [`JitInlinePlanDecision`] binds a planner outcome to a concrete target.
//! - [`JitDebugTotals`] — complete counters independent of the detail limit.
//! - [`JitDebugReport`] — one owned current-format batch of events.
//! - [`JitDebugState`] — isolate-local event storage used by the interpreter.
//! - `property_runtime` — bounded per-site runtime store counters.
//!
//! # Invariants
//! - Capture is disabled by default and a disabled [`JitDebugState`] owns no
//!   event vector.
//! - Event payload construction is lazy: [`JitDebugState::record`] accepts a
//!   closure and never calls it while capture is disabled.
//! - Each batch retains at most [`JIT_DEBUG_EVENT_LIMIT`] events. Once full it
//!   counts drops without invoking further payload builders. Existing property
//!   counters continue updating in place; their event position is first use.
//! - Every public DTO owns its strings and collections. No event contains a raw
//!   VM handle, isolate borrow, executable pointer, sink, lock, or registry.
//! - Reports and events are output-only serialized DTOs. Their public
//!   constructors enforce the event cap and derived truncation metadata.
//! - This module performs no I/O. Hosts decide how and where to serialize a
//!   completed report.
//!
//! # See also
//! - [`crate::jit`] for the compiler hook and owned compile request boundary.
//! - [`crate::Interpreter`] for the isolate that owns the corresponding state.

use serde::{Deserialize, Serialize};

mod property_runtime;
mod totals;
pub use property_runtime::JitPropertyStorePath;
use property_runtime::PropertyRuntimeIndices;
pub(crate) use totals::Observation;
pub use totals::{JitCallSample, JitCompilationTotals, JitDebugTotals, JitInlineSiteTotals};

/// Maximum number of events retained by one isolate capture batch.
pub const JIT_DEBUG_EVENT_LIMIT: usize = 16_384;

/// Immutable JIT diagnostics requested by an embedder.
///
/// The request is cheap to copy into every compiler invocation. The default is
/// fully disabled, so ordinary execution does not retain diagnostic events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JitDebugRequest {
    #[serde(default)]
    capture_events: bool,
    #[serde(default)]
    capture_artifacts: bool,
    #[serde(default)]
    perf_map: bool,
}

impl JitDebugRequest {
    /// Construct an explicitly disabled request.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            capture_events: false,
            capture_artifacts: false,
            perf_map: false,
        }
    }

    /// Construct a request that captures structured JIT events.
    #[must_use]
    pub const fn events() -> Self {
        Self {
            capture_events: true,
            capture_artifacts: false,
            perf_map: false,
        }
    }

    /// Construct a request that captures owned compile artifact bundles.
    #[must_use]
    pub const fn artifacts() -> Self {
        Self {
            capture_events: false,
            capture_artifacts: true,
            perf_map: false,
        }
    }

    /// Enable or disable structured event capture on this request.
    #[must_use]
    pub const fn with_events(mut self, enabled: bool) -> Self {
        self.capture_events = enabled;
        self
    }

    /// Enable or disable compile artifact capture on this request.
    #[must_use]
    pub const fn with_artifacts(mut self, enabled: bool) -> Self {
        self.capture_artifacts = enabled;
        self
    }

    /// Return whether structured event capture is enabled.
    #[must_use]
    pub const fn events_enabled(self) -> bool {
        self.capture_events
    }

    /// Return whether owned compile artifact capture is enabled.
    #[must_use]
    pub const fn artifacts_enabled(self) -> bool {
        self.capture_artifacts
    }

    /// Enable or disable the perf map of installed code on this request.
    #[must_use]
    pub const fn with_perf_map(mut self, enabled: bool) -> Self {
        self.perf_map = enabled;
        self
    }

    /// Return whether installed code is written to the perf map
    /// (`/tmp/perf-<pid>.map`).
    #[must_use]
    pub const fn perf_map_enabled(self) -> bool {
        self.perf_map
    }
}

/// Execution destination or compilation tier associated with a debug event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum JitDebugTier {
    /// Linked bytecode destination before compilation or after invalidation.
    Interpreter,
    /// Template baseline compilation or execution.
    Template,
    /// Feedback-driven optimizing compilation or execution.
    Optimizing,
}

/// Entry point associated with a compile attempt or side exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitDebugTarget {
    /// Ordinary function entry.
    Entry,
    /// Synchronous host-to-VM function entry.
    SyncEntry,
    /// On-stack replacement at one loop header.
    Osr {
        /// Logical bytecode PC of the loop header.
        pc: u32,
    },
}

/// Existing bake poll that first observed a heap pause's yield request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum JitDebugBakeYieldPoint {
    /// Before preparing a root snapshot in either tier.
    RootStart,
    /// Before preparing an optional inline body.
    InlineEntry,
}

/// First observed reason preparation stopped before entering the compiler hook.
///
/// This is a terminal job disposition, not a retry policy. A contention reason
/// does not exclude a simultaneous GC request: the baker preserves its existing
/// short-circuit order and reports the first condition it actually observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitDebugPreHookExit {
    /// The request's monotonic cancellation token was set before hook entry.
    Cancelled,
    /// A heap pause asked the compiler's current read guard to yield.
    ReadRightYield {
        /// Existing poll that first observed the request.
        point: JitDebugBakeYieldPoint,
    },
    /// A bounded shared-state read could not outlast the mutator's write.
    SharedStateContended,
    /// A required body remains an unlinked lazy source record.
    UnlinkedBody,
    /// The source owner or root executable body could not be resolved.
    SourceUnavailable,
    /// A mandatory literal lacks its matching, prepared traced cell.
    LiteralCellUnavailable,
    /// A mandatory literal operand or instruction index is not representable.
    InvalidLiteralOperands,
    /// Prepared bodies do not all resolve to their exact retained owners.
    SourceRetentionFailed,
}

/// Structured terminal outcome of one prepared compile request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitDebugCompileOutcome {
    /// The request was cancelled; a queued cancellation never entered the hook.
    Cancelled,
    /// Native code was produced and accepted by the compiler hook.
    Compiled {
        /// Isolate-assigned identity stamped into the code object.
        code_object_id: u64,
        /// Final native code length in bytes.
        code_bytes: u64,
    },
    /// The selected backend or executable memory is unavailable.
    Unavailable,
    /// The function is outside the selected tier's supported subset.
    Unsupported {
        /// Owned compiler explanation.
        reason: String,
    },
    /// The compiler hook returned an internal error.
    Error {
        /// Owned error message.
        message: String,
    },
}

/// Why an inline candidate was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitInlineRejectionReason {
    /// The call site retains a bounded population of multiple callees.
    Polymorphic,
    /// The ordinary-call population saturated; no bounded target list remains.
    Megamorphic,
    /// The monomorphic target is a static native handled by dedicated leaf
    /// codegen rather than bytecode-body inlining.
    StaticNative {
        /// Declared leaf entry selected from bootstrap identity feedback.
        target: &'static str,
    },
    /// Feedback named a callee that is absent from the execution context.
    MissingCallee,
    /// The callee cannot use the narrow synchronous inline path.
    Ineligible {
        /// The callee is a generator.
        generator: bool,
        /// The callee is an async function.
        async_function: bool,
        /// The callee is an async generator.
        async_generator: bool,
        /// The callee requires an `arguments` object.
        needs_arguments: bool,
        /// The callee declares a rest parameter.
        has_rest: bool,
        /// The callee contains direct `eval`.
        contains_direct_eval: bool,
        /// The callee is a derived constructor.
        derived_constructor: bool,
        /// The callee creates a nested function.
        makes_function: bool,
    },
    /// A compact entry generation measures demand at this eligible call.
    DeferredUntilUsed,
    /// The inline ancestry reached the depth limit for this body size.
    DepthLimit,
    /// The root compilation exhausted its body preparation allowance.
    BodyBudget,
    /// The estimated call frequency fell below the admission threshold.
    LowFrequency,
    /// The source path was absent from the feedback tree.
    PathNotSelected,
    /// The preliminary plan declined this exact source path.
    Plan {
        /// Policy bound reached before snapshot creation.
        reason: crate::jit_inline_plan::InlineLimit,
    },
    /// Preparation yielded to an isolate request at the body boundary.
    BakeYield,
    /// The callee is collecting fresh feedback after an exit.
    Retraining,
    /// The physical caller cannot use this callee's global bindings.
    ForeignRealm,
    /// Source linkage is unavailable to this compilation.
    UnlinkedBody,
    /// Literal allocation proofs could not be prepared.
    LiteralAllocation,
    /// Literal cells could not be prepared.
    LiteralCell,
    /// No immutable compile snapshot exists for the candidate.
    MissingSnapshot,
}

/// Why a successfully compiled mapping was not published by the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitInstallDeclineReason {
    /// Identity or finalized layout did not satisfy installation.
    InvalidCode,
    /// A fact the code was compiled under changed before installation; the
    /// function compiles again.
    DependencyChanged,
    /// Exact finalized mapping and metadata exceeded canonical headroom.
    ResourceBudget {
        /// Entire finalized admission requirement, including registry payload.
        required_bytes: u64,
        /// Canonical physical-lease and host-account headroom after refusal.
        available_bytes: u64,
    },
}

/// Why one observed call target could not bake compiler-generated native
/// linkage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitDirectCallRejectionReason {
    /// Feedback named a function id that has no current execution-context
    /// entry.
    MissingCallee,
    /// The bytecode function requires call semantics outside the synchronous
    /// direct-entry subset.
    IneligibleFunction,
    /// Method feedback could not be converted into immutable
    /// receiver/prototype/slot guard metadata.
    MethodGuardUnavailable,
    /// No current non-OSR installed generation advertises stack-owned entry.
    NoEntryGeneration,
}

/// VM planning result for one compiler-generated call target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitDirectCallPlanOutcome {
    /// One exact installed generation was made available to the backend.
    Available {
        /// Exact isolate-local code generation.
        code_object_id: u64,
        /// Native tier entered by the generated call.
        target_tier: JitDebugTier,
        /// `this` binding emitted for this call site.
        this_mode: crate::jit::JitDirectCallThisMode,
    },
    /// No generated-link plan was made available to the backend.
    Rejected {
        /// Machine-readable planning-stage reason.
        reason: JitDirectCallRejectionReason,
    },
}

/// Why an available direct-call plan did not become generated linkage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum JitDirectCallLoweringRejectionReason {
    /// This backend has no proven function-cell lowering for the reached
    /// call shape and emits its canonical call path instead.
    BackendUnsupported,
    /// The exact callee register/native-stack layout exceeds the bounded
    /// generated-call contract.
    LayoutUnsupported,
    /// The backend cost model selected the smaller canonical call transition
    /// because fixed generated-linkage work would dominate this callee.
    Unprofitable,
    /// Backend dead-code elimination removed the call site.
    Eliminated,
}

/// Final backend lowering selected for one available direct-call plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitDirectCallLoweringOutcome {
    /// The backend emitted the complete compiler-generated call frame and
    /// direct native entry.
    Generated {
        /// Exact isolate-local target generation.
        code_object_id: u64,
        /// Native tier entered by the generated call.
        target_tier: JitDebugTier,
        /// `this` binding emitted for this call site.
        this_mode: crate::jit::JitDirectCallThisMode,
    },
    /// The backend spliced the callee body and emitted no call boundary.
    Inlined,
    /// The backend emitted no generated call for an exact typed reason.
    Rejected {
        /// Machine-readable backend-stage reason.
        reason: JitDirectCallLoweringRejectionReason,
    },
}

/// Why an available static-native leaf plan was not emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum JitStaticNativeCallLoweringRejectionReason {
    /// The call operand count is outside the exact generated leaf contract.
    ArityUnsupported,
    /// Backend layout or target support is unavailable.
    LayoutUnsupported,
    /// Backend dead-code elimination removed the call site.
    Eliminated,
}

/// Final backend lowering selected for a static-native call plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitStaticNativeCallLoweringOutcome {
    /// Exact identity guard plus native machine-code leaf was emitted.
    Generated,
    /// The backend emitted no leaf for a typed reason.
    Rejected {
        /// Machine-readable backend-stage reason.
        reason: JitStaticNativeCallLoweringRejectionReason,
    },
}

/// Final optimizing-tier decision for one budget-admitted inline candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitInlineLoweringOutcome {
    /// The complete optimizing pipeline accepted and spliced the body.
    Inlined,
    /// A named splicer, analysis, or backend contract declined the body.
    Rejected {
        /// Exact typed failure rendered by the owning stage.
        reason: String,
    },
}

/// One prepared target in the root or a retained inline source body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JitInlinePlanDecision {
    /// Function holding the source call.
    pub parent_function_id: u32,
    /// Logical PC in that function.
    pub instruction_pc: u32,
    /// Exact target of the prepared snapshot.
    pub callee_function_id: u32,
    /// Original position in a method guard chain, absent for plain calls.
    pub target_index: Option<u32>,
    /// Full encoded instruction count of the candidate.
    pub instructions: u32,
    /// Funding rule or precise refusal from the prepared-body planner.
    pub admission: crate::jit_inline_plan::InlineAdmission,
    /// Number of splices retained at this site in this parent instance.
    pub retained_splices: u32,
}

/// Typed cold diagnostic returned by one compiler-hook invocation.
///
/// The VM supplies caller identity and tier from the compile request rather
/// than trusting an external backend to repeat them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JitCompilerDiagnostic {
    /// Planner decision and final presence in the emitted unit.
    InlinePlan(JitInlinePlanDecision),
    /// Final decision for one budget-admitted inline body.
    InlineLowered {
        /// Function containing the replaced call instruction.
        parent_function_id: u32,
        /// Logical PC of the call instruction in the parent body.
        instruction_pc: u32,
        /// Encoded byte PC in the parent body.
        byte_pc: u32,
        /// Exact guarded callee function id.
        callee_function_id: u32,
        /// Depth below the optimized unit's root.
        depth: u32,
        /// Exact units charged by the backend's inline budget; Graph uses
        /// the accepted body's bytecode instruction count.
        cost: u32,
        /// Complete pipeline decision.
        outcome: JitInlineLoweringOutcome,
    },
    /// Final backend lowering for one available direct-call plan.
    DirectCallLowered {
        /// Source opcode represented by this generated linkage.
        call_kind: crate::jit::JitDirectCallKind,
        /// Logical PC of the call instruction.
        instruction_pc: u32,
        /// Encoded byte PC used by the compile snapshot's call tables.
        byte_pc: u32,
        /// Exact callee function id for this guarded target.
        callee_function_id: u32,
        /// Zero-based position in the call site's bounded target chain.
        target_index: u32,
        /// Total observed targets represented by the chain.
        target_count: u32,
        /// Actual lowering emitted by the backend.
        outcome: JitDirectCallLoweringOutcome,
    },
    /// Final backend lowering for one available static-native plan.
    StaticNativeCallLowered {
        /// Logical PC of the call instruction.
        instruction_pc: u32,
        /// Encoded byte PC used by the compile snapshot's call tables.
        byte_pc: u32,
        /// Declared leaf entry guarded at the call site.
        target: &'static str,
        /// Actual lowering emitted by the backend.
        outcome: JitStaticNativeCallLoweringOutcome,
    },
}

/// Whether a compiled property CacheIR site reads or writes its slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum JitDebugPropertyAccess {
    /// The site reads the slot.
    Load,
    /// The site writes the slot.
    Store,
}

/// Entry shape and terminal field summarized from one CacheIR program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JitDebugPropertyProgram {
    /// Hidden-class handle the program's first receiver guard requires.
    pub shape: u32,
    /// Shape-owned storage bank and relative terminal value location.
    pub field: crate::object::FieldLocation,
}

/// One structured JIT diagnostics event.
///
/// The enum uses an internally tagged representation so report consumers can
/// dispatch on the current `type` field without parsing human-readable text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum JitDebugEvent {
    /// Optimizing plan and final presence of one prepared inline target.
    InlinePlan {
        /// Outermost function compiled.
        function_id: u32,
        /// Generation produced by this compilation.
        code_object_id: u64,
        /// Candidate identity and decision at the source call.
        #[serde(flatten)]
        decision: JitInlinePlanDecision,
    },
    /// The VM finished baking feedback into an owned compile snapshot.
    CompilePrepared {
        /// Global bytecode function id.
        function_id: u32,
        /// Source-level or synthesized function name.
        function_name: String,
        /// Native tier about to consume the snapshot.
        tier: JitDebugTier,
        /// Entry request or loop header that triggered this whole-body compile.
        target: JitDebugTarget,
        /// Number of frame registers in the function.
        register_count: u32,
        /// Number of declared parameters.
        parameter_count: u32,
        /// Number of bytecode instructions supplied to this compile.
        bytecode_instruction_count: u64,
        /// Entered source-opcode attempts visible before this compile request.
        source_work: u64,
        /// Reasoned generated or optimizing exits observed before this compile.
        exit_count: u64,
        /// Call sites carrying target feedback.
        call_feedback_sites: u32,
        /// Method sites carrying target feedback.
        method_feedback_sites: u32,
        /// Throwing global-load opcodes in the compile snapshot.
        global_load_sites: u32,
        /// Global lexical reads carrying one permanent direct-cell target.
        global_lexical_loads: u32,
        /// Prepared stable traced string cells available as leaf loads.
        literal_cells: u32,
        /// Global object reads carrying one epoch-and-shape guarded own slot.
        global_object_loads: u32,
        /// Exact installed generations available for generated native linkage.
        direct_callees: u32,
        /// Base-constructor sites available for generated construct linkage.
        direct_constructs: u32,
        /// Method sites carrying at least one guarded generated-link plan.
        direct_method_sites: u32,
        /// Total guarded method targets across those sites.
        direct_method_targets: u32,
        /// Native call sites with an exact leaf or general kind entry plan.
        native_calls: u32,
        /// Plain-call callee bodies made available to the body inliner.
        inline_callees: u32,
        /// Monomorphic method bodies baked into the snapshot.
        inline_methods: u32,
    },
    /// Aggregate runtime store observations; positioned at first observation.
    PropertyStoreRuntime {
        /// Global function id owning the source store.
        function_id: u32,
        /// Logical instruction PC, not an encoded byte offset.
        instruction_pc: u32,
        /// Owned property spelling from the validated executable instruction.
        property_name: String,
        /// Selected runtime path; failures name the path that failed.
        path: JitPropertyStorePath,
        /// The selected operation returned an error; prior effects are retained.
        failed: bool,
        /// Success offered a native IC way; this does not assert cell reuse.
        native_way: bool,
        /// Completed observations for this site/path/completion in this batch.
        count: u64,
    },
    /// One property site whose complete immutable CacheIR bank the backend can
    /// transpile into explicit guards and effects.
    ///
    /// A site absent from this stream contains an unsupported program and stays
    /// on its committed canonical boundary as a whole.
    PropertyCacheIrSite {
        /// Global bytecode function id containing the site.
        function_id: u32,
        /// Tier the snapshot was baked for.
        tier: JitDebugTier,
        /// Encoded byte PC used by the compile snapshot's property tables.
        byte_pc: u32,
        /// Whether the site reads or writes the slot.
        access: JitDebugPropertyAccess,
        /// One summary per immutable CacheIR program, in installed order.
        programs: Vec<JitDebugPropertyProgram>,
    },
    /// The VM considered an inline body for a plain or method call.
    InlineCandidate {
        /// Function containing the call site.
        caller_function_id: u32,
        /// Logical PC of the call instruction.
        instruction_pc: u32,
        /// Tier for which the candidate was inspected.
        tier: JitDebugTier,
        /// Candidate callee id, when feedback identified one.
        callee_function_id: Option<u32>,
        /// Cumulative source observations available during this decision.
        sample: Option<JitCallSample>,
        /// Bake-stage rejection reason. `None` means a candidate snapshot was
        /// made available to the backend, which may still reject it for final
        /// size, arity, or tier-specific eligibility constraints.
        bake_rejection: Option<JitInlineRejectionReason>,
    },
    /// A compiler hook produced code, but canonical admission did not publish it.
    InstallDeclined {
        /// Function whose compiled generation was refused.
        function_id: u32,
        /// Exact compiler-produced code object identity.
        code_object_id: u64,
        /// Native tier produced by the hook.
        tier: JitDebugTier,
        /// Typed final installation decision.
        reason: JitInstallDeclineReason,
    },
    /// Captured optimizing-tier splice, attributed to its actual owning code.
    /// Graph reports accepted bodies from its finished graph; VM bake refusal
    /// is an `InlineCandidate` event rather than a guessed backend outcome.
    InlineLowered {
        /// Outermost function whose code object owns the inline unit.
        function_id: u32,
        /// Exact generated code object containing the decision.
        code_object_id: u64,
        /// Tier that made the inline decision.
        tier: JitDebugTier,
        /// Function containing the replaced call instruction.
        parent_function_id: u32,
        /// Logical PC of the call instruction in the parent body.
        instruction_pc: u32,
        /// Encoded byte PC in the parent body.
        byte_pc: u32,
        /// Exact guarded callee function id.
        callee_function_id: u32,
        /// Depth below the optimized unit's root.
        depth: u32,
        /// Exact units charged by the backend's inline budget; Graph uses
        /// the accepted body's bytecode instruction count.
        cost: u32,
        /// Final splice result.
        outcome: JitInlineLoweringOutcome,
    },
    /// One observed call target was made available to the backend or rejected
    /// during VM planning.
    DirectCallPlan {
        /// Source opcode represented by this generated linkage.
        call_kind: crate::jit::JitDirectCallKind,
        /// Function containing the call site.
        caller_function_id: u32,
        /// Logical PC of the call instruction.
        instruction_pc: u32,
        /// Tier for which the target was inspected.
        tier: JitDebugTier,
        /// Exact callee function id for this guarded target.
        callee_function_id: u32,
        /// Zero-based position in the call site's bounded target chain.
        target_index: u32,
        /// Total observed targets represented by the chain.
        target_count: u32,
        /// Exact generated-link planning result.
        outcome: JitDirectCallPlanOutcome,
    },
    /// Final backend lowering for one available direct-call plan.
    DirectCallLowered {
        /// Source opcode represented by this generated linkage.
        call_kind: crate::jit::JitDirectCallKind,
        /// Function containing the call site.
        caller_function_id: u32,
        /// Exact generated caller code object.
        caller_code_object_id: u64,
        /// Logical PC of the call instruction.
        instruction_pc: u32,
        /// Encoded byte PC used by the compile snapshot's call tables.
        byte_pc: u32,
        /// Tier that compiled the caller.
        tier: JitDebugTier,
        /// Exact callee function id for this guarded target.
        callee_function_id: u32,
        /// Zero-based position in the call site's bounded target chain.
        target_index: u32,
        /// Total observed targets represented by the chain.
        target_count: u32,
        /// Actual lowering emitted by the backend.
        outcome: JitDirectCallLoweringOutcome,
    },
    /// One monomorphic static-native target was made available to the backend.
    StaticNativeCallPlan {
        /// Function containing the call site.
        caller_function_id: u32,
        /// Logical PC of the call instruction.
        instruction_pc: u32,
        /// Tier for which the target was selected.
        tier: JitDebugTier,
        /// Declared leaf entry.
        target: &'static str,
    },
    /// Final backend lowering for one native leaf call plan.
    StaticNativeCallLowered {
        /// Function containing the call site.
        caller_function_id: u32,
        /// Exact generated caller code object.
        caller_code_object_id: u64,
        /// Logical PC of the call instruction.
        instruction_pc: u32,
        /// Encoded byte PC used by the compile snapshot's call tables.
        byte_pc: u32,
        /// Tier that compiled the caller.
        tier: JitDebugTier,
        /// Declared leaf entry.
        target: &'static str,
        /// Actual lowering emitted by the backend.
        outcome: JitStaticNativeCallLoweringOutcome,
    },
    /// One prepared compile request reached terminal acknowledgement.
    CompileFinished {
        /// Global bytecode function id.
        function_id: u32,
        /// Tier asked to compile the function.
        tier: JitDebugTier,
        /// Function entry or loop-OSR target.
        target: JitDebugTarget,
        /// First observed preparation refusal, or `None` if the hook ran.
        /// An entered hook may still return a cancelled terminal outcome.
        pre_hook_exit: Option<JitDebugPreHookExit>,
        /// Worker start on the isolate's monotonic diagnostics clock, or `None`
        /// when preparation never entered the hook.
        compile_started_ns: Option<u64>,
        /// Delay from request readiness to worker start, or terminal queued
        /// cancellation for a request that was never started.
        queue_delay_ns: u64,
        /// Worker preparation plus hook wall duration; zero for a skipped hook.
        compile_duration_ns: u64,
        /// Lowered IR operations presented to native emission, or zero when no
        /// code object was produced.
        ir_node_count: u64,
        /// Typed compiler result.
        outcome: JitDebugCompileOutcome,
    },
    /// Native execution returned to the interpreter at a precise PC.
    Bail {
        /// Global bytecode function id.
        function_id: u32,
        /// Source-level or synthesized function name.
        function_name: String,
        /// Tier that produced the side exit.
        tier: JitDebugTier,
        /// Entry shape used for the native invocation.
        target: JitDebugTarget,
        /// Logical PC at which interpreter execution resumes.
        resume_pc: u32,
        /// Typed cause carried by the side exit.
        exit_reason: crate::native_abi::ExitReason,
        /// Policy requested by the side exit.
        exit_action: crate::native_abi::ExitAction,
        /// Human-readable opcode name, when the PC resolves.
        op_debug: Option<String>,
        /// Human-readable operand rendering, when the PC resolves.
        operands_debug: Option<String>,
    },
    /// One generation entered through the call trampoline took a side exit.
    EnteredGenerationDeopt {
        /// Global bytecode function id of the deoptimizing callee.
        callee_function_id: u32,
        /// Exact isolate-local generated callee code generation.
        callee_code_object_id: u64,
        /// Tier that owned the generated callee frame.
        callee_tier: JitDebugTier,
        /// Exact logical PC at which the callee resumes in the interpreter.
        callee_resume_pc: u32,
        /// Typed reason carried by the callee's side exit.
        exit_reason: crate::native_abi::ExitReason,
        /// Policy requested by the callee's side exit.
        exit_action: crate::native_abi::ExitAction,
    },
    /// One interpreter frame was materialized from an inline deopt record.
    InlineDeoptFrame {
        /// Zero-based position in the reconstructed inline-frame chain.
        index: u32,
        /// Total number of reconstructed inline frames.
        total: u32,
        /// Global bytecode function id of the materialized callee.
        function_id: u32,
        /// Logical PC at which the materialized frame resumes.
        resume_pc: u32,
    },
}

/// Owned current-format batch of structured JIT diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JitDebugReport {
    totals: JitDebugTotals,
    events: Vec<JitDebugEvent>,
    #[serde(rename = "droppedEvents")]
    dropped_events: u64,
    truncated: bool,
}

impl JitDebugReport {
    /// Construct a current-format report from owned events.
    #[must_use]
    pub fn from_events(events: Vec<JitDebugEvent>) -> Self {
        let mut totals = JitDebugTotals::default();
        for event in &events {
            totals.observe(event.into());
        }
        let dropped_events =
            u64::try_from(events.len().saturating_sub(JIT_DEBUG_EVENT_LIMIT)).unwrap_or(u64::MAX);
        let events = events
            .into_iter()
            .take(JIT_DEBUG_EVENT_LIMIT)
            .collect::<Vec<_>>()
            .into_boxed_slice()
            .into_vec();
        Self::from_captured(events, dropped_events, totals)
    }

    fn from_captured(
        events: Vec<JitDebugEvent>,
        dropped_events: u64,
        totals: JitDebugTotals,
    ) -> Self {
        Self {
            totals,
            events,
            dropped_events,
            truncated: dropped_events != 0,
        }
    }

    /// Inspect counts across the full capture, including truncated details.
    #[must_use]
    pub fn totals(&self) -> &JitDebugTotals {
        &self.totals
    }

    /// Borrow the captured events in emission order.
    #[must_use]
    pub fn events(&self) -> &[JitDebugEvent] {
        &self.events
    }

    /// Consume the report and return its owned events.
    #[must_use]
    pub fn into_events(self) -> Vec<JitDebugEvent> {
        self.events
    }

    /// Number of events omitted after the bounded capture filled.
    #[must_use]
    pub const fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    /// Return whether this report omitted one or more events.
    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.truncated
    }

    /// Return whether the report contains no events.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Merge a later report while preserving event order and the hard cap.
    #[must_use]
    pub fn merged(mut self, other: Self) -> Self {
        self.totals.merge(other.totals);
        let available = JIT_DEBUG_EVENT_LIMIT.saturating_sub(self.events.len());
        let appended = available.min(other.events.len());
        let newly_dropped =
            u64::try_from(other.events.len().saturating_sub(appended)).unwrap_or(u64::MAX);
        self.events.extend(other.events.into_iter().take(appended));
        self.dropped_events = self
            .dropped_events
            .saturating_add(other.dropped_events)
            .saturating_add(newly_dropped);
        self.truncated = self.dropped_events != 0;
        self
    }
}

/// One enabled capture. The event indices and the vector they name always
/// have the same owner and lifetime, independent of the profiler.
#[derive(Debug, Default)]
struct Capture {
    events: Vec<JitDebugEvent>,
    totals: JitDebugTotals,
    dropped_events: u64,
    property_runtime: PropertyRuntimeIndices,
}

impl Capture {
    fn reserve(&mut self) -> bool {
        if self.events.len() == JIT_DEBUG_EVENT_LIMIT {
            self.dropped_events = self.dropped_events.saturating_add(1);
            return false;
        }
        true
    }
}

/// Isolate-local storage for default-off JIT diagnostics.
///
/// This state deliberately owns data instead of a callback sink. Compiler hooks
/// remain immutable and sendable, while the single-threaded interpreter records
/// and later transfers complete event batches without synchronization.
#[derive(Debug)]
pub(crate) struct JitDebugState {
    request: JitDebugRequest,
    /// The perf map, opened on the first installed code object.
    perf_map: Option<std::fs::File>,
    /// Shared code objects already named in the perf map.
    perf_map_named: rustc_hash::FxHashSet<u64>,
    capture: Option<Box<Capture>>,
    monotonic_origin: std::time::Instant,
}

impl Default for JitDebugState {
    fn default() -> Self {
        Self::new(JitDebugRequest::default())
    }
}

impl JitDebugState {
    /// Construct state for one immutable capture request.
    pub(crate) fn new(request: JitDebugRequest) -> Self {
        Self {
            request,
            perf_map: None,
            perf_map_named: rustc_hash::FxHashSet::default(),
            capture: request.events_enabled().then(Box::default),
            monotonic_origin: std::time::Instant::now(),
        }
    }

    /// Return the request copied into compiler invocations.
    pub(crate) const fn request(&self) -> JitDebugRequest {
        self.request
    }

    /// Current isolate-relative monotonic timestamp for compile telemetry.
    pub(crate) fn monotonic_ns(&self) -> u64 {
        self.monotonic_origin
            .elapsed()
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64
    }

    /// Replace the capture request and reset retained events.
    ///
    /// Enabling starts a fresh batch; disabling immediately drops the previous
    /// batch and returns the state to its allocation-free representation.
    pub(crate) fn set_request(&mut self, request: JitDebugRequest) {
        self.request = request;
        self.capture = request.events_enabled().then(Box::default);
    }

    /// Start a fresh top-level capture while preserving enabled-buffer capacity.
    pub(crate) fn begin_batch(&mut self) {
        if let Some(capture) = self.capture.as_deref_mut() {
            capture.property_runtime.clear();
            capture.events.clear();
            capture.totals = JitDebugTotals::default();
            capture.dropped_events = 0;
        }
    }

    /// Observe first, then reserve one bounded detail slot.
    pub(crate) fn reserve_event(&mut self, observation: Observation) -> bool {
        let Some(capture) = self.capture.as_deref_mut() else {
            return false;
        };
        capture.totals.observe(observation);
        capture.reserve()
    }

    /// Fill a slot returned by [`Self::reserve_event`].
    pub(crate) fn push_reserved(&mut self, event: JitDebugEvent) {
        let capture = self
            .capture
            .as_deref_mut()
            .expect("reserved JIT debug slot requires enabled capture");
        debug_assert!(capture.events.len() < JIT_DEBUG_EVENT_LIMIT);
        capture.events.push(event);
    }

    /// Lazily record one event when capture is enabled and has capacity.
    ///
    /// `build` is not invoked while disabled or full, so formatting function
    /// names, operands, or compiler explanations has no hidden tail cost.
    pub(crate) fn record(
        &mut self,
        observation: Observation,
        build: impl FnOnce() -> JitDebugEvent,
    ) {
        if self.reserve_event(observation) {
            self.push_reserved(build());
        }
    }

    /// Drain the current batch into an owned report.
    ///
    /// Disabled state returns `None`. Enabled state returns `Some`, including
    /// when no events were recorded, so callers can distinguish an empty capture
    /// from diagnostics that were never requested.
    pub(crate) fn take_report(&mut self) -> Option<JitDebugReport> {
        let capture = self.capture.as_deref_mut()?;
        capture.property_runtime.clear();
        Some(JitDebugReport::from_captured(
            std::mem::take(&mut capture.events),
            std::mem::take(&mut capture.dropped_events),
            std::mem::take(&mut capture.totals),
        ))
    }
}

impl JitDebugState {
    /// [`Self::record_perf_map`] for a shared code object many installs
    /// report: named once.
    pub(crate) fn record_perf_map_once(&mut self, address: u64, len: usize, name: &str) {
        if self.request.perf_map_enabled() && self.perf_map_named.insert(address) {
            self.record_perf_map(address, len, name);
            // A shared routine has no artifact bundle of its own: its bytes
            // go beside the map, so a profile can be read down to its
            // instructions.
            // SAFETY: `address..address + len` is the routine's finalized,
            // readable code in the isolate's code space, which outlives it.
            let bytes = unsafe { std::slice::from_raw_parts(address as *const u8, len) };
            let file = name.replace(':', "-");
            let _ = std::fs::write(
                format!("/tmp/perf-{}.{file}.bin", std::process::id()),
                bytes,
            );
        }
    }

    /// Append one installed code object to the perf map in the
    /// `START SIZE name` form `perf` reads.
    /// A map that cannot be written is skipped: it is a diagnostic.
    pub(crate) fn record_perf_map(&mut self, address: u64, len: usize, name: &str) {
        use std::io::Write;
        if !self.request.perf_map_enabled() {
            return;
        }
        if self.perf_map.is_none() {
            let path = format!("/tmp/perf-{}.map", std::process::id());
            self.perf_map = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok();
        }
        if let Some(map) = &mut self.perf_map {
            let _ = writeln!(map, "{address:x} {len:x} {name}");
        }
    }
}

impl crate::Interpreter {
    /// Install an explicit default-off JIT diagnostics request.
    pub fn set_jit_debug_request(&mut self, request: JitDebugRequest) {
        self.jit_debug.set_request(request);
        self.jit_artifacts.set_request(request);
    }

    /// Return the diagnostics request copied into compiler-hook invocations.
    #[must_use]
    pub fn jit_debug_request(&self) -> JitDebugRequest {
        self.jit_debug.request()
    }

    /// Start a fresh top-level JIT diagnostics batch.
    pub fn begin_jit_debug_capture(&mut self) {
        self.jit_debug.begin_batch();
        self.jit_artifacts.begin_batch();
    }

    /// Record an owned event without constructing its payload while disabled.
    pub(crate) fn record_jit_debug_event(
        &mut self,
        observation: Observation,
        build: impl FnOnce() -> JitDebugEvent,
    ) {
        self.jit_debug.record(observation, build);
    }

    /// Reserve a diagnostics slot before computing an expensive payload.
    pub(crate) fn reserve_jit_debug_event(&mut self, observation: Observation) -> bool {
        self.jit_debug.reserve_event(observation)
    }

    /// Publish an event after [`Self::reserve_jit_debug_event`] succeeds.
    pub(crate) fn push_reserved_jit_debug_event(&mut self, event: JitDebugEvent) {
        self.jit_debug.push_reserved(event);
    }

    /// Drain the current diagnostics batch into an owned report.
    #[must_use]
    pub fn take_jit_debug_report(&mut self) -> Option<JitDebugReport> {
        self.jit_debug.take_report()
    }

    /// Retain one successful compile artifact in the current bounded batch.
    pub(crate) fn record_jit_artifact(&mut self, artifact: crate::JitArtifactBundle) {
        self.jit_artifacts.record(artifact);
    }

    /// Drain the current compile artifact batch.
    ///
    /// Disabled state returns `None`. Enabled state returns `Some`, including
    /// when no successful native compile occurred.
    #[must_use]
    pub fn take_jit_artifacts(&mut self) -> Option<crate::JitArtifactBatch> {
        self.jit_artifacts.take_batch()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use serde_json::json;

    use super::*;

    fn sample_event() -> JitDebugEvent {
        JitDebugEvent::CompileFinished {
            function_id: 7,
            tier: JitDebugTier::Template,
            target: JitDebugTarget::Entry,
            pre_hook_exit: None,
            compile_started_ns: Some(10),
            queue_delay_ns: 2,
            compile_duration_ns: 30,
            ir_node_count: 0,
            outcome: JitDebugCompileOutcome::Unsupported {
                reason: "unsupported opcode".to_string(),
            },
        }
    }

    #[test]
    fn request_is_disabled_by_default() {
        assert_eq!(JitDebugRequest::default(), JitDebugRequest::disabled());
        assert!(!JitDebugRequest::default().events_enabled());
        assert!(!JitDebugRequest::default().artifacts_enabled());
        assert!(JitDebugRequest::events().events_enabled());
        assert!(!JitDebugRequest::events().artifacts_enabled());
        assert!(JitDebugRequest::artifacts().artifacts_enabled());
        assert!(!JitDebugRequest::artifacts().events_enabled());
        assert_eq!(
            JitDebugRequest::disabled()
                .with_events(true)
                .with_artifacts(true),
            JitDebugRequest {
                capture_events: true,
                capture_artifacts: true,
                perf_map: false,
            }
        );
        assert!(
            JitDebugRequest::disabled()
                .with_perf_map(true)
                .perf_map_enabled()
        );
    }

    #[test]
    fn disabled_state_does_not_build_event_payload() {
        let mut state = JitDebugState::default();
        let called = Cell::new(false);

        state.record(Observation::Compile(JitDebugTier::Template, false), || {
            called.set(true);
            sample_event()
        });

        assert!(!called.get());
        assert_eq!(state.request(), JitDebugRequest::disabled());
        assert!(state.take_report().is_none());
    }

    #[test]
    fn pre_hook_dispositions_serialize_without_conflating_entered_cancellation() {
        for (reason, text) in [
            (JitDebugPreHookExit::Cancelled, "cancelled"),
            (
                JitDebugPreHookExit::ReadRightYield {
                    point: JitDebugBakeYieldPoint::RootStart,
                },
                "readRightYield",
            ),
            (
                JitDebugPreHookExit::SharedStateContended,
                "sharedStateContended",
            ),
            (JitDebugPreHookExit::UnlinkedBody, "unlinkedBody"),
            (JitDebugPreHookExit::SourceUnavailable, "sourceUnavailable"),
            (
                JitDebugPreHookExit::LiteralCellUnavailable,
                "literalCellUnavailable",
            ),
            (
                JitDebugPreHookExit::InvalidLiteralOperands,
                "invalidLiteralOperands",
            ),
            (
                JitDebugPreHookExit::SourceRetentionFailed,
                "sourceRetentionFailed",
            ),
        ] {
            let mut event = sample_event();
            let JitDebugEvent::CompileFinished {
                pre_hook_exit,
                compile_started_ns,
                compile_duration_ns,
                outcome,
                ..
            } = &mut event
            else {
                unreachable!()
            };
            *pre_hook_exit = Some(reason);
            *compile_started_ns = None;
            *compile_duration_ns = 0;
            *outcome = JitDebugCompileOutcome::Cancelled;
            let json = serde_json::to_value(event).unwrap();
            assert_eq!(json["preHookExit"]["kind"], text);
            if matches!(reason, JitDebugPreHookExit::ReadRightYield { .. }) {
                assert_eq!(json["preHookExit"]["point"], "rootStart");
            } else {
                assert!(json["preHookExit"].get("point").is_none());
            }
            assert!(json["compileStartedNs"].is_null());
            assert_eq!(json["outcome"]["kind"], "cancelled");
        }
        for (point, text) in [
            (JitDebugBakeYieldPoint::RootStart, "rootStart"),
            (JitDebugBakeYieldPoint::InlineEntry, "inlineEntry"),
        ] {
            assert_eq!(
                serde_json::to_value(JitDebugPreHookExit::ReadRightYield { point }).unwrap(),
                serde_json::json!({ "kind": "readRightYield", "point": text })
            );
        }
        let mut event = sample_event();
        let JitDebugEvent::CompileFinished { outcome, .. } = &mut event else {
            unreachable!()
        };
        *outcome = JitDebugCompileOutcome::Cancelled;
        let json = serde_json::to_value(event).unwrap();
        assert!(
            json["preHookExit"].is_null(),
            "an entered hook can later cancel"
        );
        assert_eq!(json["compileStartedNs"], 10);
    }

    #[test]
    fn enabled_state_drains_owned_reports() {
        let mut state = JitDebugState::new(JitDebugRequest::events());
        state.record(
            Observation::Compile(JitDebugTier::Template, false),
            sample_event,
        );

        let report = state.take_report().expect("capture is enabled");
        assert_eq!(report.events(), &[sample_event()]);

        let next = state.take_report().expect("capture remains enabled");
        assert!(next.is_empty());
    }

    #[test]
    fn report_serialization_has_current_shape_and_event_tags() {
        let report = JitDebugReport::from_events(vec![JitDebugEvent::CompilePrepared {
            function_id: 11,
            function_name: "hotLoop".to_string(),
            tier: JitDebugTier::Optimizing,
            target: JitDebugTarget::Osr { pc: 4 },
            register_count: 8,
            parameter_count: 1,
            bytecode_instruction_count: 9,
            source_work: 1_000,
            exit_count: 2,
            call_feedback_sites: 2,
            method_feedback_sites: 3,
            global_load_sites: 6,
            global_lexical_loads: 4,
            literal_cells: 3,
            global_object_loads: 5,
            direct_callees: 1,
            direct_constructs: 2,
            direct_method_sites: 2,
            direct_method_targets: 5,
            native_calls: 1,
            inline_callees: 1,
            inline_methods: 0,
        }]);

        assert_eq!(
            serde_json::to_value(report).expect("serialize report"),
            json!({
                "totals": JitDebugTotals::default(),
                "events": [{
                    "type": "compilePrepared",
                    "functionId": 11,
                    "functionName": "hotLoop",
                    "tier": "optimizing",
                    "target": {
                        "kind": "osr",
                        "pc": 4
                    },
                    "registerCount": 8,
                    "parameterCount": 1,
                    "bytecodeInstructionCount": 9,
                    "sourceWork": 1000,
                    "exitCount": 2,
                    "callFeedbackSites": 2,
                    "methodFeedbackSites": 3,
                    "globalLoadSites": 6,
                    "globalLexicalLoads": 4,
                    "literalCells": 3,
                    "globalObjectLoads": 5,
                    "directCallees": 1,
                    "directConstructs": 2,
                    "directMethodSites": 2,
                    "directMethodTargets": 5,
                    "nativeCalls": 1,
                    "inlineCallees": 1,
                    "inlineMethods": 0
                }],
                "droppedEvents": 0,
                "truncated": false
            })
        );
    }

    #[test]
    fn install_declined_serialization_reports_the_final_admission_domain() {
        for (reason, expected) in [
            (
                JitInstallDeclineReason::InvalidCode,
                json!({"kind": "invalidCode"}),
            ),
            (
                JitInstallDeclineReason::DependencyChanged,
                json!({"kind": "dependencyChanged"}),
            ),
            (
                JitInstallDeclineReason::ResourceBudget {
                    required_bytes: 8192,
                    available_bytes: 4096,
                },
                json!({"kind": "resourceBudget", "requiredBytes": 8192, "availableBytes": 4096}),
            ),
        ] {
            let event = JitDebugEvent::InstallDeclined {
                function_id: 7,
                code_object_id: 19,
                tier: JitDebugTier::Template,
                reason,
            };
            assert_eq!(
                serde_json::to_value(event).unwrap(),
                json!({
                    "type": "installDeclined", "functionId": 7, "codeObjectId": 19,
                    "tier": "template", "reason": expected,
                })
            );
        }
    }

    #[test]
    fn available_inline_candidate_does_not_claim_backend_acceptance() {
        let value = serde_json::to_value(JitDebugEvent::InlineCandidate {
            caller_function_id: 3,
            instruction_pc: 9,
            tier: JitDebugTier::Optimizing,
            callee_function_id: Some(4),
            sample: None,
            bake_rejection: None,
        })
        .expect("serialize inline candidate");

        assert_eq!(value["type"], "inlineCandidate");
        assert_eq!(value["callerFunctionId"], 3);
        assert_eq!(value["calleeFunctionId"], 4);
        assert!(value["bakeRejection"].is_null());
    }

    #[test]
    fn inline_lowering_names_the_complete_pipeline_rejection() {
        let value = serde_json::to_value(JitDebugEvent::InlineLowered {
            function_id: 3,
            code_object_id: 8,
            tier: JitDebugTier::Optimizing,
            parent_function_id: 4,
            instruction_pc: 9,
            byte_pc: 72,
            callee_function_id: 5,
            depth: 2,
            cost: 41,
            outcome: JitInlineLoweringOutcome::Rejected {
                reason: "SsaConstruction(RegisterOutOfRange)".to_string(),
            },
        })
        .expect("serialize inline lowering");

        assert_eq!(value["type"], "inlineLowered");
        assert_eq!(value["functionId"], 3);
        assert_eq!(value["parentFunctionId"], 4);
        assert_eq!(value["calleeFunctionId"], 5);
        assert_eq!(value["depth"], 2);
        assert_eq!(value["cost"], 41);
        assert_eq!(value["outcome"]["kind"], "rejected");
        assert_eq!(
            value["outcome"]["reason"],
            "SsaConstruction(RegisterOutOfRange)"
        );
    }

    #[test]
    fn direct_call_cost_rejection_has_a_stable_typed_name() {
        let value = serde_json::to_value(JitDirectCallLoweringOutcome::Rejected {
            reason: JitDirectCallLoweringRejectionReason::Unprofitable,
        })
        .expect("serialize direct-call lowering");

        assert_eq!(
            value,
            json!({
                "kind": "rejected",
                "reason": "unprofitable"
            })
        );
    }

    #[test]
    fn direct_call_backend_rejection_has_a_stable_typed_name() {
        let value = serde_json::to_value(JitDirectCallLoweringOutcome::Rejected {
            reason: JitDirectCallLoweringRejectionReason::BackendUnsupported,
        })
        .expect("serialize direct-call lowering");
        assert_eq!(
            value,
            json!({"kind": "rejected", "reason": "backendUnsupported"})
        );
    }

    #[test]
    fn full_capture_drops_without_building_more_payloads() {
        let mut state = JitDebugState::new(JitDebugRequest::events());
        state.capture.as_mut().unwrap().events = vec![sample_event(); JIT_DEBUG_EVENT_LIMIT];
        let called = Cell::new(false);

        state.record(Observation::Compile(JitDebugTier::Template, false), || {
            called.set(true);
            sample_event()
        });

        assert!(!called.get());
        let report = state.take_report().expect("capture is enabled");
        assert_eq!(report.events().len(), JIT_DEBUG_EVENT_LIMIT);
        assert_eq!(report.dropped_events(), 1);
        assert!(report.truncated());
    }

    #[test]
    fn public_report_construction_and_merge_preserve_the_hard_cap() {
        let mut oversized = Vec::with_capacity(JIT_DEBUG_EVENT_LIMIT * 4);
        oversized.extend(vec![sample_event(); JIT_DEBUG_EVENT_LIMIT + 2]);
        let report = JitDebugReport::from_events(oversized);
        assert_eq!(report.events().len(), JIT_DEBUG_EVENT_LIMIT);
        assert_eq!(report.events.capacity(), JIT_DEBUG_EVENT_LIMIT);
        assert_eq!(report.dropped_events(), 2);

        let merged = report.merged(JitDebugReport::from_events(vec![sample_event()]));
        assert_eq!(merged.events().len(), JIT_DEBUG_EVENT_LIMIT);
        assert_eq!(merged.dropped_events(), 3);
        assert_eq!(
            merged.totals().compilation[&JitDebugTier::Template].attempts,
            JIT_DEBUG_EVENT_LIMIT as u64 + 3
        );
        assert!(merged.truncated());
    }

    #[test]
    fn disabling_state_discards_pending_events_without_building_more() {
        let mut state = JitDebugState::new(JitDebugRequest::events());
        state.record(
            Observation::Compile(JitDebugTier::Template, false),
            sample_event,
        );
        state.set_request(JitDebugRequest::disabled());

        let called = Cell::new(false);
        state.record(Observation::Compile(JitDebugTier::Template, false), || {
            called.set(true);
            sample_event()
        });

        assert!(!called.get());
        assert!(state.take_report().is_none());
    }
}
