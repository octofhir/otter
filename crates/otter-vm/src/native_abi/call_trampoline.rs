//! Native-stack JavaScript frame creation and execution continuations.
//!
//! # Contents
//! - [`CallRequest`] describes one selected callable and its incoming values.
//! - [`call_trampoline`] owns the frame, registers and actual-argument window.
//! - Architecture bodies resume an entry after a child returns without keeping
//!   a Rust dispatcher on the stack.
//! - Distinct delivery tags separate new frames, physical resumption,
//!   child returns (including discarded results) and tier completion.
//! - Proved NativeFunction entries select the canonical live Host kernel.
//! - `costs` exposes opt-in scalar instruction spans without new hot work.
//!
//! # Invariants
//! The request and its argument source remain valid until the trampoline has
//! copied them; no allocation or reentry occurs during that copy. Every slot
//! is written once before publication. Restored slots take precedence over
//! supplied formals, followed by an undefined suffix. The full actual window
//! remains independent of those registers. Entries consume the completion
//! before allocating and return only statuses in the execution domain. Stack
//! checks precede reservation; both the frame and stack pointer are aligned.
//! Windows C entry/exit preserves all nonvolatile FP registers even when a
//! selected private JavaScript body clobbers every FP register. Their saved
//! region stays above callee spans and native helper shadow/result areas.
//! Diagnostic interior symbols are Mach-O alternate entries of their enclosing
//! function atom. They must not divide a numeric-branch body into separately
//! dead-strippable atoms; inspecting costs is never required for live code.
//! No Rust unwind may cross an entry. The caller's frame is restored before
//! the trampoline returns, including on abrupt completion. A callee that
//! returns `Continue` with a `TAIL_CALL` request has retired its own frame:
//! the request takes its place, so a chain of tail calls through one
//! trampoline runs in constant native stack.
//!
//! # See also
//! - [`super::JitCtx`] for the shared context and continuation mailbox.
//! - [`super::Frame`] for the single frame layout.
//! - [`super::NativeResultDomain::Execution`] for entry result validation.

mod costs;
pub use costs::{NativeEntryCodeSizes, native_entry_code_sizes};

mod deopt;
pub use crate::interp::host_call::{
    derived_construct_result, prepare_activation, promote_entered_function,
};
pub use deopt::deopt_call_entry;

use super::{JitCtx, JitEntry, NativeResultPair, VmFrameHeader};
use crate::{Value, VmError};

/// Register destinations occupy the low 16 bits. MAX is a child return
/// without a bytecode destination, such as a host call. The trampoline writes
/// the remaining tags directly, never into a frame's return register.
pub(crate) const NEW_FRAME_DESTINATION: u32 = u32::MAX - 2;
pub(crate) const RESUME_FRAME_DESTINATION: u32 = u32::MAX - 3;

/// Mailbox destination identifying completion of a tier transfer on this frame.
pub(crate) const TIER_COMPLETION_DESTINATION: u32 = u32::MAX - 1;

/// Byte offset of a request's frame-flag byte.
const REQUEST_FLAGS_OFFSET: usize =
    std::mem::offset_of!(CallRequest, header) + std::mem::offset_of!(VmFrameHeader, flags);
/// Request bits a classified call carries into its published frame header.
const REQUEST_FRAME_FLAGS: u8 = super::NativeFrameFlags::CONSTRUCT
    | super::NativeFrameFlags::DERIVED_CONSTRUCTOR
    | super::NativeFrameFlags::TAIL_CALL;
/// GC cell header bytes preceding every body payload.
const BODY: usize = otter_gc::header::HEADER_SIZE;

/// Machine-readable request consumed before entering the selected callee.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CallRequest {
    /// Selected interpreter, generated or Host entry; zero requests classification.
    pub entry: u64,
    /// Complete callee header, with the full canonical register count.
    pub header: VmFrameHeader,
    /// Installed generation, or zero for interpreter execution.
    pub code_object_id: u32,
    /// Address of `argument_count` initialized tagged actual arguments.
    pub arguments: *const Value,
    /// Full actual count, including arguments beyond the formal prefix.
    pub argument_count: u32,
    /// Formal prefix to initialize from actuals; at most the register count.
    pub parameter_count: u32,
    /// Exact callable, including its captured lexical context.
    pub callee: Value,
    /// Prepared receiver, or the derived-constructor uninitialized value.
    pub receiver: Value,
    /// Actual new.target, or undefined for a normal call.
    pub new_target: Value,
    /// Restored register prefix, taking precedence over supplied formals.
    pub initial_registers: *const Value,
    /// Number of values in the optional prefix, at most the register capacity.
    pub initial_register_count: u32,
    /// Caller destination; u32::MAX returns through the native result ABI.
    pub return_destination: u32,
    /// Existing cold state transferred to this native activation.
    pub cold: Option<crate::cold_frame::ColdFrameIdx>,
    /// Observable arguments identity restored from a suspended invocation.
    pub arguments_object: crate::JsObject,
    /// Exact family carried through canonical construction entry/deopt.
    pub(crate) construct_layout: crate::constructor_layout::ConstructorLayout,
    /// Own binding-context identity restored only by a parked invocation.
    pub(crate) derived_this_context: crate::context::ContextHandle,
    /// Original allocated receiver carried before any replacement substitution.
    pub(crate) construct_receiver: Value,
    /// Published JS source of a synchronous Super operation, or zero.
    /// Ordinary calls/new and resumed parked invocations have no origin.
    /// Bound unwrapping and only a default Proxy construct forward retain it.
    pub(crate) super_origin: u64,
    /// Published physical caller of an active prepublication return anchor.
    /// This synchronous transfer mailbox is consumed before child publication.
    pub caller: u64,
    /// Genuine machine return address in `caller`, or zero for an inactive
    /// mailbox. Never copied into prepared or parked invocation state.
    pub caller_return_pc: u64,
}

/// Private compiled-engine offset of the canonical incoming family root.
#[doc(hidden)]
pub const REQUEST_CONSTRUCT_LAYOUT_OFFSET: u32 =
    std::mem::offset_of!(CallRequest, construct_layout) as u32;
/// Private compiled-engine offset of the canonical original receiver root.
#[doc(hidden)]
pub const REQUEST_CONSTRUCT_RECEIVER_OFFSET: u32 =
    std::mem::offset_of!(CallRequest, construct_receiver) as u32;

impl CallRequest {
    /// Empty mailbox. Execution must install a selected entry before calling.
    pub const EMPTY: Self = Self {
        entry: 0,
        header: VmFrameHeader::interpreter(0, 0),
        code_object_id: 0,
        arguments: std::ptr::null(),
        argument_count: 0,
        parameter_count: 0,
        callee: Value::UNDEFINED,
        receiver: Value::UNDEFINED,
        new_target: Value::UNDEFINED,
        initial_registers: std::ptr::null(),
        initial_register_count: 0,
        return_destination: u32::MAX,
        cold: None,
        arguments_object: crate::JsObject::null(),
        construct_layout: crate::constructor_layout::ConstructorLayout::null(),
        derived_this_context: crate::context::ContextHandle::null(),
        construct_receiver: Value::UNDEFINED,
        super_origin: 0,
        caller: 0,
        caller_return_pc: 0,
    };

    /// Trace a complete active return-anchor request before child publication.
    ///
    /// # Safety
    /// An active return anchor owns initialized, writable argument and
    /// register spans for the duration of this pause. Only individually
    /// borrowed words may alias another published frame's register cells.
    pub(crate) unsafe fn trace_return_roots(&mut self, visitor: &mut otter_gc::RootTrace<'_>) {
        assert_ne!(self.caller_return_pc, 0);
        assert_ne!(self.caller, 0);
        for value in [
            &mut self.callee,
            &mut self.receiver,
            &mut self.new_target,
            &mut self.construct_receiver,
        ] {
            crate::frame_state::FrameEdges::value(visitor, value);
        }
        use crate::frame_state::FrameEdges;
        FrameEdges::handle(visitor, &mut self.arguments_object);
        FrameEdges::handle(visitor, &mut self.construct_layout);
        FrameEdges::handle(visitor, &mut self.derived_this_context);
        assert!(self.initial_register_count <= u32::from(self.header.register_count));
        for (pointer, count) in [
            (self.arguments, self.argument_count),
            (self.initial_registers, self.initial_register_count),
        ] {
            if count == 0 {
                continue;
            }
            assert!(
                !pointer.is_null() && pointer.addr().is_multiple_of(std::mem::align_of::<Value>())
            );
            let bytes = (count as usize)
                .checked_mul(std::mem::size_of::<Value>())
                .filter(|bytes| *bytes <= isize::MAX as usize)
                .expect("initialized request span size");
            assert!(pointer.addr().checked_add(bytes).is_some());
            for index in 0..count as usize {
                // SAFETY: the active publisher retains writable word storage
                // until transfer. Do not construct a shared reference to Value.
                let cell = unsafe { &*pointer.add(index).cast::<std::cell::Cell<Value>>() };
                crate::gc_trace::trace_value_cell(cell, visitor);
            }
        }
    }

    /// Select an entry while retaining the request's complete call state.
    pub fn set_entry(&mut self, entry: JitEntry) {
        self.entry = entry as usize as u64;
    }

    /// Continue the published physical frame in the interpreter after deopt.
    /// Preparation has already restored its windows, PC and catch state.
    pub fn resume_interpreter() -> Self {
        let mut request = Self::EMPTY;
        request.set_entry(crate::activation_stack::interpreter_entry);
        request.header.flags =
            super::NativeFrameFlags::from_bits(super::NativeFrameFlags::TIER_ENTRY);
        request
    }
}

/// Enter a callable through the JavaScript call ABI and classify it.
///
/// This is the entry of every interpreter destination and of every generated
/// call whose target is not a proven bytecode generation. A closure or
/// function id whose current generation is compiled and whose call kind it
/// accepts is entered directly, including underarity calls:
/// the caller's frame and span become the callee's. Any other callee is
/// recorded in the context's request and continues in [`call_trampoline`],
/// which classifies it and builds every interpreter and host
/// frame.
///
/// # Safety
/// The caller follows the JavaScript call ABI: `x0` context, `x1` callee,
/// `x2` receiver, `x3` `new.target` (`undefined` for `[[Call]]`), `x4` the
/// actual count and the actual span at `sp`, readable until the trampoline
/// copies it.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub unsafe extern "C" fn call_generic_entry(_ctx: *mut JitCtx) -> NativeResultPair {
    core::arch::naked_asm!(
        // A function-id immediate names its function directly.
        "and x9, x1, #0xffff",
        "cmp x9, #{fid_tag}",
        "b.ne 1f",
        "tst x1, #{number_tag}",
        "b.ne 1f",
        "ubfx x12, x1, #16, #32",
        "b 2f",
        "1:",
        "cbz x1, 9f",
        "tst x1, #{number_tag}",
        "b.ne 9f",
        "tst x1, #{other_tag}",
        "b.ne 9f",
        "ldrb w9, [x1]",
        "cmp w9, #{closure_tag}",
        "b.eq 5f",
        "cmp w9, #{native_tag}",
        "b.ne 9f",
        "b {native}",
        "5:",
        "ldr w12, [x1, #{closure_fid}]",
        "2:",
        "ldr x9, [x0, #{thread}]",
        "ldr x9, [x9, #{thread_registry}]",
        "cbz x9, 9f",
        "ldr x10, [x9, #{registry_count}]",
        "cmp x12, x10",
        "b.hs 9f",
        "ldr x9, [x9, #{registry_entries}]",
        "ldr x13, [x9, x12, lsl #3]",
        "cbz x13, 9f",
        "ldr w9, [x13, #{cell_call_flags}]",
        "tbnz w9, #{suspendable_bit}, 9f",
        "cmp x3, #{undefined}",
        "b.eq 3f",
        "tbz w9, #{constructible_bit}, 9f",
        "3:",
        "ldr x8, [x13]",
        "ldr x10, [x8, #{generation_code_object}]",
        "cbz x10, 9f",
        "ldr x16, [x8]",
        // A tail transfer that handed over a trampoline-owned return enters
        // as a staged request, so the callee takes that anchor.
        "ldr x9, [x0, #{pending_return_pc}]",
        "cbz x9, 4f",
        "orr x8, x8, #1",
        "4:",
        "br x16",
        // Classification in the trampoline.
        "9:",
        "mov x16, #0",
        "b {publisher}",
        ".if {apple}", ".alt_entry {generic_end}", ".endif",
        ".global {generic_end}", "{generic_end}:",
        apple = const cfg!(target_vendor = "apple") as u8,
        thread = const std::mem::offset_of!(JitCtx, thread),
        thread_registry = const std::mem::offset_of!(super::VmThread, code_registry),
        registry_entries = const std::mem::offset_of!(super::CodeRegistryView, function_entries),
        registry_count = const std::mem::offset_of!(super::CodeRegistryView, function_entry_count),
        cell_call_flags = const super::FUNCTION_ENTRY_CALL_FLAGS_OFFSET,
        generation_code_object = const std::mem::offset_of!(super::CodeEntryCell, code_object_id),
        suspendable_bit = const super::FUNCTION_CALL_SUSPENDABLE.trailing_zeros(),
        constructible_bit = const super::FUNCTION_CALL_CONSTRUCTIBLE.trailing_zeros(),
        fid_tag = const crate::value::tag::FUNCTION_ID_TAG,
        number_tag = const crate::value::tag::NUMBER_TAG,
        other_tag = const crate::value::tag::OTHER_TAG,
        closure_tag = const crate::closure::JS_CLOSURE_BODY_TYPE_TAG,
        native_tag = const crate::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG,
        closure_fid = const BODY + crate::closure::CLOSURE_BODY_FUNCTION_ID_OFFSET,
        undefined = const Value::UNDEFINED.to_abi_bits(),
        pending_return_pc = const std::mem::offset_of!(JitCtx, pending_call) + REQUEST_CALLER_RETURN_PC_OFFSET as usize,
        publisher = sym call_request_entry,
        native = sym call_native_entry,
        generic_end = sym costs::GENERIC_END,
    );
}

