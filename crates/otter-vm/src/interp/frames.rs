//! Cold activation state, completion and native frame publication.
//!
//! # Contents
//! - Cold-record ownership and suspension inputs. Returns, throws and tail
//!   replacements consume completion state in one pool access.
//! - Return and constructor semantics for the current published frame.
//! - Heap-owned publication, tracing and safepoint access for the native caller chain.
//!
//! # Invariants
//! The trampoline owns active frames and initialized tagged windows. Logical
//! completion keeps the physical frame published until assembly releases its
//! extent. Cold records transfer once on suspension and release once on
//! completion. Suspended JS callers resolve their child/request return anchor;
//! active collecting helpers retain explicit publication of their own root map.
//!
//! # See also
//! - [`crate::activation_stack`] for the non-owning activation view.
//! - [`crate::native_abi::call_trampoline`] for active storage.
//! - [`crate::gc_trace::HeapRoots`] owns the publication state.
//! - [`crate::frame_state::ParkedFrameState`] for suspended storage.

#![allow(unused_imports)]
use crate::frame_state::SuspensionOwner;
use crate::native_abi::CommittedValueError;
use crate::*;

/// Publication lives in the heap. The trampoline owns the context and
/// machine stack. Both are stationary until the synchronous turn restores
/// its enclosing context. Rust-only frames use the detached head.
#[derive(Default)]
pub(crate) struct NativeFrames {
    context: Option<std::ptr::NonNull<native_abi::JitCtx>>,
    detached: *mut native_abi::Frame,
}

impl NativeFrames {
    #[inline]
    fn innermost(&self) -> *mut native_abi::Frame {
        match self.context {
            // SAFETY: a live entry retains its frame cell until the matching leave.
            Some(context) => unsafe { (*context.as_ptr()).native_frame },
            None => self.detached,
        }
    }

    /// Walk outward once. The previous frame is the child carrying the
    /// current frame's return anchor, except for a pending transfer.
    fn chain(&self) -> impl Iterator<Item = (*mut native_abi::Frame, *mut native_abi::Frame)> + '_ {
        let mut frame = self.innermost();
        let mut child = std::ptr::null_mut();
        std::iter::from_fn(move || {
            if frame.is_null() {
                return None;
            }
            let pair = (frame, child);
            child = frame;
            // SAFETY: each link remains live until innermost-first unpublication.
            frame = unsafe { (*frame).caller_frame() };
            Some(pair)
        })
    }

    /// Copy only scalar coordinates. Never retain a mailbox borrow while
    /// the collector rewrites the request's tagged fields.
    #[inline]
    fn pending_anchor(&self) -> Option<(u64, u64)> {
        let context = self.context?;
        // SAFETY: the caller owns the live context during this stopped walk.
        let pending = unsafe { &(*context.as_ptr()).pending_call };
        (pending.caller_return_pc != 0).then_some((pending.caller, pending.caller_return_pc))
    }

    fn return_pc(
        frame: &native_abi::Frame,
        child: *const native_abi::Frame,
        pending: Option<(u64, u64)>,
    ) -> u64 {
        if frame.code_object_id == 0 {
            return 0;
        }
        let address = std::ptr::from_ref(frame).addr() as u64;
        if let Some((caller, pc)) = pending
            && caller == address
            && pc > native_abi::NO_CALLER_RETURN_PC
        {
            return pc;
        }
        // SAFETY: a published child stays anchored at its live machine frame.
        let Some(child) = (unsafe { child.as_ref() }) else {
            return 0;
        };
        debug_assert_eq!(child.caller, address, "child must link to its caller");
        unsafe { child.return_pc_into_caller() }
    }

    /// Look up all spill maps from one borrow of the retained generation
    /// table. Validate a pending caller and forward its request during the
    /// same walk as the physical frames.
    pub(crate) fn trace(
        &self,
        installed: &crate::jit_registry::InstalledRoots,
        visitor: &mut otter_gc::RootTrace<'_>,
    ) {
        if self.context.is_none() && self.detached.is_null() {
            return;
        }
        let mut pending = self.pending_anchor();
        installed.with_safepoints(|table| {
            for (native, child) in self.chain() {
                let anchor = if pending.is_some_and(|(caller, _)| caller == native as u64) {
                    let context = self.context.expect("published pending context");
                    // SAFETY: the stopped native extent retains initialized
                    // request fields and spans until child publication.
                    unsafe { (*context.as_ptr()).pending_call.trace_return_roots(visitor) };
                    pending.take()
                } else {
                    None
                };
                // SAFETY: the published chain retains each valid window and
                // frame for the entire paused walk.
                let frame = unsafe { crate::ActiveFrameRef::from_ptr(native) }
                    .expect("published native frame must remain valid");
                frame.trace_windows(visitor);
                let physical = frame.physical();
                physical.trace_fields(visitor);
                let anchor = Self::return_pc(physical, child, anchor);
                let Some(safepoint) = table
                    .anchored_safepoint(physical, anchor)
                    .expect("published native root anchor must resolve exactly")
                else {
                    continue;
                };
                if safepoint.spill_roots.is_empty() {
                    continue;
                }
                assert_ne!(
                    physical.machine_roots, 0,
                    "canonical spill area must be published"
                );
                for slot in safepoint.spill_roots.iter() {
                    let home =
                        (physical.machine_roots as *mut Value).wrapping_add(usize::from(slot));
                    // SAFETY: the exact recipe names an initialized tagged home.
                    let cell = unsafe { &*home.cast::<std::cell::Cell<Value>>() };
                    crate::gc_trace::trace_value_cell(cell, visitor);
                }
            }
        });
        assert!(
            pending.is_none(),
            "active pending caller must remain published"
        );
    }
}

