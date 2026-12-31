//! Native JIT tiers for the Otter VM.
//!
//! The baseline compiler is a template macro-assembler that
//! lowers Otter register bytecode directly to native machine code with fixed
//! register windows and canonical miss exits. The optimizing tier is the graph tier: an
//! SSA graph built straight from bytecode and feedback, with calls inlined,
//! live-interval allocation with planned canonical homes, and AArch64/x86_64 code
//! generation. Every
//! code object is a [`CompiledCode`] placed in its compiler's [`CodeMemory`].
//!
//! # Contents
//! - [`CompiledCode`] — a finalized, owned block of executable machine code
//!   plus its entry offset. The foundational output type every compile produces.
//! - [`CodeMemory`] — one compiler's executable regions, holding its code
//!   objects at the granularity required for safe publication.
//! - [`NativeCodeSpace`] — that memory with the routines every code object
//!   of the compiler calls.
//! - `graph` — the optimizing compiler (AArch64/x86_64).
//! - `intrinsic_calls` — shared admission for identity-proven ordinary calls.
//! - [`optimizing`] — finalized optimizing code objects with function and
//!   loop-header OSR entries.
//! - Default-off owned artifact sidecars containing tier input, exact code,
//!   code maps, deopt metadata, and safepoints for outer-host persistence.
//!
//! # Invariants
//! - **`unsafe` is contained here.** This crate lifts the workspace
//!   `forbid(unsafe_code)` (like `otter-gc`) because emitting and executing
//!   machine code requires executable mappings and fn-pointer transmutes. All `unsafe`
//!   stays behind this crate's safe API; `otter-vm` keeps the ban and reaches
//!   the JIT through a runtime-wired trait hook (no dependency cycle).
//! - **Canonical GC roots.** Template code roots its published register window.
//!   Optimizing entries initialize the whole tagged spill region before
//!   publication. Collecting slow paths save exact-live registers to canonical
//!   homes and reload relocated values afterwards; unboxed homes occupy a
//!   separate region. Pure guard exits materialize register-only values into
//!   canonical homes on the cold path before frame reconstruction.
//! - **One runtime stack.** The optimizing tier and template baseline share the
//!   VM-owned hook, registry, frame array, and fallback interpreter; neither is
//!   a parallel engine/runtime stack.
//! - **JIT is runtime-optional.** When executable memory cannot be obtained
//!   (missing macOS `allow-jit` entitlement, locked sandbox, etc.) the engine
//!   falls back to the interpreter; the JIT never hard-fails execution.
//! - **Diagnostics stay cold and owned.** Disabled compilation does not build
//!   maps, format tier input, or clone code. Enabled sidecars contain no GC
//!   handles, executable pointers, runtime borrows, locks, or sinks.
//!
//! # See also
//! - `JIT_DESIGN.md` — full design, phasing, and the §3.2 backend decision.
//! - `otter-gc` — the moving collector, `FrameRoots`, and the W^X/rooting
//!   contract this tier must honor.

mod allocation;
#[cfg(target_arch = "aarch64")]
mod arm64;
mod artifact;
mod call_linkage;
mod code;
mod code_memory;
mod entry;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod field_access;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod field_store;
mod frame;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod graph;
mod intrinsic_calls;
mod measurement;
pub mod optimizing;
mod return_sites;
mod routines;
mod template;
#[cfg(target_arch = "x86_64")]
mod x86_64;

pub use code::CompiledCode;
pub use code_memory::CodeMemory;
pub use entry::{BackendFailure, TransitionTable, Unsupported};
pub use measurement::{
    JitCompilerMeasurement, JitCompilerProbe, JitMeasurementTier, MeasuredCompilation,
    MeasuredValidation,
};
pub use optimizing::{CompileFailure, OptimizedCode, compile_optimized};
pub use routines::NativeCodeSpace;
pub use template::{TemplateCode, compile};

/// Native-tier policy selected by the embedding runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitTierPolicy {
    /// Enable the optimizing tier alongside the template baseline.
    ProductionTiered,
    /// Compile only with the template tier.
    TemplateOnly,
}

/// JIT compiler implementation wired into `otter-vm` through the VM-owned
/// [`otter_vm::JitCompilerHook`] trait.
///
/// The constructor requires an explicit [`JitTierPolicy`]. Hosts that want
/// interpreter-only execution do not install the hook.
pub struct OtterJitCompiler {
    policy: JitTierPolicy,
    /// Hook-lifetime resolution of the transition inventory; every compile
    /// bakes entry addresses through this table.
    transitions: TransitionTable,
    /// Executable memory every code object this compiler emits is placed
    /// in, with the routines that code calls.
    code_space: NativeCodeSpace,
}