// The selected publisher clears the full function-id/PC word before setting
// Host geometry. Its zero kind is the canonical enum representation.
const _: () = assert!(super::HostCallKind::Native as u32 == 0);

/// Publish the sole pending request, preserving the original hardware return.
/// The selected entry in x16 is either zero (classify) or the canonical
/// Host native kernel. No call, allocation or stack change precedes publication.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn call_request_entry(_ctx: *mut JitCtx) -> NativeResultPair {
    core::arch::naked_asm!(
        "add x9, x0, #{request}",
        "str x16, [x9]",
        "mov x10, #{undefined}",
        "cmp x3, x10",
        "cset w10, ne",
        "lsl w10, w10, #{construct_bit}",
        "strb w10, [x9, #{req_flags}]",
        "cbz x16, 191f",
        ".if {apple}", ".alt_entry {header_start}", ".endif",
        ".global {header_start}", "{header_start}:",
        "str xzr, [x9, #{req_header}]",
        "mov x11, #{host_registers}",
        "movk x11, #{host_kind}, lsl #16",
        "orr x11, x11, x10, lsl #24",
        "str x11, [x9, #{req_header} + 8]",
        "str wzr, [x9, #{req_parameter_count}]",
        ".if {apple}", ".alt_entry {header_end}", ".endif",
        ".global {header_end}", "{header_end}:",
        "191:",
        "stp x1, x2, [x9, #{req_callee}]",
        "str x3, [x9, #{req_new_target}]",
        "mov x10, sp",
        "str x10, [x9, #{req_arguments}]",
        "str w4, [x9, #{req_argument_count}]",
        "str xzr, [x9, #{req_initial}]",
        "mov x10, #-4294967296",
        "str x10, [x9, #{req_initial_count}]",
        "str xzr, [x9, #{req_cold}]",
        // A tail transfer already owns the request's caller anchor.
        "ldr x12, [x9, #{req_caller_return_pc}]",
        "cbnz x12, 192f",
        "ldr x11, [x0, #{frame_cell}]",
        "cbz x11, 190f",
        "ldr w10, [x11, #{code_object_id}]",
        "cbz w10, 190f",
        "mov x12, x30",
        "190:",
        "stp x11, x12, [x9, #{req_caller}]",
        "192:",
        "b {trampoline}",
        ".if {apple}", ".alt_entry {publisher_end}", ".endif",
        ".global {publisher_end}", "{publisher_end}:",
        apple = const cfg!(target_vendor = "apple") as u8,
        request = const std::mem::offset_of!(JitCtx, pending_call),
        undefined = const Value::UNDEFINED.to_abi_bits(),
        construct_bit = const super::NativeFrameFlags::CONSTRUCT.trailing_zeros(),
        req_flags = const REQUEST_FLAGS_OFFSET,
        req_callee = const std::mem::offset_of!(CallRequest, callee),
        req_new_target = const std::mem::offset_of!(CallRequest, new_target),
        req_arguments = const std::mem::offset_of!(CallRequest, arguments),
        req_argument_count = const std::mem::offset_of!(CallRequest, argument_count),
        req_initial = const std::mem::offset_of!(CallRequest, initial_registers),
        req_initial_count = const std::mem::offset_of!(CallRequest, initial_register_count),
        req_cold = const std::mem::offset_of!(CallRequest, cold),
        frame_cell = const std::mem::offset_of!(JitCtx,native_frame),
        code_object_id = const std::mem::offset_of!(super::Frame,code_object_id),
        req_caller_return_pc = const REQUEST_CALLER_RETURN_PC_OFFSET,
        req_caller = const REQUEST_CALLER_OFFSET,
        trampoline = sym call_trampoline,
        req_header = const std::mem::offset_of!(CallRequest, header),
        req_parameter_count = const std::mem::offset_of!(CallRequest, parameter_count),
        host_registers = const super::HOST_FRAME_REGISTER_COUNT,
        host_kind = const super::NativeFrameKind::Host as u8,
        publisher_end = sym costs::PUBLISHER_END,
        header_start = sym costs::HEADER_START,
        header_end = sym costs::HEADER_END,
    );
}

/// Stack the direct native entry needs below the caller's span: its exit
/// record and the Rust entry's own frame. A body that recurses deeper meets
/// the ordinary limit checks of the calls it makes.
const NATIVE_EXIT_RESERVE: usize = 512 + std::mem::size_of::<super::Frame>();

#[cfg(target_arch = "aarch64")]
macro_rules! native_entry {
    ($page:literal, $offset:literal) => {
        /// Enter a proved NativeFunction through the private actual-only JS
        /// convention. A `[[Call]]` of a plain static body with room on the
        /// stack runs directly under one exit record over its actuals in
        /// place ([`crate::interp::native_entry`]). Construction, every other
        /// kind and a handed-over tail anchor select the canonical Host kernel.
        ///
        /// # Safety
        /// The callee must be a NativeFunction and all private JS operands and the
        /// complete initialized actual span must obey [`call_generic_entry`]'s ABI.
        /// The original hardware return is transferred before any collecting boundary.
        #[unsafe(naked)]
        pub unsafe extern "C" fn call_native_entry(_ctx: *mut JitCtx) -> NativeResultPair {
            core::arch::naked_asm!(
                "cmp x3, #{undefined}",
                "b.ne 8f",
                "ldrb w16, [x1, #{kind_byte}]",
                "cbnz w16, 8f",
                "ldr x16, [x0, #{pending_return_pc}]",
                "cbnz x16, 8f",
                "ldr x16, [x0, #{stack_limit}]",
                "sub x17, sp, #{reserve}",
                "cmp x17, x16",
                "b.lo 8f",
                "mov w3, w4",
                "mov x4, sp",
                "mov x5, x30",
                "b {direct}",
                "8:",
                $page, $offset, "b {publisher}",
                ".if {apple}", ".alt_entry {native_end}", ".endif",
                ".global {native_end}", "{native_end}:",
                apple = const cfg!(target_vendor = "apple") as u8,
                undefined = const Value::UNDEFINED.to_abi_bits(),
                kind_byte = const crate::native_function::NATIVE_FUNCTION_KIND_BYTE,
                pending_return_pc = const std::mem::offset_of!(JitCtx, pending_call) + REQUEST_CALLER_RETURN_PC_OFFSET as usize,
                stack_limit = const std::mem::offset_of!(JitCtx, native_stack_limit),
                reserve = const NATIVE_EXIT_RESERVE,
                direct = sym crate::interp::native_entry::native_exit_entry,
                host = sym crate::interp::host_call::host_call_entry,
                publisher = sym call_request_entry,
                native_end = sym costs::NATIVE_END);
        }
    };
}
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
native_entry!("adrp x16, {host}@PAGE", "add x16, x16, {host}@PAGEOFF");
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
native_entry!("adrp x16, {host}", "add x16, x16, :lo12:{host}");

/// Enter a callable through the JavaScript call ABI, directly into a
/// compiled current generation or through classification; see the AArch64
/// entry.
///
/// # Safety
/// The caller follows the x86-64 JavaScript call ABI: `rdi` context, `rsi`
/// callee, `rdx` receiver, `rcx` `new.target` (`undefined` for `[[Call]]`),
/// `r8` the actual count and the actual span above the return address,
/// readable until the trampoline copies it. The completion returns in
/// `rax`/`rdx` on every platform.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn call_generic_entry(_ctx: *mut JitCtx) -> NativeResultPair {
    core::arch::naked_asm!(
        // A function-id immediate names its function directly.
        "mov eax, esi",
        "and eax, 0xffff",
        "cmp eax, {fid_tag}",
        "jne 1f",
        "mov rax, {number_tag}",
        "test rsi, rax",
        "jnz 1f",
        "mov r10, rsi",
        "shr r10, 16",
        "mov r10d, r10d",
        "jmp 2f",
        "1:",
        "test rsi, rsi",
        "jz 9f",
        "mov rax, {number_tag}",
        "test rsi, rax",
        "jnz 9f",
        "test rsi, {other_tag}",
        "jnz 9f",
        "movzx eax, byte ptr [rsi]",
        "cmp eax, {closure_tag}",
        "je 5f",
        "cmp eax, {native_tag}",
        "je {native}",
        "jmp 9f",
        "5:",
        "mov r10d, [rsi + {closure_fid}]",
        "2:",
        "mov rax, [rdi + {thread}]",
        "mov rax, [rax + {thread_registry}]",
        "test rax, rax",
        "jz 9f",
        "cmp r10, [rax + {registry_count}]",
        "jae 9f",
        "mov rax, [rax + {registry_entries}]",
        "mov r11, [rax + r10 * 8]",
        "test r11, r11",
        "jz 9f",
        "mov eax, [r11 + {cell_call_flags}]",
        "test eax, {suspendable_flag}",
        "jnz 9f",
        "cmp rcx, {undefined}",
        "je 3f",
        "test eax, {constructible_flag}",
        "jz 9f",
        "3:",
        "mov r9, [r11]",
        "cmp qword ptr [r9 + {generation_code_object}], 0",
        "je 9f",
        "mov rax, [r9]",
        // A tail transfer that handed over a trampoline-owned return enters
        // as a staged request, so the callee takes that anchor.
        "cmp qword ptr [rdi + {pending_return_pc}], 0",
        "je 4f",
        "or r9, 1",
        "4:",
        "jmp rax",
        // Classification in the trampoline.
        "9:",
        "xor r9d, r9d",
        "jmp {publisher}",
        ".if {apple}", ".alt_entry {generic_end}", ".endif",
        ".global {generic_end}", "{generic_end}:",
        apple = const cfg!(target_vendor = "apple") as u8,
        thread = const std::mem::offset_of!(JitCtx, thread),
        thread_registry = const std::mem::offset_of!(super::VmThread, code_registry),
        registry_entries = const std::mem::offset_of!(super::CodeRegistryView, function_entries),
        registry_count = const std::mem::offset_of!(super::CodeRegistryView, function_entry_count),
        cell_call_flags = const super::FUNCTION_ENTRY_CALL_FLAGS_OFFSET,
        generation_code_object = const std::mem::offset_of!(super::CodeEntryCell, code_object_id),
        suspendable_flag = const super::FUNCTION_CALL_SUSPENDABLE,
        constructible_flag = const super::FUNCTION_CALL_CONSTRUCTIBLE,
        fid_tag = const crate::value::tag::FUNCTION_ID_TAG,
        number_tag = const crate::value::tag::NUMBER_TAG,
        other_tag = const crate::value::tag::OTHER_TAG,
        closure_tag = const crate::closure::JS_CLOSURE_BODY_TYPE_TAG,
        native_tag = const crate::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG,
        closure_fid = const BODY + crate::closure::CLOSURE_BODY_FUNCTION_ID_OFFSET,
        undefined = const Value::UNDEFINED.to_abi_bits(),
        pending_return_pc = const std::mem::offset_of!(JitCtx, pending_call) + REQUEST_CALLER_RETURN_PC_OFFSET as usize,
        publisher = sym call_request_entry,
        native = sym call_native_entry,
        generic_end = sym costs::GENERIC_END,
    );
}

/// Publish the sole pending request, preserving the original hardware return.
/// The selected entry in r9 is either zero (classify) or the canonical
/// Host native kernel. No call, allocation or stack change precedes publication.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "C" fn call_request_entry(_ctx: *mut JitCtx) -> NativeResultPair {
    core::arch::naked_asm!(
        "lea r10, [rdi + {request}]",
        "mov [r10], r9",
        "mov rax, {undefined}",
        "xor r11d, r11d",
        "cmp rcx, rax",
        "setne r11b",
        "shl r11d, {construct_bit}",
        "mov byte ptr [r10 + {req_flags}], r11b",
        "test r9, r9",
        "jz 191f",
        ".if {apple}", ".alt_entry {header_start}", ".endif",
        ".global {header_start}", "{header_start}:",
        "mov qword ptr [r10 + {req_header}], 0",
        "mov eax, {host_header_low}",
        "shl r11d, 24",
        "or r11d, eax",
        "mov [r10 + {req_header} + 8], r11",
        "mov dword ptr [r10 + {req_parameter_count}], 0",
        ".if {apple}", ".alt_entry {header_end}", ".endif",
        ".global {header_end}", "{header_end}:",
        "191:",
        "mov [r10 + {req_callee}], rsi",
        "mov [r10 + {req_receiver}], rdx",
        "mov [r10 + {req_new_target}], rcx",
        "lea rax, [rsp + 8]",
        "mov [r10 + {req_arguments}], rax",
        "mov [r10 + {req_argument_count}], r8d",
        "mov qword ptr [r10 + {req_initial}], 0",
        "mov rax, -4294967296",
        "mov [r10 + {req_initial_count}], rax",
        "mov qword ptr [r10 + {req_cold}], 0",
        // A tail transfer already owns the request's caller anchor.
        "cmp qword ptr [r10 + {req_caller_return_pc}], 0",
        "jne 192f",
        "mov r11, [rdi + {frame_cell}]",
        "xor eax, eax",
        "test r11, r11",
        "jz 190f",
        "cmp dword ptr [r11 + {code_object_id}], 0",
        "je 190f",
        "mov rax, [rsp]",
        "190:",
        "mov [r10 + {req_caller}], r11",
        "mov [r10 + {req_caller_return_pc}], rax",
        "192:",
        ".if {windows}",
        "push rbp",
        "mov rbp, rsp",
        "sub rsp, 48",
        "mov rdx, rdi",
        "lea rcx, [rsp + 32]",
        "call {trampoline}",
        "mov rax, [rsp + 32]",
        "mov rdx, [rsp + 40]",
        "leave",
        "ret",
        ".else",
        "jmp {trampoline}",
        ".endif",
        ".if {apple}", ".alt_entry {publisher_end}", ".endif",
        ".global {publisher_end}", "{publisher_end}:",
        apple = const cfg!(target_vendor = "apple") as u8,
        windows = const cfg!(target_os = "windows") as u8,
        request = const std::mem::offset_of!(JitCtx, pending_call),
        undefined = const Value::UNDEFINED.to_abi_bits(),
        construct_bit = const super::NativeFrameFlags::CONSTRUCT.trailing_zeros(),
        req_flags = const REQUEST_FLAGS_OFFSET,
        req_callee = const std::mem::offset_of!(CallRequest, callee),
        req_receiver = const std::mem::offset_of!(CallRequest, receiver),
        req_new_target = const std::mem::offset_of!(CallRequest, new_target),
        req_arguments = const std::mem::offset_of!(CallRequest, arguments),
        req_argument_count = const std::mem::offset_of!(CallRequest, argument_count),
        req_initial = const std::mem::offset_of!(CallRequest, initial_registers),
        req_initial_count = const std::mem::offset_of!(CallRequest, initial_register_count),
        req_cold = const std::mem::offset_of!(CallRequest, cold),
        frame_cell = const std::mem::offset_of!(JitCtx,native_frame),
        code_object_id = const std::mem::offset_of!(super::Frame,code_object_id),
        req_caller = const REQUEST_CALLER_OFFSET,
        req_caller_return_pc = const REQUEST_CALLER_RETURN_PC_OFFSET,
        trampoline = sym call_trampoline,
        req_header = const std::mem::offset_of!(CallRequest, header),
        req_parameter_count = const std::mem::offset_of!(CallRequest, parameter_count),
        host_header_low = const (super::HOST_FRAME_REGISTER_COUNT as u32)
            | ((super::NativeFrameKind::Host as u32) << 16),
        publisher_end = sym costs::PUBLISHER_END,
        header_start = sym costs::HEADER_START,
        header_end = sym costs::HEADER_END,
    );
}

