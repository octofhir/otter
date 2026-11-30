//! Cold activation state, completion and native frame publication.
//!
//! # Contents
//! - Cold-record ownership and suspension inputs.
//! - Return, throw and finally handling bounded by an activation floor.
//! - Publication, tracing and safepoint access for the native caller chain.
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
//! - [`crate::frame_state::ParkedFrameState`] for suspended storage.

#![allow(unused_imports)]
use crate::native_abi::CommittedValueError;
use crate::*;

impl Interpreter {
    /// Borrow the cold record attached to `frame`, if any.
    #[inline]
    #[must_use]
    pub(crate) fn frame_cold(&self, frame: &Frame) -> Option<&cold_frame::ColdFrame> {
        frame.cold.map(|idx| self.cold_frames.get(idx))
    }

    /// Mutable borrow of the cold record attached to `frame`, if any.
    #[inline]
    #[must_use]
    pub(crate) fn frame_cold_mut(
        &mut self,
        frame: &mut Frame,
    ) -> Option<&mut cold_frame::ColdFrame> {
        frame.cold.map(|idx| self.cold_frames.get_mut(idx))
    }

    /// Whether this frame owns the result promise of a regular async call.
    #[inline]
    #[must_use]
    pub(crate) fn frame_has_async_state(&self, frame: &Frame) -> bool {
        self.frame_cold(frame)
            .is_some_and(|cold| cold.async_state.is_some())
    }

    /// Attach regular async-call ownership to a frame. Async frames are cold by
    /// definition; ordinary synchronous frames never allocate a side record.
    #[inline]
    pub(crate) fn frame_set_async_state(
        &mut self,
        frame: &mut Frame,
        state: crate::frame_state::AsyncFrameState,
    ) {
        self.frame_ensure_cold(frame).async_state = Some(state);
    }

    /// Remove and return a regular async call's result-promise ownership.
    #[inline]
    pub(crate) fn frame_take_async_state(
        &mut self,
        frame: &mut Frame,
    ) -> Option<crate::frame_state::AsyncFrameState> {
        self.frame_cold_mut(frame)?.async_state.take()
    }

    /// Generator object owning this active body, if this is a generator frame.
    #[inline]
    #[must_use]
    pub(crate) fn frame_generator_owner(
        &self,
        frame: &Frame,
    ) -> Option<crate::generator::JsGenerator> {
        self.frame_cold(frame).and_then(|cold| cold.generator_owner)
    }

    /// Async and generator frames use suspension-specific dispatch and are not
    /// eligible for ordinary synchronous JIT entry.
    #[inline]
    #[must_use]
    pub(crate) fn frame_has_suspension_owner(&self, frame: &Frame) -> bool {
        self.frame_cold(frame)
            .is_some_and(|cold| cold.async_state.is_some() || cold.generator_owner.is_some())
    }