impl Default for OtterJitCompiler {
    fn default() -> Self {
        Self::production_tiered()
    }
}

impl std::fmt::Debug for OtterJitCompiler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OtterJitCompiler")
            .field("policy", &self.policy)
            .finish()
    }
}

impl OtterJitCompiler {
    /// Construct the production tiered compiler.
    #[must_use]
    pub fn production_tiered() -> Self {
        Self::with_policy(JitTierPolicy::ProductionTiered)
    }

    /// Construct a template-only compiler.
    #[must_use]
    pub fn template_only() -> Self {
        Self::with_policy(JitTierPolicy::TemplateOnly)
    }

    /// Whether this compiler policy admits optimizing promotion on this
    /// target: the optimizing tier generates AArch64 code.
    ///
    /// This scalar query keeps clients from importing the VM's compiler-hook
    /// contract merely to verify a selected production policy.
    #[must_use]
    pub fn supports_optimizing_tier(&self) -> bool {
        self.policy == JitTierPolicy::ProductionTiered
            && cfg!(any(target_arch = "aarch64", target_arch = "x86_64"))
    }

    fn with_policy(policy: JitTierPolicy) -> Self {
        let transitions = TransitionTable::resolve();
        Self {
            policy,
            transitions,
            code_space: NativeCodeSpace::new(),
        }
    }
}

impl otter_vm::JitCompilerHook for OtterJitCompiler {
    fn optimizing_tier_enabled(&self) -> bool {
        self.supports_optimizing_tier()
    }

    fn runtime_stub_bindings(&self) -> Vec<otter_vm::JitRuntimeStubBinding> {
        entry::runtime_stub_bindings()
    }

    // The baseline tier serves OSR requests too: every whole-function body
    // contains one OSR trampoline per verified back-edge target, so a hot loop with an opcode
    // outside the compiled subset still tiers up to a native loop body
    // instead of interpreting.
    fn compile_function(
        &self,
        request: otter_vm::JitCompileRequest,
    ) -> Result<otter_vm::JitCompileStatus, otter_vm::JitCompileError> {
        let fid = request.snapshot.code_block.id;
        let capture_events = request.debug.events_enabled();
        let artifact_request = request
            .debug
            .artifacts_enabled()
            .then_some(request.artifact_identity)
            .flatten()
            .map(|identity| artifact::ArtifactRequest {
                identity,
                tier: otter_vm::JitDebugTier::Template,
                entry: request
                    .osr_pc
                    .map_or(otter_vm::JitDebugTarget::Entry, |pc| {
                        otter_vm::JitDebugTarget::Osr { pc }
                    }),
            });
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        let compiled = template::compile_with_artifacts(
            &request.snapshot,
            request.code_object_id,
            &self.transitions,
            &self.code_space,
            artifact_request,
            capture_events,
        );
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        let compiled = {
            let _ = artifact_request;
            template::compile(
                &request.snapshot,
                request.code_object_id,
                &self.transitions,
                &self.code_space,
            )
            .map(|code| artifact::NativeCompileOutput {
                code,
                artifact: None,
                required_cells: Box::default(),
                diagnostics: Box::default(),
                ir_node_count: u64::try_from(request.snapshot.instructions.len())
                    .unwrap_or(u64::MAX),
            })
        };
        match compiled {
            Ok(output) => Ok(otter_vm::JitCompileStatus::Compiled {
                code: std::sync::Arc::new(output.code),
                required_cells: output.required_cells,
                artifact: output.artifact,
                diagnostics: output.diagnostics,
                ir_node_count: output.ir_node_count,
            }),
            // An unencodable label reference is a property of this function's
            // code size, not a transient resource failure: retrying cannot
            // succeed, so it reports as an ordinary unsupported shape.
            Err(Unsupported::Backend(failure)) if failure != BackendFailure::Relocation => {
                Ok(otter_vm::JitCompileStatus::Unavailable)
            }
            Err(reason) => Ok(otter_vm::JitCompileStatus::Unsupported {
                reason: format!("function {fid} not in template subset: {reason:?}"),
            }),
        }
    }