/// Enter a proved NativeFunction through the private actual-only JS convention;
/// see the AArch64 entry. On Windows the C completion pair returns through
/// memory, so every call takes the Host kernel there.
///
/// # Safety
/// The callee must be a NativeFunction and all private JS operands and the
/// complete initialized actual span must obey [`call_generic_entry`]'s ABI.
/// The original hardware return is transferred before any collecting boundary.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn call_native_entry(_ctx: *mut JitCtx) -> NativeResultPair {
    core::arch::naked_asm!(
        ".if {windows}",
        "jmp 8f",
        ".endif",
        "cmp rcx, {undefined}",
        "jne 8f",
        "cmp byte ptr [rsi + {kind_byte}], 0",
        "jne 8f",
        "cmp qword ptr [rdi + {pending_return_pc}], 0",
        "jne 8f",
        "lea rax, [rsp - {reserve}]",
        "cmp rax, [rdi + {stack_limit}]",
        "jb 8f",
        "mov ecx, r8d",
        "lea r8, [rsp + 8]",
        "mov r9, [rsp]",
        "jmp {direct}",
        "8:",
        "lea r9, [rip + {host}]",
        "jmp {publisher}",
        ".if {apple}", ".alt_entry {native_end}", ".endif",
        ".global {native_end}", "{native_end}:",
        apple = const cfg!(target_vendor = "apple") as u8,
        windows = const cfg!(target_os = "windows") as u8,
        undefined = const Value::UNDEFINED.to_abi_bits(),
        kind_byte = const crate::native_function::NATIVE_FUNCTION_KIND_BYTE,
        pending_return_pc = const std::mem::offset_of!(JitCtx, pending_call) + REQUEST_CALLER_RETURN_PC_OFFSET as usize,
        stack_limit = const std::mem::offset_of!(JitCtx, native_stack_limit),
        reserve = const NATIVE_EXIT_RESERVE,
        direct = sym crate::interp::native_entry::native_exit_entry,
        host = sym crate::interp::host_call::host_call_entry,
        publisher = sym call_request_entry,
        native_end = sym costs::NATIVE_END);
}

/// Largest actual count a native passes to [`call_from_native`]; a longer
/// span goes through the request mailbox, whose trampoline probes the stack.
pub(crate) const NATIVE_TO_JS_MAX_ARGUMENTS: usize = 64;

/// Call `callee` with `receiver` and the `count` values at `arguments` from
/// a native body, through the JavaScript call ABI of [`call_generic_entry`]
/// on the live context: the span is pushed on this stack and a compiled
/// current generation is entered directly, its prologue building the one
/// frame of the call; any other callee is classified as a generated call's
/// would be. Returns the completion as such a caller receives it, `Continue`
/// included.
///
/// # Safety
/// `ctx` is the live context of the running execution and its innermost
/// published record is not generated code (the callee's return address
/// points here). `arguments` holds `count` initialized values, at most
/// [`NATIVE_TO_JS_MAX_ARGUMENTS`], read before anything can collect.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn call_from_native(
    _ctx: *mut JitCtx,
    _callee: u64,
    _receiver: u64,
    _count: u32,
    _arguments: *const Value,
) -> NativeResultPair {
    core::arch::naked_asm!(
        "stp x29, x30, [sp, #-16]!",
        "mov x29, sp",
        "mov w9, w3",
        "add x10, x9, #1",
        "and x10, x10, #-2",
        "lsl x10, x10, #3",
        "sub sp, sp, x10",
        "mov x11, #0",
        "1:",
        "cmp x11, x9",
        "b.hs 2f",
        "ldr x12, [x4, x11, lsl #3]",
        "str x12, [sp, x11, lsl #3]",
        "add x11, x11, #1",
        "b 1b",
        "2:",
        "mov x3, #{undefined}",
        "mov x4, x9",
        "bl {generic}",
        "mov sp, x29",
        "ldp x29, x30, [sp], #16",
        "ret",
        undefined = const Value::UNDEFINED.to_abi_bits(),
        generic = sym call_generic_entry,
    );
}

/// [`call_from_native`] for the x86-64 System V convention; the span sits
/// above the return address, as the JavaScript call ABI expects.
///
/// # Safety
/// As on AArch64.
#[cfg(all(target_arch = "x86_64", not(target_os = "windows")))]
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn call_from_native(
    _ctx: *mut JitCtx,
    _callee: u64,
    _receiver: u64,
    _count: u32,
    _arguments: *const Value,
) -> NativeResultPair {
    core::arch::naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "mov r9d, ecx",
        "lea rax, [r9 + 1]",
        "and rax, -2",
        "shl rax, 3",
        "sub rsp, rax",
        "xor r10d, r10d",
        "1:",
        "cmp r10, r9",
        "jae 2f",
        "mov r11, [r8 + r10 * 8]",
        "mov [rsp + r10 * 8], r11",
        "inc r10",
        "jmp 1b",
        "2:",
        "mov rcx, {undefined}",
        "mov r8, r9",
        "call {generic}",
        "mov rsp, rbp",
        "pop rbp",
        "ret",
        undefined = const Value::UNDEFINED.to_abi_bits(),
        generic = sym call_generic_entry,
    );
}