    /// Start the suspension owner of a freshly entered async or generator
    /// activation, on its already published frame: an async function's
    /// result promise, or a generator object that `GeneratorStart` parks the
    /// activation into. Resumed and VM-prepared activations already carry
    /// their owner and are left unchanged.
    pub(crate) fn begin_suspendable_activation(
        &mut self,
        stack: &mut ActivationStack,
        frame: *mut Frame,
        context: &crate::ExecutionContext,
        function: &crate::CodeBlock,
    ) -> Result<(), VmError> {
        // An ordinary function owns no suspension: one test of the entered
        // CodeBlock decides the common call.
        if !function.is_generator && !function.is_async {
            return Ok(());
        }
        // SAFETY: the trampoline published `frame` for this whole entry.
        let record = unsafe { &*frame };
        if record.header.pc != 0
            || record.header.kind != crate::native_abi::NativeFrameKind::Interpreter
            || self.frame_has_suspension_owner(record)
        {
            return Ok(());
        }
        if function.is_generator {
            let generator = crate::generator::JsGenerator::new_for_running_activation(
                &mut self.gc_heap,
                function.is_async_generator,
            )?;
            // SAFETY: as above; no other borrow of the record is live.
            self.frame_ensure_cold(unsafe { &mut *frame })
                .generator_owner = Some(generator);
        } else {
            let result_promise =
                crate::promise_dispatch::PromiseBuilder::with_context(Some(context.clone()))
                    .pending_stack_rooted(self, stack, &mut [], &mut [])?;
            // SAFETY: as above; the record keeps its address across allocation.
            self.frame_set_async_state(
                unsafe { &mut *frame },
                crate::frame_state::AsyncFrameState { result_promise },
            );
        }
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
        let generator_anchor = self.push_iteration_anchor(Value::generator(generator)) - 1;
        let callee_anchor = self.push_iteration_anchor(callee) - 1;
        let result = (|| -> Result<Value, CommittedValueError> {
            let owner = self
                .owner_of(context, function_id)
                .map_err(CommittedValueError::Fatal)?;
            let closure = self
                .iteration_anchor(callee_anchor)
                .as_closure(&self.gc_heap);
            let proto =
                self.function_property_get(stack, &owner, closure, function_id, "prototype")?;
            let generator = self
                .iteration_anchor(generator_anchor)
                .as_generator()
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            generator.set_prototype_override(
                &mut self.gc_heap,
                proto.as_object().is_some().then_some(proto),
            );
            Ok(self.iteration_anchor(generator_anchor))
        })();
        self.pop_iteration_anchors_to(generator_anchor);
        result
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

    /// Restore owned suspension inputs without allocating an active frame.
    pub(crate) fn resume_parked_frame(
        &mut self,
        parked: crate::frame_state::ParkedFrameState,
    ) -> Result<crate::PreparedCall, VmError> {
        Ok(parked.into_prepared())
    }

    pub(crate) fn prepared_set_async_state(
        &mut self,
        call: &mut crate::PreparedCall,
        state: crate::frame_state::AsyncFrameState,
    ) {
        let index = *call.cold.get_or_insert_with(|| self.cold_frames.acquire());
        self.cold_frames.get_mut(index).async_state = Some(state);
    }

    pub(crate) fn prepared_attach_cold(
        &mut self,
        call: &mut crate::PreparedCall,
        cold: cold_frame::ColdFrame,
    ) {
        assert!(call.cold.is_none());
        call.cold = Some(self.cold_frames.attach(cold));
    }

    /// Innermost published native frame, or null when none is published.
    #[inline]
    #[must_use]
    pub fn jit_innermost_native_frame(&self) -> *mut crate::native_abi::Frame {
        let bits = match self.jit_context {
            // SAFETY: the live compiled entry keeps its frame cell valid until
            // `jit_leave_native_frames` restores the enclosing cell.
            Some(context) => unsafe { (*context.as_ptr()).native_frame as u64 },
            None => self.jit_detached_frame,
        };
        bits as *mut crate::native_abi::Frame
    }

    fn set_jit_innermost_native_frame(&mut self, frame: *mut crate::native_abi::Frame) {
        match self.jit_context {
            // SAFETY: see `jit_innermost_native_frame`.
            Some(context) => unsafe { (*context.as_ptr()).native_frame = frame },
            None => self.jit_detached_frame = frame as u64,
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
    pub(crate) fn retire_unreferenced_jit_code(&mut self) -> usize {
        if !self.jit_code_registry.has_invalid_generations() {
            return 0;
        }
        let active: smallvec::SmallVec<[u32; 16]> = self
            .jit_native_frames()
            .map(|frame| {
                // SAFETY: the mutator is stopped in this walk, and the frame
                // retains its physical function identity until unpublication.
                unsafe { (*frame).header.function_id }
            })
            .collect();
        self.jit_code_registry.retire_unreferenced(&active)
    }

    /// Published native frames from the innermost outward.
    pub(crate) fn jit_native_frames(
        &self,
    ) -> impl Iterator<Item = *mut crate::native_abi::Frame> + '_ {
        let mut frame = self.jit_innermost_native_frame();
        std::iter::from_fn(move || {
            if frame.is_null() {
                return None;
            }
            let current = frame;
            // SAFETY: every published record stays live and linked to its
            // caller until it is unpublished, innermost first.
            frame = unsafe { (*current).caller_frame() };
            Some(current)
        })
    }

    /// [`Self::jit_native_frames`], each paired with its published child: the
    /// record visited just before it, whose caller link names it (null for
    /// the innermost record).
    pub(crate) fn jit_native_frames_with_children(
        &self,
    ) -> impl Iterator<Item = (*mut crate::native_abi::Frame, *mut crate::native_abi::Frame)> + '_
    {
        let mut child = std::ptr::null_mut();
        self.jit_native_frames().map(move |frame| {
            let pair = (frame, child);
            child = frame;
            pair
        })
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
        frame.depth = depth;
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

    /// Begin a compiled entry whose innermost-frame cell is `cell`.
    ///
    /// The cell holds the entry's own frame, which links to the enclosing
    /// innermost frame; generated linkage then keeps the cell current. Returns
    /// the enclosing entry's cell for [`Self::jit_leave_native_frames`].
    ///
    /// # Safety
    /// `context` must retain a valid unpublished entry frame and stay live,
    /// with that frame, until the matching leave.
    pub unsafe fn jit_enter_native_frames(
        &mut self,
        context: std::ptr::NonNull<crate::native_abi::JitCtx>,
    ) -> Result<Option<std::ptr::NonNull<crate::native_abi::JitCtx>>, VmError> {
        // SAFETY: forwarded from the entry contract.
        let frame = unsafe { &mut *(*context.as_ptr()).native_frame };
        // SAFETY: as in `jit_push_native_frame`.
        unsafe { crate::ActiveFrameMut::from_ptr(frame) }.map_err(|_| VmError::InvalidOperand)?;
        let caller = self.jit_innermost_native_frame();
        frame.depth = 0;
        frame.caller = caller as u64;
        Ok(self.jit_context.replace(context))
    }

    /// End the compiled entry begun by [`Self::jit_enter_native_frames`].
    pub fn jit_leave_native_frames(
        &mut self,
        enclosing: Option<std::ptr::NonNull<crate::native_abi::JitCtx>>,
    ) {
        self.jit_context = enclosing;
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
    ) -> Result<Option<&crate::native_abi::SafepointRecord>, VmError> {
        let code_id = u64::from(frame.code_object_id);
        if anchor != 0 {
            if self.jit_code_registry.generation_function_id(code_id)
                != Some(frame.header.function_id)
            {
                return Err(VmError::InvalidOperand);
            }
            return self
                .jit_code_registry
                .return_pc_record(code_id, anchor)
                .map(Some)
                .ok_or(VmError::InvalidOperand);
        }
        if frame.call_site == native_abi::NO_SAFEPOINT {
            return Ok(None);
        }
        let record = self
            .jit_code_registry
            .safepoint_record(code_id, frame.call_site)
            .ok_or(VmError::InvalidOperand)?;
        if record.id != frame.call_site
            || self.jit_code_registry.generation_function_id(code_id)
                != Some(frame.header.function_id)
        {
            return Err(VmError::InvalidOperand);
        }
        Ok(Some(record))
    }

    /// Derive the one suspended edge from the current synchronous owners.
    /// Active helpers have no child/request return anchor of their own.
    pub(crate) fn jit_frame_return_pc(&self, frame: &crate::native_abi::Frame) -> u64 {
        // An interpreter-owned record has no generated return site.
        if frame.code_object_id == 0 {
            return 0;
        }
        let address = std::ptr::from_ref(frame).addr() as u64;
        // The innermost record has no child; any other has exactly one.
        let child = if self.jit_innermost_native_frame().addr() as u64 == address {
            std::ptr::null_mut()
        } else {
            self.jit_native_frames()
                .find(|&child| unsafe { (*child).caller } == address)
                .unwrap_or(std::ptr::null_mut())
        };
        self.jit_child_return_pc(frame, child)
    }

    /// [`Self::jit_frame_return_pc`] of `frame` whose published child (null
    /// when it has none) is already known, as a walk outward knows it.
    pub(crate) fn jit_child_return_pc(
        &self,
        frame: &crate::native_abi::Frame,
        child: *const crate::native_abi::Frame,
    ) -> u64 {
        if frame.code_object_id == 0 {
            return 0;
        }
        let address = std::ptr::from_ref(frame).addr() as u64;
        if let Some(context) = self.jit_context {
            let pending = unsafe { &(*context.as_ptr()).pending_call };
            if pending.caller_return_pc > crate::native_abi::NO_CALLER_RETURN_PC
                && pending.caller == address
            {
                return pending.caller_return_pc;
            }
        }
        // SAFETY: a published child stays anchored at its live machine frame.
        let Some(child) = (unsafe { child.as_ref() }) else {
            return 0;
        };
        debug_assert_eq!(child.caller, address, "child must link to its caller");
        unsafe { child.return_pc_into_caller() }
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

    /// Trace the one published chain and its exact suspended return recipes.
    /// Active semantic helpers retain their own stamped recipe; JS callers use
    /// the actual child/pending anchor even if old PC/call-site words are stale.
    pub(crate) fn trace_native_jit_activations(&self, visitor: &mut dyn FnMut(*mut RawGc)) {
        if let Some(context) = self.jit_context {
            let pending = unsafe { &(*context.as_ptr()).pending_call };
            if pending.caller_return_pc != 0 {
                assert!(
                    self.jit_native_frames()
                        .any(|frame| frame as u64 == pending.caller),
                    "active pending caller must remain published"
                );
                // SAFETY: the stopped native extent retains initialized request
                // fields and source spans. Admission/classification never hides
                // these roots behind a stale callable register.
                unsafe { pending.trace_return_roots(visitor) };
            }
        }
        for (native, child) in self.jit_native_frames_with_children() {
            let frame = unsafe { crate::ActiveFrameRef::from_ptr(native) }
                .expect("published native frame must remain valid");
            frame.trace_stack_register_slots(visitor);
            frame.trace_non_register_slots(visitor);
            let physical = unsafe { &*native };
            let anchor = self.jit_child_return_pc(physical, child);
            let Some(safepoint) = self
                .jit_anchored_safepoint(physical, anchor)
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
                let home = (physical.machine_roots as *mut Value).wrapping_add(usize::from(slot));
                unsafe { (&mut *home).trace_value_slot_mut(visitor) };
            }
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
                let idx = self.cold_frames.acquire();
                frame.cold = Some(idx);
                idx
            }
        };
        self.cold_frames.get_mut(idx)
    }

    /// Release `frame`'s cold record back to the pool if it holds one.
    /// Called when a frame is popped off the dispatcher stack.
    #[inline]
    pub(crate) fn frame_release_cold(&mut self, frame: &mut Frame) {
        if let Some(idx) = frame.cold.take() {
            self.cold_frames.release(idx);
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
        Some(Box::new(self.cold_frames.detach(idx)))
    }

    /// Borrow the per-interpreter cold-frame pool.
    #[inline]
    #[must_use]
    pub(crate) fn cold_frames(&self) -> &cold_frame::ColdFramePool {
        &self.cold_frames
    }

    /// Borrow the per-realm typed intrinsic slots.
    #[inline]
    #[must_use]
    pub(crate) fn realm_intrinsics(&self) -> &realm_intrinsics::RealmIntrinsics {
        &self.realm_intrinsics
    }
}

impl Interpreter {
    /// Release an unentered request after an entry failure. Assembly owns
    /// physical extents and has already returned to the caller's floor.
    pub(crate) fn release_frames_above(
        &mut self,
        stack: &mut ActivationStack,
        floor: ActivationFloor,
    ) {
        debug_assert!(stack.len() <= floor.depth());
        if let Some(call) = stack.take_pending() {
            self.release_prepared_inputs(call);
        }
    }

    pub(crate) fn release_prepared_inputs(&mut self, call: crate::PreparedCall) {
        let mut current = Some(call);
        while let Some(mut call) = current {
            if let Some(index) = call.cold.take() {
                self.cold_frames.release(index);
            }
            current = call.child.take().map(|child| *child);
        }
    }

    /// Pop the top frame and route its completion value.
    ///
    /// # Algorithm
    /// 1. If the popped frame was entered via `Op::New`, apply the
    ///    `OrdinaryConstruct` step-11 substitution: a non-object
    ///    return reuses the freshly allocated `this`.
    /// 2. If the popped frame is an **async** frame, settle its
    ///    `result_promise` as fulfilled with the resolved value
    ///    and drain the resulting reaction jobs into the
    ///    microtask queue. The caller's destination register was
    ///    populated with the promise at call entry, so we do not
    ///    write to it again. When the stack is now empty (an
    ///    async-resume mini-stack just finished) return
    ///    `Ok(Some(Undefined))` so the surrounding driver loop
    ///    exits cleanly; otherwise return `Ok(None)` to continue
    ///    in the caller frame.
    /// 3. For non-async frames, write the resolved value into the
    ///    caller's `return_register`. Top-of-stack `<main>` falls
    ///    through with `return_register = None` and surfaces the
    ///    completion as `Some(value)`.
    ///
    /// # Errors
    /// - [`VmError::InvalidOperand`] when the stack is empty or
    ///   the caller's return register is out of bounds.
    ///
    /// Pop one frame without crossing the caller-owned activation `floor`.
    ///
    /// Nested VM execution shares the same physical stack as its caller.  A
    /// terminal async completion therefore means "back at the region floor",
    /// not necessarily an empty stack.  A frame carrying a return register is
    /// malformed when its caller would sit below the floor.
    ///
    /// `derived_this` is the `DerivedThis` slot value a `ReturnDerived`
    /// read; `None` uses the frame's own `this`. A failure after the frame
    /// is gone reaches the caller as the call's throw completion.
    pub(crate) fn pop_frame_above(
        &mut self,
        stack: &mut ActivationStack,
        floor: ActivationFloor,
        value: Value,
        derived_this: Option<Value>,
    ) -> Result<Option<Value>, VmError> {
        if stack.is_at_floor(floor) {
            return Err(VmError::InvalidOperand);
        }
        let popped = stack.pop().ok_or_else(|| VmError::InvalidOperand)?;
        match self.complete_popped_frame(popped, value, derived_this) {
            Ok(PoppedCompletion::Value(value)) => Ok(Some(value)),
            // An async activation's completion is its promise, which only a
            // caller at the region floor still needs.
            Ok(PoppedCompletion::Promise(promise)) => {
                Ok(stack.is_at_floor(floor).then_some(promise))
            }
            Err(error) => Err(error),
        }
    }

    /// [`Self::pop_frame_above`] for the dispatching activation itself: its
    /// published record `frame` at logical `depth`, so completing it walks no
    /// chain.
    #[inline]
    pub(crate) fn complete_activation(
        &mut self,
        stack: &mut ActivationStack,
        frame: *mut Frame,
        depth: usize,
        floor: ActivationFloor,
        value: Value,
        derived_this: Option<Value>,
    ) -> Result<Option<Value>, VmError> {
        if depth <= floor.depth() {
            return Err(VmError::InvalidOperand);
        }
        let popped = stack.complete(frame);
        // An ordinary call owns no cold record and no construction state: its
        // completion is the returned value itself.
        if popped.cold.is_none()
            && !popped
                .header
                .flags
                .contains(crate::native_abi::NativeFrameFlags::CONSTRUCT)
            && !popped.is_derived_constructor()
        {
            return Ok(Some(value));
        }
        match self.complete_popped_frame(popped, value, derived_this) {
            Ok(PoppedCompletion::Value(value)) => Ok(Some(value)),
            Ok(PoppedCompletion::Promise(promise)) => {
                Ok((depth - 1 <= floor.depth()).then_some(promise))
            }
            Err(error) => Err(error),
        }
    }

    /// The return-value semantics of a frame [`Self::pop_frame_above`] just
    /// removed.
    fn complete_popped_frame(
        &mut self,
        popped: &mut Frame,
        value: Value,
        derived_this: Option<Value>,
    ) -> Result<PoppedCompletion, VmError> {
        self.complete_interpreted_retraining_activation(popped);
        // An ordinary synchronous frame owns no cold record, so the whole
        // construct/derived/async completion vocabulary resolves from one
        // pool probe rather than from a probe per question.
        let construct_target = popped.is_construct().then_some(popped.this_value);
        let is_derived_ctor = popped.is_derived_constructor();
        let mut async_state = None;
        if let Some(idx) = popped.cold.take() {
            let cold = self.cold_frames.get_mut(idx);
            async_state = cold.async_state.take();
            // Release the cold slot now so the pool can reuse it; every
            // remaining cold-record read already happened.
            self.cold_frames.release(idx);
        }
        // A derived constructor's `this`: the frame-held binding, or the
        // `DerivedThis` context slot `ReturnDerived` read.
        let derived_this = derived_this.unwrap_or(popped.this_value);
        // The frame is terminal — return its spilled register window to the
        // pool. Nothing below reads `popped.registers`.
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
        if let Some(state) = async_state {
            // The activation's completion is its result promise, rooted across
            // settlement.
            let anchor = self.push_iteration_anchor(Value::promise(state.result_promise)) - 1;
            let settled = crate::promise_dispatch::resolve_promise(
                self,
                &mut crate::activation_stack::ActivationStack::new(),
                state.result_promise,
                resolved,
                None,
            );
            let promise = self.iteration_anchor(anchor);
            self.pop_iteration_anchors_to(anchor);
            settled?;
            return Ok(PoppedCompletion::Promise(promise));
        }
        Ok(PoppedCompletion::Value(resolved))
    }
}

/// What completing a popped frame produced.
enum PoppedCompletion {
    /// The value its caller receives.
    Value(Value),
    /// The settled result promise of an async activation.
    Promise(Value),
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
        let parked = interp.park_active_frame(&frame);
        frame.registers.fill(Value::UNDEFINED);
        assert_eq!(parked.debug_register(1), Some(Value::number_i32(11)));
        let resumed = interp.resume_parked_frame(parked).unwrap();
        assert_eq!(resumed.initial_registers[2], Value::number_i32(13));
        assert_eq!(resumed.packet().initial_register_count, 3);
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
        let floor = stack.floor();
        stack.push(child);
        let result = interp
            .pop_frame_above(&mut stack, floor, Value::number_i32(42), None)
            .unwrap();
        assert_eq!(result, Some(Value::number_i32(42)));
        assert_eq!(stack.len(), floor.depth());
        assert_eq!(stack[0].registers.len(), 2);
    }
}