    fn compile_optimized_function(
        &self,
        request: otter_vm::JitCompileRequest,
    ) -> Result<otter_vm::JitCompileStatus, otter_vm::JitCompileError> {
        if request.cancellation.is_cancelled() {
            return Ok(otter_vm::JitCompileStatus::Cancelled);
        }
        if self.policy == JitTierPolicy::TemplateOnly {
            return Ok(otter_vm::JitCompileStatus::Unavailable);
        }
        let fid = request.snapshot.code_block.id;
        let artifact_request = request
            .debug
            .artifacts_enabled()
            .then_some(request.artifact_identity)
            .flatten()
            .map(|identity| artifact::ArtifactRequest {
                identity,
                tier: otter_vm::JitDebugTier::Optimizing,
                entry: request
                    .osr_pc
                    .map_or(otter_vm::JitDebugTarget::Entry, |pc| {
                        otter_vm::JitDebugTarget::Osr { pc }
                    }),
            });
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        let compiled = graph::compile_optimized(
            &request.snapshot,
            request.code_object_id,
            &self.transitions,
            &self.code_space,
            request.osr_pc,
            artifact_request,
            request.debug.events_enabled(),
            &request.cancellation,
        );
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        let compiled: Result<artifact::NativeCompileOutput<OptimizedCode>, CompileFailure> = {
            let _ = artifact_request;
            Err(Unsupported::OperandShape("optimizing compiler target is unavailable").into())
        };
        match compiled {
            _ if request.cancellation.is_cancelled() => Ok(otter_vm::JitCompileStatus::Cancelled),
            Ok(output) => Ok(otter_vm::JitCompileStatus::Compiled {
                code: std::sync::Arc::new(output.code),
                required_cells: output.required_cells,
                artifact: output.artifact,
                diagnostics: output.diagnostics,
                ir_node_count: output.ir_node_count,
            }),
            Err(CompileFailure::Cancelled) => Ok(otter_vm::JitCompileStatus::Cancelled),
            Err(CompileFailure::Unsupported(reason)) => {
                Ok(otter_vm::JitCompileStatus::Unsupported {
                    reason: format!("function {fid} not in optimizing subset: {reason:?}"),
                })
            }
        }
    }
}

#[cfg(test)]
mod tier_policy_tests {
    use otter_vm::JitCompilerHook;

    use super::OtterJitCompiler;