/// The AArch64 trampoline body; only host-entry address materialization
/// differs between object formats.
#[cfg(target_arch = "aarch64")]
macro_rules! arm64_call_trampoline {
    ($host_page:literal, $host_offset:literal, $interp_page:literal, $interp_offset:literal) => {
        core::arch::naked_asm!(
            "stp x29, x30, [sp, #-{frame_bytes}]!",
            "mov x29, sp",
            "stp x19, x20, [sp, #16]",
            "stp x21, x22, [sp, #32]",
            "stp x23, x24, [sp, #48]",
            "stp x25, x26, [sp, #64]",
            "stp x27, x28, [sp, #80]",
            "mov x19, x0",
            "mov x25, #0",
            "ldrb w9, [x19, #{request_flags}]",
            "tbz w9, #7, 10f",
            // A tier request resumes the published frame with its entry.
            "ldr x25, [x19, #{frame_cell}]",
            "cbz x25, 90f",
            "mov x20, x25",
            "ldr x21, [x25, #{caller}]",
            "ldr x22, [x19, #{request}]",
            "cbz x22, 90f",
            "mov x24, #0",
            "mov w23, #{resume_frame}",
            "mov x0, #{undefined}",
            "mov x1, #0",
            "b 40f",
            // ---- Classification. Nothing below allocates before the copy.
            "10:",
            ".if {apple}", ".alt_entry {classifier}", ".endif",
            ".global {classifier}", "{classifier}:",
            "add x9, x19, #{request}",
            "mov x26, #0",
            "mov x27, #0",
            "ldr x28, [x9, #{req_callee}]",
            "ldr x22, [x9]",
            "cbnz x22, 12f",
            "ldrb w15, [x9, #{req_flags}]",
            "mov x10, x28",
            "mov x11, #0",
            "ldr x16, [x19, #{depth_limit}]",
            "60:",
            "and x12, x10, #0xffff",
            "cmp x12, #{fid_tag}",
            "b.ne 61f",
            "tst x10, #{number_tag}",
            "b.ne 61f",
            "ubfx x12, x10, #16, #32",
            "mov w14, #0",
            "b 70f",
            "61:",
            "cbz x10, 80f",
            "tst x10, #{number_tag}",
            "b.ne 80f",
            "tst x10, #{other_tag}",
            "b.ne 80f",
            "ldrb w12, [x10]",
            "cmp w12, #{closure_tag}",
            "b.eq 62f",
            "cmp w12, #{bound_tag}",
            "b.eq 63f",
            "cmp w12, #{class_tag}",
            "b.eq 64f",
            "cmp w12, #{native_tag}",
            "b.eq 81f",
            "cmp w12, #{proxy_tag}",
            "b.eq 82f",
            "b 80f",
            "62:",
            "ldr w12, [x10, #{closure_fid}]",
            "ldr w14, [x10, #{closure_flags}]",
            "b 70f",
            // Bound wrapper: count its prefix, apply its receiver rule, unwrap.
            "63:",
            "add x11, x11, #1",
            "cmp x11, x16",
            "b.hi 91f",
            "ldr w12, [x10, #{bound_args}]",
            "cbz w12, 65f",
            "and x13, x10, #0xffffffff00000000",
            "orr x13, x13, x12",
            "ldr w12, [x13, #{slab_len}]",
            "add x27, x27, x12",
            "65:",
            "tbnz w15, #{construct_bit}, 66f",
            "ldr x12, [x10, #{bound_this}]",
            "str x12, [x9, #{req_receiver}]",
            "b 67f",
            "66:",
            "ldr x12, [x9, #{req_new_target}]",
            "cmp x12, x10",
            "b.ne 67f",
            "ldr x12, [x10, #{bound_target}]",
            "str x12, [x9, #{req_new_target}]",
            "67:",
            "ldr x10, [x10, #{bound_target}]",
            "b 60b",
            // Class wrapper: construct enters its constructor; call throws.
            "64:",
            "tbz w15, #{construct_bit}, 83f",
            "ldr x10, [x10, #{class_ctor}]",
            "b 60b",
            // Bytecode function: w12 id, x10 SELF, w14 closure call flags.
            "70:",
            "ldr x13, [x19, #{thread}]",
            "ldr x17, [x13, #{thread_registry}]",
            "cbz x17, 90f",
            "ldr x16, [x17, #{registry_count}]",
            "cmp x12, x16",
            "b.hs 90f",
            "ldr x16, [x17, #{registry_entries}]",
            "ldr x13, [x16, x12, lsl #3]",
            "cbz x13, 90f",
            "ldr w16, [x13, #{cell_call_flags}]",
            "tbz w15, #{construct_bit}, 140f",
            "tbz w16, #{constructible_bit}, 84f",
            // A compiled current generation builds its own frame: enter it
            // through the JavaScript call ABI with only the actual span.
            "140:",
            "ldr x0, [x9, #{req_caller_return_pc}]",
            "cbz x0, 194f",
            "ldr x0, [x9, #{req_caller}]",
            "ldr x1, [x19, #{frame_cell}]",
            "cmp x0, x1",
            "b.ne 90f",
            "194:",
            "tbnz w16, #{suspendable_bit}, 71f",
            "ldar x17, [x13]",
            "ldr x0, [x17, #{generation_code_object}]",
            "cbz x0, 71f",
            "ldr x22, [x17]",
            "cbz x22, 90f",
            "mov x24, x17",
            "mov x26, x10",
            "ldr w14, [x9, #{req_argument_count}]",
            "ldr x23, [x9, #{req_arguments}]",
            "cbz w14, 141f",
            "cbz x23, 90f",
            "141:",
            "add x21, x14, x27",
            "lsl x2, x21, #3",
            "add x2, x2, #15",
            "and x2, x2, #-16",
            "mov x3, sp",
            "subs x20, x3, x2",
            "b.lo 91f",
            "ldr x4, [x19, #{stack_limit}]",
            "cmp x20, x4",
            "b.lo 91f",
            "142:",
            "sub x4, x3, #4096",
            "cmp x4, x20",
            "b.ls 143f",
            "str xzr, [x4]",
            "mov x3, x4",
            "b 142b",
            "143:",
            "mov sp, x20",
            // The caller's span follows every bound prefix.
            "add x13, x20, x27, lsl #3",
            "mov x12, #0",
            "144:",
            "cmp x12, x14",
            "b.hs 145f",
            "ldr x11, [x23, x12, lsl #3]",
            "str x11, [x13, x12, lsl #3]",
            "add x12, x12, #1",
            "b 144b",
            "145:",
            "mov x13, x20",
            "mov x1, x27",
            "mov x2, x28",
            "bl 160f",
            "mov x0, x19",
            "mov x1, x26",
            "ldr x2, [x19, #{request_receiver}]",
            "ldr x3, [x19, #{request_new_target}]",
            "mov x4, x21",
            "orr x8, x24, #1",
            "blr x22",
            "cmp x1, #{continue_status}",
            "b.ne 99f",
            // The callee retired its record for a tail call it staged:
            // classify that request in its place.
            "mov sp, x29",
            "b 10b",
            // Interpreter destination: bind the receiver for this frame.
            "71:",
            "tbnz w15, #{construct_bit}, 75f",
            "tbz w14, #{closure_bound_this_bit}, 72f",
            "ldr x17, [x10, #{closure_bound_this}]",
            "str x17, [x9, #{req_receiver}]",
            "tbz w14, #{closure_bound_new_target_bit}, 78f",
            "ldr x17, [x10, #{closure_bound_new_target}]",
            "str x17, [x9, #{req_new_target}]",
            "b 78f",
            "72:",
            "tbnz w16, #{no_conversion_bit}, 78f",
            "ldr x17, [x9, #{req_receiver}]",
            "cmp x17, #{undefined}",
            "b.eq 73f",
            "cmp x17, #{null}",
            "b.eq 73f",
            "and x0, x17, #0xffff",
            "cmp x0, #{fid_tag}",
            "b.ne 74f",
            "tst x17, #{number_tag}",
            "b.eq 78f",
            "74:",
            "tst x17, #{number_tag}",
            "b.ne 76f",
            "tst x17, #{other_tag}",
            "b.ne 76f",
            "ldrb w0, [x17]",
            "cmp w0, #{string_tag}",
            "b.eq 76f",
            "cmp w0, #{symbol_tag}",
            "b.eq 76f",
            "cmp w0, #{bigint_tag}",
            "b.eq 76f",
            "b 78f",
            "76:",
            "mov x26, #1",
            "b 78f",
            "73:",
            "ldr w0, [x13, #{cell_realm}]",
            "ldr x1, [x19, #{thread}]",
            "ldr x1, [x1, #{thread_active_realm}]",
            "ldr w1, [x1]",
            "cmp w0, w1",
            "b.ne 76b",
            "ldr x1, [x19, #{global_this}]",
            "ldr w1, [x1]",
            "ldr x0, [x19, #{thread}]",
            "ldr x0, [x0, #{thread_cage}]",
            "orr x1, x0, x1",
            "str x1, [x9, #{req_receiver}]",
            "b 78f",
            "75:",
            "tbz w16, #{derived_bit}, 77f",
            "mov x17, #{hole}",
            "str x17, [x9, #{req_receiver}]",
            "orr w15, w15, #{derived_flag}",
            "b 78f",
            // A base constructor creates its receiver on the published frame
            // unless the caller allocated it.
            "77:",
            "ldr x17, [x9, #{req_receiver}]",
            "cmp x17, #{undefined}",
            "b.ne 78f",
            "mov x26, #1",
            // The permanent interpreter destination of the function.
            "78:",
            "add x17, x13, #{cell_interpreter}",
            $interp_page,
            $interp_offset,
            "ldp x0, x1, [x17, #{generation_header}]",
            "mov w2, #{request_frame_flags}",
            "and w2, w2, w15",
            "orr x1, x1, x2, lsl #24",
            "stp x0, x1, [x9, #{req_header}]",
            "ldrh w0, [x13, #{cell_param_count}]",
            "str w0, [x9, #{req_parameter_count}]",
            "str x10, [x9, #{req_callee}]",
            "str x22, [x9]",
            "b 12f",
            // Host frame: w12 selects the host body; SELF is the callee.
            "80:",
            "mov w12, #{host_other}",
            "b 85f",
            "81:",
            "mov w12, #{host_native}",
            "b 85f",
            "82:",
            "mov w12, #{host_proxy}",
            "b 85f",
            "83:",
            "mov w12, #{host_class_call}",
            "b 85f",
            "84:",
            "mov w12, #{host_not_constructor}",
            "85:",
            $host_page,
            $host_offset,
            "mov w0, w12",
            "mov w2, #{request_frame_flags}",
            "and w2, w2, w15",
            "mov x1, #{host_registers}",
            "movk x1, #{host_kind}, lsl #16",
            "orr x1, x1, x2, lsl #24",
            "stp x0, x1, [x9, #{req_header}]",
            "str wzr, [x9, #{req_parameter_count}]",
            "str x10, [x9, #{req_callee}]",
            "str x22, [x9]",
            // ---- Reservation of an interpreter or host frame.
            "12:",
            ".if {apple}", ".alt_entry {reservation}", ".endif",
            ".global {reservation}", "{reservation}:",
            "ldr x21, [x19, #{frame_cell}]",
            "ldr x11, [x9, #{req_caller_return_pc}]",
            "cbz x11, 193f",
            "ldr x11, [x9, #{req_caller}]",
            "cmp x11, x21",
            "b.ne 90f",
            "193:",
            "ldrh w14, [x9, #{req_register_count}]",
            "ldr w24, [x9, #{req_argument_count}]",
            "ldr w15, [x9, #{req_parameter_count}]",
            "cmp w15, w14",
            "b.hi 90f",
            "ldr x23, [x9, #{req_arguments}]",
            "cbz w24, 21f",
            "cbz x23, 90f",
            "21:",
            "ldr w12, [x9, #{req_initial_count}]",
            "cmp w12, w14",
            "b.hi 90f",
            "cbz w12, 24f",
            "ldr x10, [x9, #{req_initial}]",
            "cbz x10, 90f",
            "24:",
            "add x24, x24, x27",
            "add x10, x14, x24",
            "lsl x10, x10, #3",
            "add x10, x10, #{frame_size}",
            "add x10, x10, #15",
            "and x10, x10, #-16",
            "mov x11, sp",
            "subs x20, x11, x10",
            "b.lo 91f",
            "ldr x12, [x19, #{stack_limit}]",
            "cmp x20, x12",
            "b.lo 91f",
            // Probe each intervening page before moving SP past a guard page.
            "22:",
            "sub x12, x11, #4096",
            "cmp x12, x20",
            "b.ls 23f",
            "str xzr, [x12]",
            "mov x11, x12",
            "b 22b",
            "23:",
            "mov sp, x20",
            "ldp x10, x11, [x9, #{req_header}]",
            "bic x11, x11, #{tail_header_mask}",
            "stp x10, x11, [x20]",
            // Registers, then the actual window, follow the record.
            "add x10, x20, #{frame_size}",
            "stp x10, x14, [x20, #{registers}]",
            "ldp x11, x12, [x9, #{req_receiver}]",
            "stp x11, x12, [x20, #{this}]",
            "ldr x11, [x9, #{req_callee}]",
            "ldr w12, [x9, #{req_arguments_object}]",
            "orr x12, x24, x12, lsl #32",
            "stp x11, x12, [x20, #{self_value}]",
            "add x13, x10, x14, lsl #3",
            "stp x13, x21, [x20, #{actuals}]",
            "ldr x11, [x9, #{req_caller_return_pc}]",
            "cmp x11, #0",
            "csinc x11, x11, xzr, ne",
            "str x11, [x20, #{caller_return_pc}]",
            "stp xzr, xzr, [x9, #{req_caller}]",
            "mov x11, #-4294967296",
            "stp x11, xzr, [x20, #{depth}]",
            "ldur x11, [x9, #{req_return_destination}]",
            "str x11, [x20, #{continuation}]",
            "ldr x11, [x9, #{req_construct_layout}]",
            "str x11, [x20, #{construct_layout}]",
            "ldr x12, [x9, #{req_construct_receiver}]",
            "str x12, [x20, #{construct_receiver}]",
            "ldr x12, [x9, #{req_super_origin}]",
            "str x12, [x20, #{super_origin}]",
            "str xzr, [x9, #{req_super_origin}]",
            "str xzr, [x9, #{req_construct_layout}]",
            "mov x12, #{undefined}",
            "str x12, [x9, #{req_construct_receiver}]",
            // The caller's span follows every bound prefix in the actual window.
            "sub x0, x24, x27",
            "add x1, x13, x27, lsl #3",
            "mov x12, #0",
            "32:",
            "cmp x12, x0",
            "b.hs 33f",
            "ldr x11, [x23, x12, lsl #3]",
            "str x11, [x1, x12, lsl #3]",
            "add x12, x12, #1",
            "b 32b",
            "33:",
            "mov x1, x27",
            "mov x2, x28",
            "bl 160f",
            // One register cursor across restored slots, supplied formals and scratch.
            "ldr x11, [x9, #{req_initial}]",
            "ldr w0, [x9, #{req_initial_count}]",
            "mov x12, #0",
            "30:",
            "cmp x12, x0",
            "b.hs 125f",
            "ldr x1, [x11, x12, lsl #3]",
            "str x1, [x10, x12, lsl #3]",
            "add x12, x12, #1",
            "b 30b",
            "125:",
            "cmp x12, x15",
            "b.hs 34f",
            "cmp x12, x24",
            "b.hs 34f",
            "ldr x11, [x13, x12, lsl #3]",
            "str x11, [x10, x12, lsl #3]",
            "add x12, x12, #1",
            "b 125b",
            "34:",
            "mov x11, #{undefined}",
            "35:",
            "cmp x12, x14",
            "b.hs 36f",
            "str x11, [x10, x12, lsl #3]",
            "add x12, x12, #1",
            "b 35b",
            "36:",
            "str x20, [x19, #{frame_cell}]",
            // Receiver conversion or creation runs on the published frame.
            "tbz x26, #0, 37f",
            "mov x0, x19",
            "bl {prepare}",
            "cbnz x1, 50f",
            "37:",
            "mov x24, #0",
            "mov w23, #{new_frame}",
            "mov x0, #{undefined}",
            "mov x1, #0",
            "40:",
            ".if {apple}", ".alt_entry {invoke}", ".endif",
            ".global {invoke}", "{invoke}:",
            "stp x0, x1, [x19, #{completion}]",
            "str w23, [x19, #{completion_destination}]",
            "mov x0, x19",
            "blr x22",
            "cbz x24, 41f",
            "mov x22, x24",
            "mov x24, #0",
            "str w26, [x19, #{completion_generation}]",
            "b 40b",
            "41:",
            "cmp x1, #{continue_status}",
            "b.eq 45f",
            "cbz x1, 48f",
            "cmp x1, #{throw_status}",
            "b.eq 50f",
            "cmp x1, #{overflow_status}",
            "b.ne 88f",
            "cbz x0, 50f",
            "b 89f",
            "88:",
            "cmp x1, #{fatal_status}",
            "b.ne 89f",
            "cmp x0, #{undefined}",
            "b.eq 50f",
            "b 89f",
            // [[Construct]] completion of an interpreter frame.
            "48:",
            "cbnz x25, 50f",
            "ldrb w9, [x20, #{flags}]",
            "tbz w9, #{construct_bit}, 50f",
            "ldrb w10, [x20, #{kind}]",
            "cmp w10, #{host_kind}",
            "b.eq 50f",
            "and x10, x0, #0xffff",
            "cmp x10, #{fid_tag}",
            "b.ne 126f",
            "tst x0, #{number_tag}",
            "b.eq 50f",
            "126:",
            "tst x0, #{number_tag}",
            "b.ne 127f",
            "tst x0, #{other_tag}",
            "b.ne 127f",
            "ldrb w10, [x0]",
            "cmp w10, #{string_tag}",
            "b.eq 127f",
            "cmp w10, #{symbol_tag}",
            "b.eq 127f",
            "cmp w10, #{bigint_tag}",
            "b.ne 50f",
            "127:",
            "tbnz w9, #{derived_bit_frame}, 128f",
            "ldr x0, [x20, #{this}]",
            "b 50f",
            "128:",
            "mov x1, x0",
            "mov x0, x19",
            "bl {derived_result}",
            "b 50f",
            "45:",
            "cbnz x0, 89f",
            "ldrb w9, [x19, #{request_flags}]",
            "tbnz w9, #7, 47f",
            "tbnz w9, #6, 46f",
            "ldr w23, [x19, #{request_return_destination}]",
            "mov x0, x19",
            "bl {trampoline}",
            "b 40b",
            "47:",
            "ldr x9, [x19, #{request}]",
            "cbz x9, 89f",
            "mov x24, x22",
            "ldr w26, [x20, #{code_object_id}]",
            "mov x22, x9",
            "mov w23, #{tier_return}",
            "mov x0, #{undefined}",
            "mov x1, #0",
            "b 40b",
            // A tail call replaces the frame in place, unless this entry
            // only resumed a record whose native frame belongs to a
            // generated caller: that owner retires it and its own caller
            // enters the request.
            "46:",
            "cbnz x25, 49f",
            "str x21, [x19, #{frame_cell}]",
            "mov sp, x29",
            "b 10b",
            "49:",
            "mov x0, #0",
            "mov x1, #{continue_status}",
            "b 50f",
            "89:",
            "mov x0, #{undefined}",
            "mov x1, #{fatal_status}",
            "50:",
            "cbnz x25, 51f",
            "ldr w9, [x20, #{construct_layout}]",
            "ldr x10, [x20, #{super_origin}]",
            "orr x9, x9, x10",
            "cbz x9, 51f",
            "cmp x1, #{continue_status}",
            "b.eq 51f",
            "sub sp, sp, #16",
            "stp x0, x1, [sp]",
            "mov x1, sp",
            "mov x0, x19",
            "bl {constructor_terminal}",
            "add sp, sp, #16",
            "51:",
            "cmp x25, #0",
            "csel x9, x25, x21, ne",
            "str x9, [x19, #{frame_cell}]",
            "b 99f",
            "90:",
            "mov x0, x19",
            "bl {invalid_request}",
            "b 99f",
            "91:",
            "mov x0, x19",
            "bl {overflow}",
            "99:",
            "mov sp, x29",
            "ldp x19, x20, [sp, #16]",
            "ldp x21, x22, [sp, #32]",
            "ldp x23, x24, [sp, #48]",
            "ldp x25, x26, [sp, #64]",
            "ldp x27, x28, [sp, #80]",
            "ldp x29, x30, [sp], #{frame_bytes}",
            "ret",
            // Leaf: copy the bound prefixes of `x1` actuals in front of each
            // other into the span at `x13`, from the outer wrapper `x2` in.
            // Clobbers x1-x6 and x8.
            "160:",
            "cbz x1, 164f",
            "ldr w3, [x2, #{bound_args}]",
            "cbz w3, 163f",
            "and x4, x2, #0xffffffff00000000",
            "orr x4, x4, x3",
            "ldr w5, [x4, #{slab_len}]",
            "sub x1, x1, x5",
            "add x4, x4, #{slab_values}",
            "mov x6, #0",
            "161:",
            "cmp x6, x5",
            "b.hs 163f",
            "ldr x3, [x4, x6, lsl #3]",
            "add x8, x1, x6",
            "str x3, [x13, x8, lsl #3]",
            "add x6, x6, #1",
            "b 161b",
            "163:",
            "ldr x2, [x2, #{bound_target}]",
            "b 160b",
            "164:",
            "ret",
            ".if {apple}", ".alt_entry {trampoline_end}", ".endif",
            ".global {trampoline_end}", "{trampoline_end}:",
            apple = const cfg!(target_vendor = "apple") as u8,
            request = const std::mem::offset_of!(JitCtx, pending_call),
            request_receiver = const std::mem::offset_of!(JitCtx, pending_call) + std::mem::offset_of!(CallRequest, receiver),
            request_new_target = const std::mem::offset_of!(JitCtx, pending_call) + std::mem::offset_of!(CallRequest, new_target),
            completion = const std::mem::offset_of!(JitCtx, completion),
            completion_generation = const std::mem::offset_of!(JitCtx, completion_generation),
            completion_destination = const std::mem::offset_of!(JitCtx, completion_destination),
            new_frame = const NEW_FRAME_DESTINATION as i32,
            resume_frame = const RESUME_FRAME_DESTINATION as i32,
            tier_return = const TIER_COMPLETION_DESTINATION as i32,
            request_return_destination = const std::mem::offset_of!(JitCtx, pending_call) + std::mem::offset_of!(CallRequest, return_destination),
            request_flags = const std::mem::offset_of!(JitCtx, pending_call) + REQUEST_FLAGS_OFFSET,
            frame_cell = const std::mem::offset_of!(JitCtx, native_frame),
            depth_limit = const std::mem::offset_of!(JitCtx, generated_depth_limit),
            stack_limit = const std::mem::offset_of!(JitCtx, native_stack_limit),
            thread = const std::mem::offset_of!(JitCtx, thread),
            global_this = const std::mem::offset_of!(JitCtx, global_this_offset),
            frame_size = const std::mem::size_of::<super::Frame>(),
            flags = const std::mem::offset_of!(super::Frame, header) + std::mem::offset_of!(VmFrameHeader, flags),
            kind = const std::mem::offset_of!(super::Frame, header) + std::mem::offset_of!(VmFrameHeader, kind),
            code_object_id = const std::mem::offset_of!(super::Frame, code_object_id),
            registers = const std::mem::offset_of!(super::Frame, registers),
            this = const super::frame::NATIVE_FRAME_THIS_OFFSET,
            self_value = const super::frame::NATIVE_FRAME_SELF_OFFSET,
            actuals = const std::mem::offset_of!(super::Frame, actuals),
            caller = const std::mem::offset_of!(super::Frame, caller),
            caller_return_pc = const super::NATIVE_FRAME_CALLER_RETURN_PC_OFFSET,
            req_caller = const REQUEST_CALLER_OFFSET,
            req_caller_return_pc = const REQUEST_CALLER_RETURN_PC_OFFSET,
            depth = const std::mem::offset_of!(super::Frame, depth),
            continuation = const std::mem::offset_of!(super::Frame, return_destination),
            construct_layout = const super::NATIVE_FRAME_CONSTRUCT_LAYOUT_OFFSET,
            construct_receiver = const super::NATIVE_FRAME_CONSTRUCT_RECEIVER_OFFSET,
            req_construct_layout = const REQUEST_CONSTRUCT_LAYOUT_OFFSET,
            req_construct_receiver = const REQUEST_CONSTRUCT_RECEIVER_OFFSET,
            req_super_origin = const REQUEST_SUPER_ORIGIN_OFFSET,
            super_origin = const super::NATIVE_FRAME_SUPER_ORIGIN_OFFSET,
            tail_header_mask = const ((super::NativeFrameFlags::TAIL_CALL | super::NativeFrameFlags::TIER_ENTRY) as u64) << 24,
            req_header = const std::mem::offset_of!(CallRequest, header),
            req_flags = const REQUEST_FLAGS_OFFSET,
            req_register_count = const std::mem::offset_of!(CallRequest, header) + std::mem::offset_of!(VmFrameHeader, register_count),
            req_arguments = const std::mem::offset_of!(CallRequest, arguments),
            req_argument_count = const std::mem::offset_of!(CallRequest, argument_count),
            req_parameter_count = const std::mem::offset_of!(CallRequest, parameter_count),
            req_callee = const std::mem::offset_of!(CallRequest, callee),
            req_receiver = const std::mem::offset_of!(CallRequest, receiver),
            req_new_target = const std::mem::offset_of!(CallRequest, new_target),
            req_initial = const std::mem::offset_of!(CallRequest, initial_registers),
            req_initial_count = const std::mem::offset_of!(CallRequest, initial_register_count),
            req_return_destination = const std::mem::offset_of!(CallRequest, return_destination),
            req_arguments_object = const std::mem::offset_of!(CallRequest, arguments_object),
            thread_registry = const std::mem::offset_of!(super::VmThread, code_registry),
            thread_active_realm = const std::mem::offset_of!(super::VmThread, active_realm_cell),
            thread_cage = const std::mem::offset_of!(super::VmThread, cage_base),
            registry_entries = const std::mem::offset_of!(super::CodeRegistryView, function_entries),
            registry_count = const std::mem::offset_of!(super::CodeRegistryView, function_entry_count),
            cell_call_flags = const super::FUNCTION_ENTRY_CALL_FLAGS_OFFSET,
            cell_param_count = const super::FUNCTION_ENTRY_PARAM_COUNT_OFFSET,
            cell_realm = const super::FUNCTION_ENTRY_REALM_OFFSET,
            cell_interpreter = const super::FUNCTION_ENTRY_INTERPRETER_OFFSET,
            generation_header = const std::mem::offset_of!(super::CodeEntryCell, native_frame_header),
            generation_code_object = const std::mem::offset_of!(super::CodeEntryCell, code_object_id),
            frame_bytes = const ARM64_TRAMPOLINE_FRAME_BYTES,
            no_conversion_bit = const super::FUNCTION_CALL_NO_RECEIVER_CONVERSION.trailing_zeros(),
            derived_bit = const super::FUNCTION_CALL_DERIVED_CONSTRUCTOR.trailing_zeros(),
            constructible_bit = const super::FUNCTION_CALL_CONSTRUCTIBLE.trailing_zeros(),
            suspendable_bit = const super::FUNCTION_CALL_SUSPENDABLE.trailing_zeros(),
            construct_bit = const super::NativeFrameFlags::CONSTRUCT.trailing_zeros(),
            derived_bit_frame = const super::NativeFrameFlags::DERIVED_CONSTRUCTOR.trailing_zeros(),
            derived_flag = const super::NativeFrameFlags::DERIVED_CONSTRUCTOR,
            request_frame_flags = const REQUEST_FRAME_FLAGS,
            host_registers = const super::HOST_FRAME_REGISTER_COUNT,
            host_kind = const super::NativeFrameKind::Host as u8,
            host_native = const super::HostCallKind::Native as u32,
            host_proxy = const super::HostCallKind::Proxy as u32,
            host_other = const super::HostCallKind::Other as u32,
            host_class_call = const super::HostCallKind::ClassCall as u32,
            host_not_constructor = const super::HostCallKind::NotConstructor as u32,
            fid_tag = const crate::value::tag::FUNCTION_ID_TAG,
            number_tag = const crate::value::tag::NUMBER_TAG,
            other_tag = const crate::value::tag::OTHER_TAG,
            closure_tag = const crate::closure::JS_CLOSURE_BODY_TYPE_TAG,
            bound_tag = const crate::bound_function::BOUND_FUNCTION_BODY_TYPE_TAG,
            class_tag = const crate::class_constructor::CLASS_CONSTRUCTOR_BODY_TYPE_TAG,
            native_tag = const crate::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG,
            proxy_tag = const crate::proxy::PROXY_BODY_TYPE_TAG,
            string_tag = const crate::string::JS_STRING_BODY_TYPE_TAG,
            symbol_tag = const crate::symbol::SYMBOL_BODY_TYPE_TAG,
            bigint_tag = const crate::bigint::BIG_INT_BODY_TYPE_TAG,
            closure_fid = const BODY + crate::closure::CLOSURE_BODY_FUNCTION_ID_OFFSET,
            closure_flags = const BODY + crate::closure::CLOSURE_BODY_CALL_FLAGS_OFFSET,
            closure_bound_this = const BODY + crate::closure::CLOSURE_BODY_BOUND_THIS_OFFSET,
            closure_bound_new_target = const BODY + crate::closure::CLOSURE_BODY_BOUND_NEW_TARGET_OFFSET,
            closure_bound_this_bit = const crate::closure::CLOSURE_CALL_FLAG_BOUND_THIS.trailing_zeros(),
            closure_bound_new_target_bit = const crate::closure::CLOSURE_CALL_FLAG_BOUND_NEW_TARGET.trailing_zeros(),
            bound_target = const BODY + crate::bound_function::BOUND_FUNCTION_BODY_TARGET_OFFSET,
            bound_this = const BODY + crate::bound_function::BOUND_FUNCTION_BODY_THIS_OFFSET,
            bound_args = const BODY + crate::bound_function::BOUND_FUNCTION_BODY_ARGS_OFFSET,
            class_ctor = const BODY + crate::class_constructor::CLASS_CONSTRUCTOR_BODY_CTOR_OFFSET,
            slab_len = const BODY + crate::value_slab::VALUE_SLAB_LEN_OFFSET,
            slab_values = const BODY + crate::value_slab::VALUE_SLAB_VALUES_OFFSET,
            undefined = const Value::UNDEFINED.to_abi_bits(),
            null = const Value::NULL.to_abi_bits(),
            hole = const crate::value::tag::VALUE_HOLE,
            continue_status = const super::NativeResultStatus::Continue as u64,
            throw_status = const super::NativeResultStatus::Throw as u64,
            fatal_status = const super::NativeResultStatus::Fatal as u64,
            overflow_status = const super::NativeResultStatus::StackOverflow as u64,
            trampoline = sym call_trampoline,
            host_entry = sym crate::interp::host_call::host_call_entry,
            interp_entry = sym crate::activation_stack::interpreter_entry,
            prepare = sym crate::interp::host_call::prepare_activation,
            derived_result = sym crate::interp::host_call::derived_construct_result,
            constructor_terminal = sym crate::constructor_layout::constructor_terminal,
            overflow = sym call_stack_overflow,
            invalid_request = sym invalid_call_request,
            classifier = sym costs::CLASSIFIER,
            reservation = sym costs::RESERVATION,
            invoke = sym costs::INVOKE,
            trampoline_end = sym costs::TRAMPOLINE_END,

        )
    };
}
/// Invoke the context's pending call on the common JavaScript stack.
///
/// A request with a zero entry is classified first: bound wrappers are
/// unwrapped into the actual span, a class wrapper yields its constructor,
/// and bytecode functions select their current destination through the
/// function directory. A compiled generation is entered through the
/// JavaScript call ABI with only the actual span on this stack; its entry builds
/// and owns its frame. An interpreter destination and every other callee get
/// a frame built here. `Continue` from such a frame's body consumes another
/// request, invokes that child and resumes the same parent entry with
/// `ctx.completion`. All other execution statuses leave this extent. A request
/// with `TIER_ENTRY` resumes the already-published frame instead of reserving
/// a child. Its enclosing owner retains that frame through return.
///
/// # Safety
/// `ctx` and its services must remain exclusively owned for this call. The
/// request owns its caller-return association: generated callers publish the
/// actual return coordinate, while a Rust semantic helper publishes zero and
/// retains its active stamped root recipe. This entry never infers a generated
/// return from its own native C return address.
/// The request's entry must obey `JitEntry`, and its source arguments must remain
/// readable until copied. Entries must home their completion before any
/// safepoint and release cold frame state before returning. The context's
/// native frame cell must be registered with the collector for allocating
/// entries. The configured native-stack limit must leave room for error entry.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub unsafe extern "C" fn call_trampoline(_ctx: *mut JitCtx) -> NativeResultPair {
    #[cfg(target_vendor = "apple")]
    arm64_call_trampoline!(
        "adrp x22, {host_entry}@PAGE",
        "add x22, x22, {host_entry}@PAGEOFF",
        "adrp x22, {interp_entry}@PAGE",
        "add x22, x22, {interp_entry}@PAGEOFF"
    );
    #[cfg(not(target_vendor = "apple"))]
    arm64_call_trampoline!(
        "adrp x22, {host_entry}",
        "add x22, x22, :lo12:{host_entry}",
        "adrp x22, {interp_entry}",
        "add x22, x22, :lo12:{interp_entry}"
    );
}