impl Interpreter {
    /// Borrow the cold record attached to `frame`, if any.
    #[inline]
    #[must_use]
    pub(crate) fn frame_cold(
        &self,
        frame: &Frame,
    ) -> Option<std::cell::Ref<'_, cold_frame::ColdFrame>> {
        frame.cold.map(|idx| self.cold_frames().get(idx))
    }

    /// Mutable borrow of the cold record attached to `frame`, if any.
    #[inline]
    #[must_use]
    pub(crate) fn frame_cold_mut(
        &mut self,
        frame: &mut Frame,
    ) -> Option<&mut cold_frame::ColdFrame> {
        frame.cold.map(|idx| self.cold_frames_mut().get_mut(idx))
    }

    /// Read ownership once and end the pool borrow before a safepoint.
    pub(crate) fn frame_suspension(&self, frame: &Frame) -> Option<SuspensionOwner> {
        self.frame_cold(frame).and_then(|cold| cold.suspension)
    }

    /// Async and generator frames use suspension-specific dispatch and are not
    /// eligible for ordinary synchronous JIT entry.
    #[inline]
    #[must_use]
    pub(crate) fn frame_has_suspension_owner(&self, frame: &Frame) -> bool {
        self.frame_suspension(frame).is_some()
    }

    /// All freshly entered async functions, including script and module
    /// entries, create their result here. Restores bypass this path.
    pub(crate) fn begin_suspendable_activation(
        &mut self,
        activation: &mut crate::activation_stack::DispatchFrame<'_>,
        function: &crate::CodeBlock,
    ) -> Result<(), VmError> {
        debug_assert!(function.is_generator || function.is_async);
        debug_assert!(!self.frame_has_suspension_owner(activation.frame()));
        let owner = if function.is_generator {
            SuspensionOwner::Generator(crate::generator::JsGenerator::new_for_running_activation(
                &mut self.gc_heap,
                function.is_async_generator,
            )?)
        } else {
            SuspensionOwner::Async(JsPromiseHandle::pending(&mut self.gc_heap)?)
        };
        self.frame_ensure_cold(activation.frame_mut()).suspension = Some(owner);
        Ok(())
    }

    /// Read `fn.prototype` for a generator whose prologue just parked, through
    /// the invoked closure instance, and return the generator.
    pub(crate) fn resolve_started_generator(
        &mut self,
        stack: &mut ActivationStack,
        context: &crate::ExecutionContext,
        generator: crate::generator::JsGenerator,
        callee: Value,
        function_id: u32,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let root = vm.scoped_value(scope, Value::generator(generator));
            let owner = vm
                .entry_owner(Some(context), function_id)
                .map_err(CommittedValueError::Fatal)?;
            let closure = callee.as_closure(&vm.gc_heap);
            let (proto, _) = vm
                .materialized_function_prototype(stack, &owner, closure, function_id)
                .map_err(CommittedValueError::JavaScript)?;
            let generator = vm
                .escape_scoped(root)
                .as_generator()
                .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
            generator.set_prototype_override(
                &mut vm.gc_heap,
                proto.as_object().is_some().then_some(proto),
            );
            Ok(vm.escape_scoped(root))
        })
    }

    /// Await and yield resume after the instruction. Complete the logical
    /// activation once and copy while its physical windows are still rooted.
    /// The caller must immediately publish both parts to the continuation.
    pub(crate) fn suspend_activation(
        &mut self,
        active: &mut crate::activation_stack::DispatchFrame<'_>,
    ) -> Result<
        (
            crate::frame_state::ParkedFrameState,
            Option<Box<cold_frame::ColdFrame>>,
        ),
        VmError,
    > {
        active.frame_mut().advance_pc()?;
        let frame = active.complete();
        let cold = self.frame_detach_cold(frame);
        Ok((self.park_active_frame(frame), cold))
    }

    /// Copy a cold-detached activation while its native extent remains published.
    pub(crate) fn park_active_frame(
        &mut self,
        frame: &Frame,
    ) -> crate::frame_state::ParkedFrameState {
        assert!(
            frame.cold.is_none(),
            "detach cold ownership before suspension"
        );
        crate::frame_state::ParkedFrameState::copy_from_active(frame)
    }

    pub(crate) fn prepared_attach_cold(
        &mut self,
        call: &mut crate::PreparedCall,
        cold: cold_frame::ColdFrame,
    ) {
        assert!(call.cold.is_none());
        call.cold = Some(self.cold_frames_mut().attach(cold));
    }

    #[inline]
    pub(crate) fn native_frames(&self) -> &NativeFrames {
        &crate::gc_trace::HeapRoots::of(&self.gc_heap).native_frames
    }

    #[inline]
    fn native_frames_mut(&mut self) -> &mut NativeFrames {
        &mut self
            .gc_heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>()
            .native_frames
    }

    #[inline]
    pub(crate) fn jit_context(&self) -> Option<std::ptr::NonNull<native_abi::JitCtx>> {
        self.native_frames().context
    }

    /// Publish the stationary context of this synchronous entry, or restore
    /// the enclosing one while both contexts are still live.
    #[inline]
    pub(crate) fn replace_jit_context(
        &mut self,
        context: Option<std::ptr::NonNull<native_abi::JitCtx>>,
    ) -> Option<std::ptr::NonNull<native_abi::JitCtx>> {
        std::mem::replace(&mut self.native_frames_mut().context, context)
    }

    /// Innermost published native frame, or null when none is published.
    #[inline]
    #[must_use]
    pub fn jit_innermost_native_frame(&self) -> *mut crate::native_abi::Frame {
        self.native_frames().innermost()
    }

    pub(super) fn set_jit_innermost_native_frame(&mut self, frame: *mut crate::native_abi::Frame) {
        let frames = self.native_frames_mut();
        match frames.context {
            // SAFETY: the active context retains this cell until unpublication.
            Some(context) => unsafe { (*context.as_ptr()).native_frame = frame },
            None => frames.detached = frame,
        }
    }

    /// Whether any native frame is published.
    #[inline]
    #[must_use]
    pub(crate) fn jit_has_native_frames(&self) -> bool {
        !self.jit_innermost_native_frame().is_null()
    }

    /// At a VM boundary every generated extent that can reenter has
    /// published its physical function. Pin all generations of that function:
    /// a deopt clears the logical code id and OSR can replace it again while
    /// the original machine return address is still live. A pending classified
    /// target is published before receiver preparation can reenter.
    pub(super) fn active_jit_functions(&self) -> smallvec::SmallVec<[u32; 16]> {
        self.jit_native_frames()
            .map(|frame| {
                // SAFETY: the mutator is stopped in this walk, and the frame
                // retains its physical function identity until unpublication.
                unsafe { (*frame).header.function_id }
            })
            .collect()
    }

    /// Release invalid generations after their final physical activation.
    pub(crate) fn retire_unreferenced_jit_code(&mut self) -> usize {
        if !self.jit_code_registry.has_invalid_generations() {
            return 0;
        }
        let active = self.active_jit_functions();
        self.jit_code_registry.retire_unreferenced(&active)
    }

    /// Published native frames from the innermost outward.
    pub(crate) fn jit_native_frames(
        &self,
    ) -> impl Iterator<Item = *mut crate::native_abi::Frame> + '_ {
        self.native_frames().chain().map(|(frame, _)| frame)
    }

    /// [`Self::jit_native_frames`], each paired with its published child: the
    /// record visited just before it, whose caller link names it (null for
    /// the innermost record).
    pub(crate) fn jit_native_frames_with_children(
        &self,
    ) -> impl Iterator<Item = (*mut crate::native_abi::Frame, *mut crate::native_abi::Frame)> + '_
    {
        self.native_frames().chain()
    }

    /// Link `frame` as the innermost published native frame.
    ///
    /// # Safety
    /// `frame` and its explicit register window must remain live,
    /// initialized, stable, and exclusively owned by the active mutator until
    /// the matching [`Self::jit_pop_native_frame`].
    pub unsafe fn jit_push_native_frame(
        &mut self,
        frame: &mut crate::native_abi::Frame,
    ) -> Result<(), VmError> {
        // SAFETY: forwarded from this function's publication contract. The
        // checked view centralizes null/alignment/window validation before the
        // frame becomes visible to GC.
        unsafe { crate::ActiveFrameMut::from_ptr(frame) }.map_err(|_| VmError::InvalidOperand)?;
        self.link_native_frame(frame)
    }

    fn link_native_frame(&mut self, frame: &mut crate::native_abi::Frame) -> Result<(), VmError> {
        let caller = self.jit_innermost_native_frame();
        // SAFETY: the innermost published record and its chain are live.
        let caller_depth = unsafe { crate::native_abi::Frame::logical_depth(caller) };
        let depth = caller_depth.saturating_add(1);
        if depth > self.max_stack_depth {
            return Err(VmError::StackOverflow {
                limit: self.max_stack_depth,
            });
        }
        frame.caller = caller as u64;
        frame.depth.set(depth);
        self.set_jit_innermost_native_frame(std::ptr::from_mut(frame));
        Ok(())
    }

    /// Unpublish the innermost native frame.
    #[inline]
    pub fn jit_pop_native_frame(&mut self) {
        let frame = self.jit_innermost_native_frame();
        debug_assert!(!frame.is_null());
        // SAFETY: the innermost published record is live until this unlink.
        let caller = unsafe { (*frame).caller_frame() };
        self.set_jit_innermost_native_frame(caller);
    }

    /// Generated-frame depth bound for a compiled entry starting while
    /// `interpreter_frames` interpreter frames are live: a generated call may
    /// link its frame only while its caller's depth is below this value, so
    /// interpreter plus generated frames never exceed the JS depth budget.
    #[must_use]
    pub fn jit_generated_depth_limit(&self, interpreter_frames: usize) -> u32 {
        self.max_stack_depth
            .saturating_sub(u32::try_from(interpreter_frames).unwrap_or(u32::MAX))
    }

    /// Source/root recipe of this exact published frame. Physical children
    /// (including Host frames) carry their suspended caller's genuine return.
    /// The one pending request covers the interval before child publication.
    /// A nonzero anchor which does not resolve is an error, never a PC fallback.
    /// `anchor` is the frame's [`Self::jit_frame_return_pc`].
    pub(crate) fn jit_anchored_safepoint(
        &self,
        frame: &crate::native_abi::Frame,
        anchor: u64,
    ) -> Result<Option<std::cell::Ref<'_, crate::native_abi::SafepointRecord>>, VmError> {
        self.jit_code_registry.anchored_safepoint(frame, anchor)
    }

    /// Derive the one suspended edge from the current synchronous owners.
    /// Active helpers have no child/request return anchor of their own.
    pub(crate) fn jit_frame_return_pc(&self, frame: &crate::native_abi::Frame) -> u64 {
        // An interpreter-owned record has no generated return site.
        if frame.code_object_id == 0 {
            return 0;
        }
        let frames = self.native_frames();
        let child = frames
            .chain()
            .find_map(|(current, child)| std::ptr::eq(current, frame).then_some(child))
            .unwrap_or(std::ptr::null_mut());
        NativeFrames::return_pc(frame, child, frames.pending_anchor())
    }

    /// [`Self::jit_frame_return_pc`] of `frame` whose published child (null
    /// when it has none) is already known, as a walk outward knows it.
    pub(crate) fn jit_child_return_pc(
        &self,
        frame: &crate::native_abi::Frame,
        child: *const crate::native_abi::Frame,
    ) -> u64 {
        NativeFrames::return_pc(frame, child, self.native_frames().pending_anchor())
    }

    /// An active Template helper publishes its current header PC, even if an
    /// earlier cold JS stage left a source-bearing window record in call_site.
    /// Graph helpers publish their own exact source/inline map. Suspended calls
    /// always use the actual return association (`anchor`, from
    /// [`Self::jit_frame_return_pc`]); they never use the header PC.
    pub(crate) fn jit_frame_source_pc(
        &self,
        frame: &crate::native_abi::Frame,
        anchor: u64,
        record: Option<&crate::native_abi::SafepointRecord>,
    ) -> u32 {
        if (anchor != 0 || frame.header.kind == native_abi::NativeFrameKind::Optimizing)
            && let Some(pc) = record
                .map(|record| record.call_pc)
                .filter(|pc| *pc != native_abi::NO_CALL_PC)
        {
            return pc;
        }
        frame.header.pc
    }

    /// The root census uses the same publication and frame map as collection.
    pub(crate) fn trace_native_jit_activations(&self, visitor: &mut otter_gc::RootTrace<'_>) {
        let roots = crate::gc_trace::HeapRoots::of(&self.gc_heap);
        if let Some(compiler) = &roots.compiler {
            roots.native_frames.trace(&compiler.installed, visitor);
        }
    }

    /// Opaque heap pointer for native leaf runtime stubs.
    ///
    /// Compiled code may pass this to `LeafNoAlloc` ABI entries only. Those
    /// entries must not allocate, trigger GC, or retain the pointer.
    pub fn jit_gc_heap_ptr(&self) -> *const std::ffi::c_void {
        std::ptr::addr_of!(self.gc_heap).cast::<std::ffi::c_void>()
    }

    /// The safepoint-free nursery window generated code allocates from.
    pub fn jit_allocation_window(&mut self) -> otter_gc::MachineAllocationWindow {
        self.gc_heap.machine_allocation_window()
    }

    /// Stable address of the aggregate JIT counter record for generated code.
    pub fn jit_runtime_stats_mut_ptr(&mut self) -> *mut crate::JitRuntimeStats {
        std::ptr::addr_of_mut!(self.jit_runtime_stats)
    }

    /// Collector cycle counts used to classify a rooted receiver fallback.
    pub fn jit_gc_cycle_counts(&self) -> (u64, u64) {
        self.gc_heap.gc_cycle_counts()
    }

    /// Address of the collector's incremental-marking flag byte, read by the
    /// inline write barrier compiled code emits for a pointer store.
    #[must_use]
    pub fn jit_marking_flag_ptr(&self) -> *const u8 {
        self.gc_heap.marking_flag_addr()
    }

    /// Acquire (or lazily create) this frame's cold side record and
    /// then return a mutable borrow.
    #[inline]
    pub(crate) fn frame_ensure_cold(&mut self, frame: &mut Frame) -> &mut cold_frame::ColdFrame {
        let idx = match frame.cold {
            Some(idx) => idx,
            None => {
                let idx = self.cold_frames_mut().acquire();
                frame.cold = Some(idx);
                idx
            }
        };
        self.cold_frames_mut().get_mut(idx)
    }

    /// Release `frame`'s cold record back to the pool if it holds one.
    /// Called when a frame is popped off the dispatcher stack.
    #[inline]
    pub(crate) fn frame_release_cold(&mut self, frame: &mut Frame) {
        if let Some(idx) = frame.cold.take() {
            self.cold_frames_mut().release(idx);
        }
    }

    /// Detach `frame`'s cold record out of the pool, returning it as
    /// an owned [`Box`] so the caller can store it alongside the
    /// parked frame (async await, generator yield). Returns `None`
    /// when the frame had no cold state.
    #[inline]
    pub(crate) fn frame_detach_cold(
        &mut self,
        frame: &mut Frame,
    ) -> Option<Box<cold_frame::ColdFrame>> {
        let idx = frame.cold.take()?;
        Some(Box::new(self.cold_frames_mut().detach(idx)))
    }

    #[inline]
    pub(crate) fn cold_frames_mut(&mut self) -> &mut cold_frame::ColdFramePool {
        &mut self
            .gc_heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>()
            .cold_frames
    }

    /// Borrow the heap-owned cold-frame pool.
    #[inline]
    #[must_use]
    pub(crate) fn cold_frames(&self) -> &cold_frame::ColdFramePool {
        &crate::gc_trace::HeapRoots::of(&self.gc_heap).cold_frames
    }
}