    #[test]
    fn compiler_reports_only_the_selected_tiers() {
        assert_eq!(
            OtterJitCompiler::production_tiered().optimizing_tier_enabled(),
            cfg!(any(target_arch = "aarch64", target_arch = "x86_64")),
            "production policy exposes optimizing compilation where the tier \
             generates code"
        );
        assert!(
            !OtterJitCompiler::template_only().optimizing_tier_enabled(),
            "template-only policy must stop promotion before snapshotting"
        );
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod toolchain_tests {
    //! In-workspace proof that the dynasm-rs arm64 toolchain emits and executes
    //! JIT code under this crate's unsafe-lift. These are the §3.2 gate's
    //! toolchain + tagged-codegen checks, running inside the real workspace
    //! build.

    use crate::CompiledCode;
    use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};

    fn assemble<F>(emit: F) -> CompiledCode
    where
        F: FnOnce(&mut dynasmrt::aarch64::Assembler) -> dynasmrt::AssemblyOffset,
    {
        let mut ops = dynasmrt::aarch64::Assembler::new().unwrap();
        let entry = emit(&mut ops);
        CompiledCode::new(&crate::CodeMemory::new(), ops.finalize().unwrap(), entry).unwrap()
    }

    #[test]
    fn emits_and_runs_ret_const() {
        let code = assemble(|ops| {
            let entry = ops.offset();
            dynasm!(ops
                ; .arch aarch64
                ; movz w0, 42
                ; ret
            );
            entry
        });
        // SAFETY: emitted `extern "C" fn() -> i32`; `code` outlives the call.
        let f: extern "C" fn() -> i32 = unsafe { std::mem::transmute(code.entry_ptr()) };
        assert_eq!(f(), 42, "arm64 JIT toolchain must execute on this host");
    }

    #[test]
    fn emits_and_runs_tagged_fib() {
        // Tagged fib over the boxed value encoding: an int32 carries NUMBER_TAG
        // (0xfffe in the top 16 bits) with the payload in the low 32. int32
        // guard + checked arith + rebox; self-recursive.
        let code = assemble(|ops| {
            let entry = ops.offset();
            dynasm!(ops
                ; .arch aarch64
                ; ->fibt:
                ; lsr x9, x0, #48
                ; movz x10, #0xfffe
                ; cmp x9, x10
                ; b.ne >slow
                ; cmp w0, #2
                ; b.lt >done
                ; stp x29, x30, [sp, #-48]!
                ; stp x19, x20, [sp, #16]
                ; stp x21, x22, [sp, #32]
                ; movz x21, #0xfffe, lsl #48
                ; mov w19, w0
                ; sub w0, w19, #1
                ; orr x0, x0, x21
                ; bl ->fibt
                ; mov w20, w0
                ; sub w0, w19, #2
                ; orr x0, x0, x21
                ; bl ->fibt
                ; add w0, w0, w20
                ; orr x0, x0, x21
                ; ldp x21, x22, [sp, #32]
                ; ldp x19, x20, [sp, #16]
                ; ldp x29, x30, [sp], #48
                ; ret
                ; done:
                ; ret
                ; slow:
                ; brk #1
            );
            entry
        });
        let box_i32 = |v: i32| -> u64 { (0xfffeu64 << 48) | (v as u32 as u64) };
        let unbox = |v: u64| -> i32 { v as u32 as i32 };
        // SAFETY: emitted `extern "C" fn(u64) -> u64`; `code` outlives the call.
        let f: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.entry_ptr()) };
        assert_eq!(unbox(f(box_i32(10))), 55, "tagged fib(10) == 55");
        assert_eq!(unbox(f(box_i32(20))), 6765, "tagged fib(20) == 6765");
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod x86_64_toolchain_tests {
    //! Executed proof that the dynasm-rs x86-64 toolchain and the host's W^X
    //! mapping policy support Otter's tagged-value calling convention.

    use crate::CompiledCode;
    use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};

    fn assemble<F>(emit: F) -> CompiledCode
    where
        F: FnOnce(&mut dynasmrt::x64::Assembler) -> dynasmrt::AssemblyOffset,
    {
        let mut ops = dynasmrt::x64::Assembler::new().unwrap();
        let entry = emit(&mut ops);
        CompiledCode::new(&crate::CodeMemory::new(), ops.finalize().unwrap(), entry).unwrap()
    }

    #[test]
    fn emits_and_runs_ret_const() {
        let code = assemble(|ops| {
            let entry = ops.offset();
            dynasm!(ops
                ; .arch x64
                ; mov eax, 42
                ; ret
            );
            entry
        });
        // SAFETY: emitted `extern "C" fn() -> i32`; `code` outlives the call.
        let f: extern "C" fn() -> i32 = unsafe { std::mem::transmute(code.entry_ptr()) };
        assert_eq!(f(), 42, "x86-64 JIT toolchain must execute on this host");
    }

    #[test]
    fn emits_and_runs_tagged_fib() {
        let code = assemble(|ops| {
            let entry = ops.offset();
            dynasm!(ops
                ; .arch x64
                ; ->fibt:
                ; mov rax, rdi
                ; shr rax, 48
                ; mov rcx, 0xfffe
                ; cmp rax, rcx
                ; jne >slow
                ; cmp edi, 2
                ; jl >done
                ; push rbx
                ; push r12
                ; push r13
                ; mov r12, QWORD (0xfffe_u64 << 48) as i64
                ; mov ebx, edi
                ; lea edi, [rbx - 1]
                ; or rdi, r12
                ; call ->fibt
                ; mov r13d, eax
                ; lea edi, [rbx - 2]
                ; or rdi, r12
                ; call ->fibt
                ; add eax, r13d
                ; or rax, r12
                ; pop r13
                ; pop r12
                ; pop rbx
                ; ret
                ; done:
                ; mov rax, rdi
                ; ret
                ; slow:
                ; int3
            );
            entry
        });
        let box_i32 = |value: i32| -> u64 { (0xfffe_u64 << 48) | u64::from(value as u32) };
        let unbox = |value: u64| -> i32 { value as u32 as i32 };
        // SAFETY: emitted `extern "C" fn(u64) -> u64`; `code` outlives the call.
        let f: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.entry_ptr()) };
        assert_eq!(unbox(f(box_i32(10))), 55, "tagged fib(10) == 55");
        assert_eq!(unbox(f(box_i32(20))), 6765, "tagged fib(20) == 6765");
    }
}