/// Bytes of the AArch64 trampoline native frame: the `x29`/`x30` pair and
/// callee-saved `x19`–`x28`.
#[cfg(target_arch = "aarch64")]
pub const ARM64_TRAMPOLINE_FRAME_BYTES: u32 = 96;

/// Invoke the pending call using the x86-64 platform entry ABI.
///
/// # Safety
/// The request, classification, publication and entry requirements are
/// identical to the ARM64 implementation of `call_trampoline`.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn call_trampoline(_ctx: *mut JitCtx) -> NativeResultPair {
    // Locals below the saved registers: [rbp-64] completion destination,
    // [rbp-72] tier-entry frame, [rbp-80] saved generation, [rbp-88] bound
    // actual count, [rbp-96] callee chain head, [rbp-104] parent entry to
    // resume after a tier transfer, [rbp-112] activation-preparation flag or
    // the compiled callee, [rbp-120] the entered generation. Microsoft C also
    // saves xmm6–xmm15 at rbp-288 through rbp-128; private JS calls retain
    // their shared register convention and may clobber that complete FP bank.
    core::arch::naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "push rdi",
        "push rsi",
        "sub rsp, {fixed_locals}",
        ".if {windows}",
        "movdqu [rbp - 288], xmm6",
        "movdqu [rbp - 272], xmm7",
        "movdqu [rbp - 256], xmm8",
        "movdqu [rbp - 240], xmm9",
        "movdqu [rbp - 224], xmm10",
        "movdqu [rbp - 208], xmm11",
        "movdqu [rbp - 192], xmm12",
        "movdqu [rbp - 176], xmm13",
        "movdqu [rbp - 160], xmm14",
        "movdqu [rbp - 144], xmm15",
        ".endif",
        ".if {windows}",
        "mov r14, rcx", // C aggregate return destination.
        "mov r12, rdx",
        ".else",
        "mov r12, rdi",
        ".endif",
        "mov qword ptr [rbp - 72], 0",
        "test byte ptr [r12 + {request_flags}], 128",
        "jz 10f",
        // A tier request resumes the published frame with its entry.
        "mov rbx, [r12 + {frame_cell}]",
        "test rbx, rbx",
        "jz 90f",
        "mov [rbp - 72], rbx",
        "mov r13, [rbx + {caller}]",
        "mov r15, [r12 + {request}]",
        "test r15, r15",
        "jz 90f",
        "sub rsp, {call_area}",
        "mov qword ptr [rbp - 104], 0",
        "mov dword ptr [rbp - 64], {resume_frame}",
        "mov rax, {undefined}",
        "xor edx, edx",
        "jmp 40f",
        // ---- Classification. Nothing below allocates before the copy.
        "10:",
        ".if {apple}", ".alt_entry {classifier}", ".endif",
        ".global {classifier}", "{classifier}:",
        "lea r8, [r12 + {request}]",
        "mov qword ptr [rbp - 112], 0",
        "mov qword ptr [rbp - 88], 0",
        "mov rax, [r8 + {req_callee}]",
        "mov [rbp - 96], rax",
        "mov r15, [r8]",
        "test r15, r15",
        "jnz 12f",
        "movzx r9d, byte ptr [r8 + {req_flags}]",
        "mov r10, rax",
        "xor r11d, r11d",
        "60:",
        "mov eax, r10d",
        "and eax, 0xffff",
        "cmp eax, {fid_tag}",
        "jne 61f",
        "mov rax, {number_tag}",
        "test r10, rax",
        "jnz 61f",
        "mov rcx, r10",
        "shr rcx, 16",
        "mov ecx, ecx",
        "xor edx, edx",
        "jmp 70f",
        "61:",
        "test r10, r10",
        "jz 80f",
        "mov rax, {number_tag}",
        "test r10, rax",
        "jnz 80f",
        "test r10, {other_tag}",
        "jnz 80f",
        "movzx eax, byte ptr [r10]",
        "cmp eax, {closure_tag}",
        "je 62f",
        "cmp eax, {bound_tag}",
        "je 63f",
        "cmp eax, {class_tag}",
        "je 64f",
        "cmp eax, {native_tag}",
        "je 81f",
        "cmp eax, {proxy_tag}",
        "je 82f",
        "jmp 80f",
        "62:",
        "mov ecx, [r10 + {closure_fid}]",
        "mov edx, [r10 + {closure_flags}]",
        "jmp 70f",
        // Bound wrapper: count its prefix, apply its receiver rule, unwrap.
        "63:",
        "inc r11",
        "cmp r11, [r12 + {depth_limit}]",
        "ja 91f",
        "mov eax, [r10 + {bound_args}]",
        "test eax, eax",
        "jz 65f",
        "mov rcx, r10",
        "shr rcx, 32",
        "shl rcx, 32",
        "or rcx, rax",
        "mov eax, [rcx + {slab_len}]",
        "add [rbp - 88], rax",
        "65:",
        "test r9d, {construct_flag}",
        "jnz 66f",
        "mov rax, [r10 + {bound_this}]",
        "mov [r8 + {req_receiver}], rax",
        "jmp 67f",
        "66:",
        "mov rax, [r8 + {req_new_target}]",
        "cmp rax, r10",
        "jne 67f",
        "mov rax, [r10 + {bound_target}]",
        "mov [r8 + {req_new_target}], rax",
        "67:",
        "mov r10, [r10 + {bound_target}]",
        "jmp 60b",
        // Class wrapper: construct enters its constructor; call throws.
        "64:",
        "test r9d, {construct_flag}",
        "jz 83f",
        "mov r10, [r10 + {class_ctor}]",
        "jmp 60b",
        // Bytecode function: ecx id, r10 SELF, edx closure call flags.
        "70:",
        "mov rax, [r12 + {thread}]",
        "mov rsi, [rax + {thread_registry}]",
        "test rsi, rsi",
        "jz 90f",
        "cmp rcx, [rsi + {registry_count}]",
        "jae 90f",
        "mov rax, [rsi + {registry_entries}]",
        "mov rdi, [rax + rcx * 8]",
        "test rdi, rdi",
        "jz 90f",
        "mov r11d, [rdi + {cell_call_flags}]",
        "test r9d, {construct_flag}",
        "jz 140f",
        "test r11d, {constructible_flag}",
        "jz 84f",
        // A compiled current generation builds its own frame: enter it
        // through the JavaScript call ABI with only the actual span.
        "140:",
        "cmp qword ptr [r8 + {req_caller_return_pc}], 0",
        "je 194f",
        "mov rax, [r12 + {frame_cell}]",
        "cmp [r8 + {req_caller}], rax",
        "jne 90f",
        "194:",
        "test r11d, {suspendable_flag}",
        "jnz 71f",
        "mov rsi, [rdi]",
        "cmp qword ptr [rsi + {generation_code_object}], 0",
        "je 71f",
        "mov r15, [rsi]",
        "test r15, r15",
        "jz 90f",
        "mov [rbp - 120], rsi",
        "mov [rbp - 112], r10",
        "mov ecx, [r8 + {req_argument_count}]",
        "mov rsi, [r8 + {req_arguments}]",
        "test ecx, ecx",
        "jz 141f",
        "test rsi, rsi",
        "jz 90f",
        "141:",
        "mov r13, [rbp - 88]",
        "add r13, rcx",
        "lea rax, [r13 * 8 + 15]",
        "and rax, -16",
        "mov rdx, rsp",
        "sub rdx, rax",
        "jc 91f",
        "cmp rdx, [r12 + {stack_limit}]",
        "jb 91f",
        "mov rax, rsp",
        "142:",
        "sub rax, 4096",
        "cmp rax, rdx",
        "jbe 143f",
        "mov qword ptr [rax], 0",
        "jmp 142b",
        "143:",
        "mov rsp, rdx",
        // The caller's span follows every bound prefix.
        "mov rax, [rbp - 88]",
        "lea r8, [rsp + rax * 8]",
        "xor edx, edx",
        "144:",
        "cmp rdx, rcx",
        "jae 145f",
        "mov rax, [rsi + rdx * 8]",
        "mov [r8 + rdx * 8], rax",
        "inc rdx",
        "jmp 144b",
        "145:",
        "mov r8, rsp",
        "call 160f",
        "mov rdi, r12",
        "mov rsi, [rbp - 112]",
        "mov rdx, [r12 + {request_receiver}]",
        "mov rcx, [r12 + {request_new_target}]",
        "mov r8, r13",
        "mov r9, [rbp - 120]",
        "or r9, 1",
        "call r15",
        "cmp rdx, {continue_status}",
        "jne 99f",
        // The callee retired its record for a tail call it staged:
        // classify that request in its place.
        "lea rsp, [rbp - {fixed_frame}]",
        "jmp 10b",
        // Interpreter destination: bind the receiver for this frame.
        "71:",
        "test r9d, {construct_flag}",
        "jnz 75f",
        "test edx, {closure_bound_this_flag}",
        "jz 72f",
        "mov rax, [r10 + {closure_bound_this}]",
        "mov [r8 + {req_receiver}], rax",
        "test edx, {closure_bound_new_target_flag}",
        "jz 78f",
        "mov rax, [r10 + {closure_bound_new_target}]",
        "mov [r8 + {req_new_target}], rax",
        "jmp 78f",
        "72:",
        "test r11d, {no_conversion_flag}",
        "jnz 78f",
        "mov rax, [r8 + {req_receiver}]",
        "cmp rax, {undefined}",
        "je 73f",
        "cmp rax, {null}",
        "je 73f",
        "mov edx, eax",
        "and edx, 0xffff",
        "cmp edx, {fid_tag}",
        "jne 74f",
        "mov rdx, {number_tag}",
        "test rax, rdx",
        "jz 78f",
        "74:",
        "mov rdx, {number_tag}",
        "test rax, rdx",
        "jnz 76f",
        "test rax, {other_tag}",
        "jnz 76f",
        "movzx edx, byte ptr [rax]",
        "cmp edx, {string_tag}",
        "je 76f",
        "cmp edx, {symbol_tag}",
        "je 76f",
        "cmp edx, {bigint_tag}",
        "je 76f",
        "jmp 78f",
        "76:",
        "mov qword ptr [rbp - 112], 1",
        "jmp 78f",
        "73:",
        "mov eax, [rdi + {cell_realm}]",
        "mov rdx, [r12 + {thread}]",
        "mov rdx, [rdx + {thread_active_realm}]",
        "cmp eax, [rdx]",
        "jne 76b",
        "mov rdx, [r12 + {global_this}]",
        "mov eax, [rdx]",
        "mov rdx, [r12 + {thread}]",
        "or rax, [rdx + {thread_cage}]",
        "mov [r8 + {req_receiver}], rax",
        "jmp 78f",
        "75:",
        "test r11d, {derived_flag}",
        "jz 77f",
        "mov rax, {hole}",
        "mov [r8 + {req_receiver}], rax",
        "or r9d, {derived_frame_flag}",
        "jmp 78f",
        // A base constructor creates its receiver on the published frame
        // unless the caller allocated it.
        "77:",
        "mov rax, {undefined}",
        "cmp [r8 + {req_receiver}], rax",
        "jne 78f",
        "mov qword ptr [rbp - 112], 1",
        // The permanent interpreter destination of the function.
        "78:",
        "lea rsi, [rdi + {cell_interpreter}]",
        "lea r15, [rip + {interp_entry}]",
        "mov rax, [rsi + {generation_header}]",
        "mov [r8 + {req_header}], rax",
        "mov rax, [rsi + {generation_header} + 8]",
        "mov edx, r9d",
        "and edx, {request_frame_flags}",
        "shl rdx, 24",
        "or rax, rdx",
        "mov [r8 + {req_header} + 8], rax",
        "movzx eax, word ptr [rdi + {cell_param_count}]",
        "mov [r8 + {req_parameter_count}], eax",
        "mov [r8 + {req_callee}], r10",
        "mov [r8], r15",
        "jmp 12f",
        // Host frame: ecx selects the host body; SELF is the callee.
        "80:",
        "mov ecx, {host_other}",
        "jmp 85f",
        "81:",
        "mov ecx, {host_native}",
        "jmp 85f",
        "82:",
        "mov ecx, {host_proxy}",
        "jmp 85f",
        "83:",
        "mov ecx, {host_class_call}",
        "jmp 85f",
        "84:",
        "mov ecx, {host_not_constructor}",
        "85:",
        "lea r15, [rip + {host_entry}]",
        "mov eax, ecx",
        "mov [r8 + {req_header}], rax",
        "mov edx, r9d",
        "and edx, {request_frame_flags}",
        "shl rdx, 24",
        "or rdx, {host_header_low}",
        "mov [r8 + {req_header} + 8], rdx",
        "mov dword ptr [r8 + {req_parameter_count}], 0",
        "mov [r8 + {req_callee}], r10",
        "mov [r8], r15",
        // ---- Reservation of an interpreter or host frame.
        "12:",
        ".if {apple}", ".alt_entry {reservation}", ".endif",
        ".global {reservation}", "{reservation}:",
        "mov r13, [r12 + {frame_cell}]",
        "cmp qword ptr [r8 + {req_caller_return_pc}], 0",
        "je 193f",
        "cmp [r8 + {req_caller}], r13",
        "jne 90f",
        "193:",
        "movzx ecx, word ptr [r8 + {req_register_count}]",
        "mov r9d, [r8 + {req_argument_count}]",
        "mov r10d, [r8 + {req_parameter_count}]",
        "cmp r10d, ecx",
        "ja 90f",
        "mov rsi, [r8 + {req_arguments}]",
        "test r9d, r9d",
        "jz 21f",
        "test rsi, rsi",
        "jz 90f",
        "21:",
        "mov edx, [r8 + {req_initial_count}]",
        "cmp edx, ecx",
        "ja 90f",
        "test edx, edx",
        "jz 24f",
        "cmp qword ptr [r8 + {req_initial}], 0",
        "je 90f",
        "24:",
        "add r9, [rbp - 88]",
        "lea rax, [rcx + r9]",
        "lea rax, [rax * 8 + {frame_size} + {call_area} + 15]",
        "and rax, -16",
        "mov rbx, rsp",
        "sub rbx, rax",
        "jc 91f",
        "cmp rbx, [r12 + {stack_limit}]",
        "jb 91f",
        "mov rax, rsp",
        "22:",
        "sub rax, 4096",
        "cmp rax, rbx",
        "jbe 23f",
        "mov qword ptr [rax], 0",
        "jmp 22b",
        "23:",
        "mov rsp, rbx",
        "add rbx, {call_area}",
        "mov rax, [r8 + {req_header}]",
        "mov [rbx], rax",
        "mov rax, [r8 + {req_header} + 8]",
        "mov [rbx + 8], rax",
        "and byte ptr [rbx + {flags}], {persistent_flags}",
        // Registers, then the actual window, follow the record.
        "lea rdi, [rbx + {frame_size}]",
        "mov [rbx + {registers}], rdi",
        "mov [rbx + {registers} + 8], rcx",
        "mov rax, [r8 + {req_receiver}]",
        "mov [rbx + {this}], rax",
        "mov rax, [r8 + {req_new_target}]",
        "mov [rbx + {this} + 8], rax",
        "mov rax, [r8 + {req_callee}]",
        "mov [rbx + {self_value}], rax",
        "mov [rbx + {self_value} + 8], r9",
        "mov eax, [r8 + {req_arguments_object}]",
        "mov [rbx + {self_value} + 12], eax",
        "lea rax, [rdi + rcx * 8]",
        "mov [rbx + {actuals}], rax",
        "mov [rbx + {caller}], r13",
        "mov rax, [r8 + {req_caller_return_pc}]",
        "mov r11d, {no_caller_return_pc}",
        "test rax, rax",
        "cmovz rax, r11",
        "mov [rbx + {caller_return_pc}], rax",
        "mov qword ptr [r8 + {req_caller}], 0",
        "mov qword ptr [r8 + {req_caller_return_pc}], 0",
        "mov rax, [r8 + {req_construct_layout}]",
        "mov [rbx + {construct_layout}], rax",
        "mov rax, [r8 + {req_construct_receiver}]",
        "mov [rbx + {construct_receiver}], rax",
        "mov rax, [r8 + {req_super_origin}]",
        "mov [rbx + {super_origin}], rax",
        "mov qword ptr [r8 + {req_super_origin}], 0",
        "mov qword ptr [r8 + {req_construct_layout}], 0",
        "mov qword ptr [r8 + {req_construct_receiver}], {undefined}",
        "mov dword ptr [rbx + {depth}], 0",
        "mov dword ptr [rbx + {depth} + 4], -1",
        "mov qword ptr [rbx + {depth} + 8], 0",
        "mov rax, [r8 + {req_return_destination}]",
        "mov [rbx + {continuation}], rax",
        // The caller's span follows every bound prefix in the actual window.
        "lea r8, [rdi + rcx * 8]",
        "mov r10, r9",
        "sub r10, [rbp - 88]",
        "mov rax, [rbp - 88]",
        "lea r11, [r8 + rax * 8]",
        "xor edx, edx",
        "32:",
        "cmp rdx, r10",
        "jae 33f",
        "mov rax, [rsi + rdx * 8]",
        "mov [r11 + rdx * 8], rax",
        "inc rdx",
        "jmp 32b",
        "33:",
        "call 160f",
        // One register cursor across restored slots, supplied formals and scratch.
        "lea rsi, [r12 + {request}]",
        "mov rax, [rsi + {req_initial}]",
        "mov ecx, [rsi + {req_initial_count}]",
        "xor edx, edx",
        "30:",
        "cmp rdx, rcx",
        "jae 31f",
        "mov r10, [rax + rdx * 8]",
        "mov [rdi + rdx * 8], r10",
        "inc rdx",
        "jmp 30b",
        "31:",
        "mov r10d, [rsi + {req_parameter_count}]",
        "125:",
        "cmp rdx, r10",
        "jae 34f",
        "cmp rdx, r9",
        "jae 34f",
        "mov rax, [r8 + rdx * 8]",
        "mov [rdi + rdx * 8], rax",
        "inc rdx",
        "jmp 125b",
        "34:",
        "mov ecx, [rbx + {registers} + 8]",
        "mov rax, {undefined}",
        "35:",
        "cmp rdx, rcx",
        "jae 36f",
        "mov [rdi + rdx * 8], rax",
        "inc rdx",
        "jmp 35b",
        "36:",
        "mov [r12 + {frame_cell}], rbx",
        // Receiver conversion or creation runs on the published frame.
        "test qword ptr [rbp - 112], 1",
        "jz 37f",
        ".if {windows}",
        "lea rcx, [rsp + 32]",
        "mov rdx, r12",
        "call {prepare}",
        "mov rax, [rsp + 32]",
        "mov rdx, [rsp + 40]",
        ".else",
        "mov rdi, r12",
        "call {prepare}",
        ".endif",
        "test rdx, rdx",
        "jnz 50f",
        "37:",
        "mov qword ptr [rbp - 104], 0",
        "mov dword ptr [rbp - 64], {new_frame}",
        "mov rax, {undefined}",
        "xor edx, edx",
        "40:",
        ".if {apple}", ".alt_entry {invoke}", ".endif",
        ".global {invoke}", "{invoke}:",
        "mov [r12 + {completion}], rax",
        "mov [r12 + {completion} + 8], rdx",
        "mov ecx, [rbp - 64]",
        "mov [r12 + {completion_destination}], ecx",
        ".if {windows}",
        "lea rcx, [rsp + 32]",
        "mov rdx, r12",
        "call r15",
        "mov rax, [rsp + 32]",
        "mov rdx, [rsp + 40]",
        ".else",
        "mov rdi, r12",
        "call r15",
        ".endif",
        "cmp qword ptr [rbp - 104], 0",
        "je 41f",
        "mov r15, [rbp - 104]",
        "mov qword ptr [rbp - 104], 0",
        "mov ecx, [rbp - 80]",
        "mov [r12 + {completion_generation}], ecx",
        "jmp 40b",
        "41:",
        "cmp rdx, {continue_status}",
        "je 45f",
        "test rdx, rdx",
        "jz 48f",
        "cmp rdx, {throw_status}",
        "je 50f",
        "cmp rdx, {overflow_status}",
        "jne 88f",
        "test rax, rax",
        "jz 50f",
        "jmp 89f",
        "88:",
        "cmp rdx, {fatal_status}",
        "jne 89f",
        "cmp rax, {undefined}",
        "je 50f",
        "jmp 89f",
        // [[Construct]] completion of an interpreter frame.
        "48:",
        "cmp qword ptr [rbp - 72], 0",
        "jne 50f",
        "movzx ecx, byte ptr [rbx + {flags}]",
        "test ecx, {construct_flag}",
        "jz 50f",
        "cmp byte ptr [rbx + {kind}], {host_kind}",
        "je 50f",
        "mov r8d, eax",
        "and r8d, 0xffff",
        "cmp r8d, {fid_tag}",
        "jne 126f",
        "mov r8, {number_tag}",
        "test rax, r8",
        "jz 50f",
        "126:",
        "mov r8, {number_tag}",
        "test rax, r8",
        "jnz 127f",
        "test rax, {other_tag}",
        "jnz 127f",
        "movzx r8d, byte ptr [rax]",
        "cmp r8d, {string_tag}",
        "je 127f",
        "cmp r8d, {symbol_tag}",
        "je 127f",
        "cmp r8d, {bigint_tag}",
        "jne 50f",
        "127:",
        "test ecx, {derived_frame_flag}",
        "jnz 128f",
        "mov rax, [rbx + {this}]",
        "jmp 50f",
        "128:",
        ".if {windows}",
        "mov r8, rax",
        "lea rcx, [rsp + 32]",
        "mov rdx, r12",
        "call {derived_result}",
        "mov rax, [rsp + 32]",
        "mov rdx, [rsp + 40]",
        ".else",
        "mov rsi, rax",
        "mov rdi, r12",
        "call {derived_result}",
        ".endif",
        "jmp 50f",
        "45:",
        "test rax, rax",
        "jnz 89f",
        "test byte ptr [r12 + {request_flags}], 128",
        "jnz 47f",
        "test byte ptr [r12 + {request_flags}], 64",
        "jnz 46f",
        "mov eax, [r12 + {request_return_destination}]",
        "mov [rbp - 64], eax",
        ".if {windows}",
        "lea rcx, [rsp + 32]",
        "mov rdx, r12",
        "call {trampoline}",
        "mov rax, [rsp + 32]",
        "mov rdx, [rsp + 40]",
        ".else",
        "mov rdi, r12",
        "call {trampoline}",
        ".endif",
        "jmp 40b",
        "47:",
        "mov r8, [r12 + {request}]",
        "test r8, r8",
        "jz 89f",
        "mov [rbp - 104], r15",
        "mov eax, [rbx + {code_object_id}]",
        "mov [rbp - 80], eax",
        "mov r15, r8",
        "mov dword ptr [rbp - 64], {tier_return}",
        "mov rax, {undefined}",
        "xor edx, edx",
        "jmp 40b",
        // A tail call replaces the frame in place, unless this entry only
        // resumed a record whose native frame belongs to a generated caller:
        // that owner retires it and its own caller enters the request.
        "46:",
        "cmp qword ptr [rbp - 72], 0",
        "jne 49f",
        "mov [r12 + {frame_cell}], r13",
        "lea rsp, [rbp - {fixed_frame}]",
        "jmp 10b",
        "49:",
        "xor eax, eax",
        "mov edx, {continue_status}",
        "jmp 50f",
        "89:",
        "mov rax, {undefined}",
        "mov edx, {fatal_status}",
        "50:",
        "cmp qword ptr [rbp - 72], 0",
        "jne 51f",
        "cmp dword ptr [rbx + {construct_layout}], 0",
        "jne 52f",
        "cmp qword ptr [rbx + {super_origin}], 0",
        "je 51f",
        "52:",
        "cmp rdx, {continue_status}",
        "je 51f",
        "sub rsp, 16",
        "mov [rsp], rax",
        "mov [rsp + 8], rdx",
        ".if {windows}",
        "mov r8, rsp",
        "mov rdx, r12",
        "sub rsp, 48",
        "lea rcx, [rsp + 32]",
        "call {constructor_terminal}",
        "mov rax, [rsp + 32]",
        "mov rdx, [rsp + 40]",
        "add rsp, 48",
        ".else",
        "mov rsi, rsp",
        "mov rdi, r12",
        "call {constructor_terminal}",
        ".endif",
        "add rsp, 16",
        "51:",
        "mov rcx, [rbp - 72]",
        "test rcx, rcx",
        "cmovz rcx, r13",
        "mov [r12 + {frame_cell}], rcx",
        "jmp 99f",
        "90:",
        ".if {windows}",
        "sub rsp, {call_area}",
        "lea rcx, [rsp + 32]",
        "mov rdx, r12",
        "call {invalid_request}",
        "mov rax, [rsp + 32]",
        "mov rdx, [rsp + 40]",
        ".else",
        "mov rdi, r12",
        "call {invalid_request}",
        ".endif",
        "jmp 99f",
        "91:",
        ".if {windows}",
        "lea rsp, [rbp - {fixed_frame} - {call_area}]",
        "lea rcx, [rsp + 32]",
        "mov rdx, r12",
        "call {overflow}",
        "mov rax, [rsp + 32]",
        "mov rdx, [rsp + 40]",
        ".else",
        "mov rdi, r12",
        "call {overflow}",
        ".endif",
        "99:",
        ".if {windows}",
        "mov [r14], rax",
        "mov [r14 + 8], rdx",
        "mov rax, r14",
        "movdqu xmm6, [rbp - 288]",
        "movdqu xmm7, [rbp - 272]",
        "movdqu xmm8, [rbp - 256]",
        "movdqu xmm9, [rbp - 240]",
        "movdqu xmm10, [rbp - 224]",
        "movdqu xmm11, [rbp - 208]",
        "movdqu xmm12, [rbp - 192]",
        "movdqu xmm13, [rbp - 176]",
        "movdqu xmm14, [rbp - 160]",
        "movdqu xmm15, [rbp - 144]",
        ".endif",
        "lea rsp, [rbp - 56]",
        "pop rsi",
        "pop rdi",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        // Leaf: copy the bound prefixes of `[rbp - 88]` actuals in front of
        // each other into the span at `r8`, from the outer wrapper
        // `[rbp - 96]` in. Clobbers rax, rcx, rdx, r10 and r11.
        "160:",
        "mov r11, [rbp - 88]",
        "mov r10, [rbp - 96]",
        "161:",
        "test r11, r11",
        "jz 164f",
        "mov eax, [r10 + {bound_args}]",
        "test eax, eax",
        "jz 163f",
        "mov rcx, r10",
        "shr rcx, 32",
        "shl rcx, 32",
        "or rax, rcx",
        "mov ecx, [rax + {slab_len}]",
        "sub r11, rcx",
        "add rax, {slab_values}",
        "lea rdx, [r8 + r11 * 8]",
        "162:",
        "test rcx, rcx",
        "jz 163f",
        "dec rcx",
        "push qword ptr [rax + rcx * 8]",
        "pop qword ptr [rdx + rcx * 8]",
        "jmp 162b",
        "163:",
        "mov r10, [r10 + {bound_target}]",
        "jmp 161b",
        "164:",
        "ret",
        ".if {apple}", ".alt_entry {trampoline_end}", ".endif",
        ".global {trampoline_end}", "{trampoline_end}:",
        apple = const cfg!(target_vendor = "apple") as u8,
        windows = const cfg!(target_os = "windows") as u8,
        fixed_locals = const if cfg!(target_os = "windows") { 232 } else { 72 },
        fixed_frame = const if cfg!(target_os = "windows") { 288 } else { 128 },
        call_area = const if cfg!(target_os = "windows") { 48 } else { 0 },
        request = const std::mem::offset_of!(JitCtx, pending_call),
        request_receiver = const std::mem::offset_of!(JitCtx, pending_call) + std::mem::offset_of!(CallRequest, receiver),
        request_new_target = const std::mem::offset_of!(JitCtx, pending_call) + std::mem::offset_of!(CallRequest, new_target),
        completion = const std::mem::offset_of!(JitCtx, completion),
        completion_generation = const std::mem::offset_of!(JitCtx, completion_generation),
        completion_destination = const std::mem::offset_of!(JitCtx, completion_destination),
        new_frame = const NEW_FRAME_DESTINATION as i32,
        resume_frame = const RESUME_FRAME_DESTINATION as i32,
        tier_return = const TIER_COMPLETION_DESTINATION as i32,
        request_return_destination = const std::mem::offset_of!(JitCtx, pending_call) + std::mem::offset_of!(CallRequest, return_destination),
        request_flags = const std::mem::offset_of!(JitCtx, pending_call) + REQUEST_FLAGS_OFFSET,
        frame_cell = const std::mem::offset_of!(JitCtx, native_frame),
        depth_limit = const std::mem::offset_of!(JitCtx, generated_depth_limit),
        stack_limit = const std::mem::offset_of!(JitCtx, native_stack_limit),
        thread = const std::mem::offset_of!(JitCtx, thread),
        global_this = const std::mem::offset_of!(JitCtx, global_this_offset),
        frame_size = const std::mem::size_of::<super::Frame>(),
        flags = const std::mem::offset_of!(super::Frame, header) + std::mem::offset_of!(VmFrameHeader, flags),
        kind = const std::mem::offset_of!(super::Frame, header) + std::mem::offset_of!(VmFrameHeader, kind),
        code_object_id = const std::mem::offset_of!(super::Frame, code_object_id),
        registers = const std::mem::offset_of!(super::Frame, registers),
        this = const super::frame::NATIVE_FRAME_THIS_OFFSET,
        self_value = const super::frame::NATIVE_FRAME_SELF_OFFSET,
        actuals = const std::mem::offset_of!(super::Frame, actuals),
        caller = const std::mem::offset_of!(super::Frame, caller),
        caller_return_pc = const super::NATIVE_FRAME_CALLER_RETURN_PC_OFFSET,
        no_caller_return_pc = const super::NO_CALLER_RETURN_PC,
        req_caller = const REQUEST_CALLER_OFFSET,
        req_caller_return_pc = const REQUEST_CALLER_RETURN_PC_OFFSET,
        depth = const std::mem::offset_of!(super::Frame, depth),
        continuation = const std::mem::offset_of!(super::Frame, return_destination),
        construct_layout = const super::NATIVE_FRAME_CONSTRUCT_LAYOUT_OFFSET,
        construct_receiver = const super::NATIVE_FRAME_CONSTRUCT_RECEIVER_OFFSET,
        req_construct_layout = const REQUEST_CONSTRUCT_LAYOUT_OFFSET,
        req_construct_receiver = const REQUEST_CONSTRUCT_RECEIVER_OFFSET,
        req_super_origin = const REQUEST_SUPER_ORIGIN_OFFSET,
        super_origin = const super::NATIVE_FRAME_SUPER_ORIGIN_OFFSET,
        persistent_flags = const !(super::NativeFrameFlags::TAIL_CALL | super::NativeFrameFlags::TIER_ENTRY),
        req_header = const std::mem::offset_of!(CallRequest, header),
        req_flags = const REQUEST_FLAGS_OFFSET,
        req_register_count = const std::mem::offset_of!(CallRequest, header) + std::mem::offset_of!(VmFrameHeader, register_count),
        req_arguments = const std::mem::offset_of!(CallRequest, arguments),
        req_argument_count = const std::mem::offset_of!(CallRequest, argument_count),
        req_parameter_count = const std::mem::offset_of!(CallRequest, parameter_count),
        req_callee = const std::mem::offset_of!(CallRequest, callee),
        req_receiver = const std::mem::offset_of!(CallRequest, receiver),
        req_new_target = const std::mem::offset_of!(CallRequest, new_target),
        req_initial = const std::mem::offset_of!(CallRequest, initial_registers),
        req_initial_count = const std::mem::offset_of!(CallRequest, initial_register_count),
        req_return_destination = const std::mem::offset_of!(CallRequest, return_destination),
        req_arguments_object = const std::mem::offset_of!(CallRequest, arguments_object),
        thread_registry = const std::mem::offset_of!(super::VmThread, code_registry),
        thread_active_realm = const std::mem::offset_of!(super::VmThread, active_realm_cell),
        thread_cage = const std::mem::offset_of!(super::VmThread, cage_base),
        registry_entries = const std::mem::offset_of!(super::CodeRegistryView, function_entries),
        registry_count = const std::mem::offset_of!(super::CodeRegistryView, function_entry_count),
        cell_call_flags = const super::FUNCTION_ENTRY_CALL_FLAGS_OFFSET,
        cell_param_count = const super::FUNCTION_ENTRY_PARAM_COUNT_OFFSET,
        cell_realm = const super::FUNCTION_ENTRY_REALM_OFFSET,
        cell_interpreter = const super::FUNCTION_ENTRY_INTERPRETER_OFFSET,
        generation_header = const std::mem::offset_of!(super::CodeEntryCell, native_frame_header),
        generation_code_object = const std::mem::offset_of!(super::CodeEntryCell, code_object_id),
        no_conversion_flag = const super::FUNCTION_CALL_NO_RECEIVER_CONVERSION,
        derived_flag = const super::FUNCTION_CALL_DERIVED_CONSTRUCTOR,
        constructible_flag = const super::FUNCTION_CALL_CONSTRUCTIBLE,
        suspendable_flag = const super::FUNCTION_CALL_SUSPENDABLE,
        construct_flag = const super::NativeFrameFlags::CONSTRUCT,
        derived_frame_flag = const super::NativeFrameFlags::DERIVED_CONSTRUCTOR,
        request_frame_flags = const REQUEST_FRAME_FLAGS,
        host_header_low = const (super::HOST_FRAME_REGISTER_COUNT as u32) | ((super::NativeFrameKind::Host as u32) << 16),
        host_kind = const super::NativeFrameKind::Host as u8,
        host_native = const super::HostCallKind::Native as u32,
        host_proxy = const super::HostCallKind::Proxy as u32,
        host_other = const super::HostCallKind::Other as u32,
        host_class_call = const super::HostCallKind::ClassCall as u32,
        host_not_constructor = const super::HostCallKind::NotConstructor as u32,
        fid_tag = const crate::value::tag::FUNCTION_ID_TAG,
        number_tag = const crate::value::tag::NUMBER_TAG,
        other_tag = const crate::value::tag::OTHER_TAG,
        closure_tag = const crate::closure::JS_CLOSURE_BODY_TYPE_TAG,
        bound_tag = const crate::bound_function::BOUND_FUNCTION_BODY_TYPE_TAG,
        class_tag = const crate::class_constructor::CLASS_CONSTRUCTOR_BODY_TYPE_TAG,
        native_tag = const crate::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG,
        proxy_tag = const crate::proxy::PROXY_BODY_TYPE_TAG,
        string_tag = const crate::string::JS_STRING_BODY_TYPE_TAG,
        symbol_tag = const crate::symbol::SYMBOL_BODY_TYPE_TAG,
        bigint_tag = const crate::bigint::BIG_INT_BODY_TYPE_TAG,
        closure_fid = const BODY + crate::closure::CLOSURE_BODY_FUNCTION_ID_OFFSET,
        closure_flags = const BODY + crate::closure::CLOSURE_BODY_CALL_FLAGS_OFFSET,
        closure_bound_this = const BODY + crate::closure::CLOSURE_BODY_BOUND_THIS_OFFSET,
        closure_bound_new_target = const BODY + crate::closure::CLOSURE_BODY_BOUND_NEW_TARGET_OFFSET,
        closure_bound_this_flag = const crate::closure::CLOSURE_CALL_FLAG_BOUND_THIS,
        closure_bound_new_target_flag = const crate::closure::CLOSURE_CALL_FLAG_BOUND_NEW_TARGET,
        bound_target = const BODY + crate::bound_function::BOUND_FUNCTION_BODY_TARGET_OFFSET,
        bound_this = const BODY + crate::bound_function::BOUND_FUNCTION_BODY_THIS_OFFSET,
        bound_args = const BODY + crate::bound_function::BOUND_FUNCTION_BODY_ARGS_OFFSET,
        class_ctor = const BODY + crate::class_constructor::CLASS_CONSTRUCTOR_BODY_CTOR_OFFSET,
        slab_len = const BODY + crate::value_slab::VALUE_SLAB_LEN_OFFSET,
        slab_values = const BODY + crate::value_slab::VALUE_SLAB_VALUES_OFFSET,
        undefined = const Value::UNDEFINED.to_abi_bits(),
        null = const Value::NULL.to_abi_bits(),
        hole = const crate::value::tag::VALUE_HOLE,
        continue_status = const super::NativeResultStatus::Continue as u64,
        throw_status = const super::NativeResultStatus::Throw as u64,
        fatal_status = const super::NativeResultStatus::Fatal as u64,
        overflow_status = const super::NativeResultStatus::StackOverflow as u64,
        trampoline = sym call_trampoline,
        host_entry = sym crate::interp::host_call::host_call_entry,
        interp_entry = sym crate::activation_stack::interpreter_entry,
        prepare = sym crate::interp::host_call::prepare_activation,
        derived_result = sym crate::interp::host_call::derived_construct_result,
        constructor_terminal = sym crate::constructor_layout::constructor_terminal,
        overflow = sym call_stack_overflow,
        invalid_request = sym invalid_call_request,
        classifier = sym costs::CLASSIFIER,
        reservation = sym costs::RESERVATION,
        invoke = sym costs::INVOKE,
        trampoline_end = sym costs::TRAMPOLINE_END,

    );
}