impl Interpreter {
    /// Consume the completed activation's cold state once. This never
    /// enters the guest or collects. Parked frames keep their record instead.
    pub(crate) fn finish_frame(&mut self, frame: &mut Frame) -> Option<SuspensionOwner> {
        let idx = frame.cold.take()?;
        let cold = self.cold_frames_mut().detach(idx);
        if let Some(token) = cold.tier_retraining {
            self.complete_interpreted_retraining_activation(frame.function_id, token);
        }
        cold.suspension
    }

    /// The interpreter owns one activation. Its caller receives the returned
    /// value or, for an async function, the activation's result promise.
    pub(super) fn complete_activation(
        &mut self,
        activation: &mut crate::activation_stack::DispatchFrame<'_>,
        value: Value,
        derived_this: Option<Value>,
    ) -> Result<Value, VmError> {
        let popped = activation.complete();
        // An ordinary call owns no cold record and no construction state: its
        // completion is the returned value itself.
        if popped.cold.is_none()
            && !popped
                .header
                .flags
                .contains(crate::native_abi::NativeFrameFlags::CONSTRUCT)
            && !popped.is_derived_constructor()
        {
            return Ok(value);
        }
        let suspension = self.finish_frame(popped);
        let construct_target = popped.is_construct().then_some(popped.this_value());
        let is_derived_ctor = popped.is_derived_constructor();
        // A derived constructor's `this`: the frame-held binding, or the
        // `DerivedThis` context slot `ReturnDerived` read.
        let derived_this = derived_this.unwrap_or(popped.this_value());
        let resolved = if is_derived_ctor {
            // §10.2.2 derived-constructor return semantics. An object
            // return overrides the bound `this`; `undefined` yields
            // the `super(...)`-bound `this` (ReferenceError if
            // `super` never ran); any other primitive is a TypeError.
            if value.is_object_type() {
                value
            } else if value.is_undefined() {
                if derived_this.is_hole() {
                    return Err(
                        self.err_this_uninit(crate::context_ops::DERIVED_THIS_UNINITIALIZED.into())
                    );
                }
                derived_this
            } else {
                return Err(self.err_type(
                    ("derived constructors may only return an object or undefined".to_string())
                        .into(),
                ));
            }
        } else {
            match construct_target {
                Some(_) if value.is_object_type() => value,
                Some(target) => target,
                None => value,
            }
        };
        if let Some(SuspensionOwner::Async(promise)) = suspension {
            return self.with_handle_scope(|vm, scope| {
                let result = vm.scoped_value(scope, Value::promise(promise));
                crate::promise_dispatch::resolve_promise(
                    vm,
                    &mut ActivationStack::new(),
                    promise,
                    resolved,
                    None,
                )?;
                Ok(vm.escape_scoped(result))
            });
        }
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parked_values_are_owned_and_resume_as_entry_inputs() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let function = otter_bytecode::Function {
            locals: 3,
            ..Default::default()
        };
        let mut frame = interp.test_frame_for_function(&function).unwrap();
        frame.registers.copy_from_slice(&[
            Value::number_i32(7),
            Value::number_i32(11),
            Value::number_i32(13),
        ]);
        let completed = crate::native_abi::NativeFrameFlags::COMPLETED;
        frame.header.flags = frame.header.flags.with(completed);
        let parked = interp.park_active_frame(&frame);
        assert!(frame.header.flags.contains(completed));
        assert!(!parked.header.flags.contains(completed));
        frame.registers.copy_from_slice(&[Value::UNDEFINED; 3]);
        assert_eq!(parked.debug_register(1), Some(Value::number_i32(11)));
        let resumed = parked.into_prepared();
        assert_eq!(resumed.initial_registers[2], Value::number_i32(13));
        assert_eq!(resumed.packet().initial_register_count, 3);
        assert!(matches!(
            resumed.resume,
            crate::prepared_call::ResumeInput::Restored
        ));
    }

    #[test]
    fn completion_preserves_the_published_caller() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let function = otter_bytecode::Function {
            locals: 2,
            ..Default::default()
        };
        let parent = interp.test_frame_for_function(&function).unwrap();
        let child = interp.test_frame_for_function(&function).unwrap();
        let mut stack = crate::test_support::FrameChainFixture::new();
        stack.push(parent);
        stack.push(child);
        let result = interp
            .complete_activation(
                &mut crate::activation_stack::DispatchFrame::current(&mut stack).unwrap(),
                Value::number_i32(42),
                None,
            )
            .unwrap();
        assert_eq!(result, Value::number_i32(42));
        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].registers.len(), 2);
    }
}