/// Park the stack-overflow error for a call that found no room for its frame.
///
/// # Safety
/// `ctx` must be the live context of the running compiled entry.
pub unsafe extern "C" fn call_stack_overflow(ctx: *mut JitCtx) -> NativeResultPair {
    // SAFETY: the trampoline retains the live context and its error slot.
    let ctx = unsafe { &mut *ctx };
    ctx.pending_call.super_origin = 0;
    ctx.pending_call.caller = 0;
    ctx.pending_call.caller_return_pc = 0;
    if !ctx.pending_call.construct_layout.is_null()
        && let Some(activation) = ctx.checked_activation().copied()
    {
        // SAFETY: the failed entry retains its published VM activation. No
        // allocation/GC occurs while taking and sampling this incoming ticket.
        if let Some(vm) = unsafe { activation.vm.as_mut() } {
            vm.complete_unentered_constructor_layout(&mut ctx.pending_call);
        }
    }
    if let Some(error) = unsafe { ctx.error.as_mut() } {
        *error = Some(VmError::StackOverflow {
            limit: ctx.generated_depth_limit.min(u64::from(u32::MAX)) as u32,
        });
    }
    NativeResultPair::stack_overflow()
}

extern "C" fn invalid_call_request(ctx: *mut JitCtx) -> NativeResultPair {
    // SAFETY: the trampoline retains the live context and its error slot.
    let ctx = unsafe { &mut *ctx };
    ctx.pending_call.super_origin = 0;
    ctx.pending_call.caller = 0;
    ctx.pending_call.caller_return_pc = 0;
    if !ctx.pending_call.construct_layout.is_null()
        && let Some(activation) = ctx.checked_activation().copied()
    {
        // SAFETY: the failed entry retains its published VM activation. No
        // allocation/GC occurs while taking and sampling this incoming ticket.
        if let Some(vm) = unsafe { activation.vm.as_mut() } {
            vm.complete_unentered_constructor_layout(&mut ctx.pending_call);
        }
    }
    if let Some(error) = unsafe { ctx.error.as_mut() } {
        *error = Some(VmError::InvalidOperand);
    }
    NativeResultPair::fatal_internal()
}

const _: [(); 128] = [(); std::mem::size_of::<CallRequest>()];
const _: [(); 8] = [(); std::mem::offset_of!(CallRequest, header)];
const _: [(); 20] = [(); std::mem::offset_of!(CallRequest, code_object_id)];
const _: [(); 24] = [(); std::mem::offset_of!(CallRequest, arguments)];
const _: [(); 32] = [(); std::mem::offset_of!(CallRequest, argument_count)];
const _: [(); 36] = [(); std::mem::offset_of!(CallRequest, parameter_count)];
const _: [(); 40] = [(); std::mem::offset_of!(CallRequest, callee)];
const _: [(); 48] = [(); std::mem::offset_of!(CallRequest, receiver)];
const _: [(); 56] = [(); std::mem::offset_of!(CallRequest, new_target)];

#[cfg(test)]
mod tests;

/// Private offset of the restored canonical DerivedThis identity root.
pub const REQUEST_DERIVED_THIS_CONTEXT_OFFSET: u32 =
    std::mem::offset_of!(CallRequest, derived_this_context) as u32;
const _: [(); 92] = [(); std::mem::offset_of!(CallRequest, derived_this_context)];

/// Private offset of the pending synchronous Super source address.
#[doc(hidden)]
pub const REQUEST_SUPER_ORIGIN_OFFSET: u32 = std::mem::offset_of!(CallRequest, super_origin) as u32;
const _: [(); 104] = [(); std::mem::offset_of!(CallRequest, super_origin)];

/// Published caller of a prepublication return anchor.
pub const REQUEST_CALLER_OFFSET: u32 = std::mem::offset_of!(CallRequest, caller) as u32;
/// Genuine prepublication caller return address.
pub const REQUEST_CALLER_RETURN_PC_OFFSET: u32 =
    std::mem::offset_of!(CallRequest, caller_return_pc) as u32;
const _: [(); 112] = [(); std::mem::offset_of!(CallRequest, caller)];
const _: [(); 120] = [(); std::mem::offset_of!(CallRequest, caller_return_pc)];
