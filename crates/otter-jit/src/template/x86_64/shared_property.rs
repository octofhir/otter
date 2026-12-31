//! Named-property IC routines shared by every x86-64 code object of one
//! compiler, over a site's native feedback slot.
//!
//! # Contents
//! - [`emit_routine`] emits one routine: load, store, method, concat, keyed
//!   load or keyed store, with probe entries of load and store for optimized
//!   sites. [`emit_call`] calls one of them.
//! - Load: the receiver shape selects an entry of the site's slot whose
//!   handler runs in machine code: own field, prototype field under its chain
//!   proof, nonexistent key. A megamorphic slot probes the isolate's shared
//!   action table. Anything else is the committed runtime miss, which also
//!   updates the slot.
//! - Store: own-field stores and add-transitions (field write, shape
//!   publication, both barriers), then the shared table, then the miss.
//! - Method: the load selection without a miss call; it returns only a
//!   callable hit.
//! - Concat: the nursery string-concatenation fit every `Add` site shares
//!   instead of inlining it.
//! - Keyed load, string case: a string receiver's Latin-1 unit at an Int32
//!   index is its shared one-unit string.
//! - Keyed load and store, name case: a string key probes the shared action
//!   table under its atom, recorded in the string or found by the interning
//!   leaf and then recorded. A spelling with no atom is absent through a
//!   wholly ordinary prototype chain. A dictionary receiver probes its own
//!   key table. A missing string key can append through a noncollecting leaf
//!   with spare dictionary storage. Unresolved element operations return to
//!   the site for the committed runtime, which can seed the action table.
//!
//! - Signed integer keys use the isolate atom cache. Array bags admit
//!   only existing own slots, including in dictionary mode.
//!
//! # Invariants
//! - A named miss reads the packed source identity from its retained slot
//!   before crossing the runtime boundary. Only the probe uses the slot address.
//! - Inputs arrive in the System V argument registers the miss passes on:
//!   load `rsi` receiver, `rdx` slot; store `rsi` receiver, `rdx` value,
//!   `rcx` slot. Results follow `NativeResultPair`: `rax` value, `rdx`
//!   status (zero on a hit).
//! - Sites call with a 16-byte aligned stack, so every routine that calls
//!   out first realigns by one word and restores it before returning.
//! - Selection and handlers neither allocate nor collect; every handler check
//!   precedes its first effect. The keyed store leaf owns its write barrier.
//! - Feedback is read, never baked: a miss's slot update serves the next
//!   execution of already-published code.
//! - The probe entries complete no miss and call nothing that collects: the
//!   load probe preserves every register but `rax`, `r10` and `r11`, the store
//!   probe every register but `r10` and `r11`. The optimized site enters the
//!   committed runtime operation on a miss.
//! - Routines embed only isolate-wide layouts and addresses.
//!
//! # See also
//! - `otter_vm::property_ic` owns the slot, handler kinds and state machine.
//! - `crate::x86_64::property_actions` owns the shared-table probe.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
use otter_vm::JitCompileSnapshot;
use otter_vm::jit::PROPERTY_IC_LAYOUT as IC;
use otter_vm::native_abi as abi;

use crate::artifact::relocation::{PropertySourceAccess, RelocationCapture, RelocationTarget};
use crate::routines::{Routine, RoutineObject, RoutineOffsets, RoutineRequest};
use crate::x86_64::call_abi::emit_runtime_call;
use crate::x86_64::property_actions::emit_action_probe;
use crate::x86_64::property_ic;
use crate::x86_64::values::{emit_load_runtime_stub, emit_load_symbol_u64, emit_load_u64};

/// Load routine inputs.
pub(crate) const LOAD_RECEIVER: u8 = 6;
pub(crate) const LOAD_SLOT: u8 = 2;

/// Store routine inputs.
pub(crate) const STORE_RECEIVER: u8 = 6;
pub(crate) const STORE_VALUE: u8 = 2;
pub(crate) const STORE_SLOT: u8 = 1;

/// Keyed load routine inputs: the load routine's receiver, and the key.
pub(crate) const KEYED_LOAD_RECEIVER: u8 = LOAD_RECEIVER;
pub(crate) const KEYED_LOAD_KEY: u8 = 1;

/// Keyed store routine inputs: the store routine's receiver and value, and
/// the key.
pub(crate) const KEYED_STORE_RECEIVER: u8 = STORE_RECEIVER;
pub(crate) const KEYED_STORE_VALUE: u8 = STORE_VALUE;
pub(crate) const KEYED_STORE_KEY: u8 = 1;

const CAGE_MASK: u64 = 0xffff_ffff_0000_0000;

/// Concat routine inputs: the two operands.
pub(crate) const CONCAT_LHS: u8 = 0;
pub(crate) const CONCAT_RHS: u8 = 8;
/// Concat routine result on a fit.
pub(crate) const CONCAT_RESULT: u8 = 7;
/// Concat routine input: the calling site's allocation-site record address,
/// or zero.
pub(crate) const CONCAT_SITE: u8 = 2;

/// Call `routine` of the compiler's routine set: its inputs are in their
/// fixed registers; `r11` is clobbered by the call itself.
pub(crate) fn emit_call(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    routines: &RoutineRequest<'_>,
    routine: Routine,
) {
    emit_load_symbol_u64(
        ops,
        relocations,
        11,
        routines.entry(routine),
        RelocationTarget::Routine {
            routine: routine.name(),
        },
    );
    dynasm!(ops ; .arch x64 ; call r11);
}

/// Emit the routine `object` holds, returning its entry offsets: for load
/// and store, the routine and its probe entry.
pub(crate) fn emit_routine(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    transitions: &crate::entry::TransitionTable,
    view: &JitCompileSnapshot,
    object: RoutineObject,
) -> RoutineOffsets {
    let label = ops.new_dynamic_label();
    let entry = ops.offset().0;
    match object {
        RoutineObject::Load => emit_load(ops, relocations, transitions, view, label),
        RoutineObject::Store => emit_store(ops, relocations, transitions, view, label),
        RoutineObject::Method => emit_method(ops, relocations, view, label),
        RoutineObject::Concat => emit_concat(ops, view, label),
        RoutineObject::KeyedLoad => emit_keyed_load(ops, relocations, view, label),
        RoutineObject::KeyedStore => emit_keyed_store(ops, relocations, view, label),
        RoutineObject::StoreTail => emit_store_tail(ops, relocations, view, label),
        RoutineObject::Truthy => unreachable!("the truthiness routine is the graph tier's"),
        RoutineObject::FieldObserve => {
            unreachable!("the field-observation routine is the graph tier's")
        }
        RoutineObject::Instanceof => {
            unreachable!("the instanceof routine has its own emitter")
        }
    }
    let second = ops.offset().0;
    match object {
        RoutineObject::Load => emit_load_probe(ops, relocations, view),
        RoutineObject::Store => emit_store_probe(ops, relocations, view),
        RoutineObject::KeyedLoad => emit_keyed_load_probe(ops, relocations, view),
        _ => {
            return RoutineOffsets {
                entry,
                second: entry,
            };
        }
    }
    RoutineOffsets { entry, second }
}

/// Store tail inputs: the receiver, the stored value and the compressed
/// defining shape whose field summary observes it (zero for none).
pub(crate) const TAIL_RECEIVER: u8 = STORE_RECEIVER;
pub(crate) const TAIL_VALUE: u8 = STORE_VALUE;
pub(crate) const TAIL_OWNER: u8 = STORE_SLOT;

/// After a baseline site's inline own-field store: the field summary of
/// `Rd(TAIL_OWNER)` observes `Rq(TAIL_VALUE)`, then the value barrier of
/// `Rq(TAIL_RECEIVER)`. The site holds nothing else in registers.
fn emit_store_tail(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    label: DynamicLabel,
) {
    // Sites call with an aligned stack; both steps may call out.
    dynasm!(ops ; .arch x64 ; =>label ; sub rsp, 8);
    crate::x86_64::field_type::emit_observe(ops, relocations, view, TAIL_OWNER, TAIL_VALUE);
    super::emit_template_value_barrier(ops, relocations, view, TAIL_RECEIVER, TAIL_VALUE);
    dynasm!(ops ; .arch x64 ; add rsp, 8 ; ret);
}

/// Probe entry inputs: the receiver and the site's slot address.
pub(crate) const PROBE_RECEIVER: u8 = LOAD_RECEIVER;
pub(crate) const PROBE_SLOT: u8 = 10;
/// Probe entry status: zero on a hit.
pub(crate) const PROBE_STATUS: u8 = 11;

/// The load selection for an optimized site, receiver in `rsi` and slot
/// address in `r10`: `r11 == 0` with the value in `rax`, else `r11 != 0`.
/// Every register but `rax`, `r10` and `r11` is preserved; nothing is called.
fn emit_load_probe(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
) {
    let loaded = ops.new_dynamic_label();
    let miss = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    debug_assert_eq!(PROBE_RECEIVER, LOAD_RECEIVER);
    dynasm!(ops ; .arch x64
        ; push rdx ; push rcx ; push rdi ; push r8 ; push r9
        ; mov Rq(LOAD_SLOT), Rq(PROBE_SLOT)
    );
    emit_load_handlers(ops, relocations, view, loaded, miss);
    dynasm!(ops ; .arch x64
        ; =>loaded
        ; xor Rd(PROBE_STATUS), Rd(PROBE_STATUS)
        ; jmp =>done
        ; =>miss
        ; mov Rd(PROBE_STATUS), 1
        ; =>done
        ; pop r9 ; pop r8 ; pop rdi ; pop rcx ; pop rdx
        ; ret
    );
}

/// Store probe inputs: the receiver and value words; the slot address
/// arrives in [`PROBE_SLOT`] and the status leaves in [`PROBE_STATUS`].
pub(crate) const PROBE_STORE_RECEIVER: u8 = STORE_RECEIVER;
pub(crate) const PROBE_STORE_VALUE: u8 = STORE_VALUE;

/// The store selection for an optimized site: `r11 == 0` once the value is
/// stored with both barriers, else `r11 != 0` with nothing written. Every
/// register but `r10` and `r11` is preserved; nothing collects.
fn emit_store_probe(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
) {
    let megamorphic = ops.new_dynamic_label();
    let slot_stored = ops.new_dynamic_label();
    let table_stored = ops.new_dynamic_label();
    let table_appended = ops.new_dynamic_label();
    let appended = ops.new_dynamic_label();
    let stored = ops.new_dynamic_label();
    let miss = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    // Five pushes align the stack for cold calls. The aligned scratch
    // area preserves the IC address while its register becomes a bank temp.
    dynasm!(ops ; .arch x64
        ; push rax ; push rcx ; push rdi ; push r8 ; push r9
        ; sub rsp, 16 ; mov [rsp], Rq(PROBE_SLOT)
        ; mov Rq(STORE_SLOT), Rq(PROBE_SLOT));
    property_ic::emit_slot_store(
        ops,
        relocations,
        view,
        STORE_RECEIVER,
        STORE_VALUE,
        STORE_SLOT,
        [8, 9, 7],
        megamorphic,
        miss,
        slot_stored,
    );
    dynasm!(ops ; .arch x64
        ; =>megamorphic
        ; mov r9d, [Rq(STORE_SLOT) + IC.atom_byte as i32]);
    // The probe's identity temporary (`rdi`) carries an appended child,
    // matching the slot's child register.
    emit_action_probe(
        ops,
        relocations,
        view,
        view.property_action_cache,
        9,
        PropertySourceAccess::Store,
        STORE_RECEIVER,
        Some(STORE_VALUE),
        [0, 7, 8, 1],
        None,
        false,
        Some(0),
        miss,
        table_stored,
        table_appended,
    );
    // The storage owner is the slot register on every hit; the receiver
    // word survives.
    dynasm!(ops ; .arch x64
        ; =>table_appended
        ; mov Rq(STORE_SLOT), Rq(STORE_RECEIVER)
        ; jmp =>appended
        ; =>table_stored
        ; mov Rq(STORE_SLOT), Rq(STORE_RECEIVER)
        ; jmp =>stored
        ; =>slot_stored
        ; test edi, edi
        ; jz =>stored
        ; =>appended);
    emit_load_u64(ops, 11, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r11, Rq(STORE_SLOT) ; mov r8d, edi ; add r8, r11);
    emit_write_barrier_preserving(ops, relocations, view, STORE_SLOT, 8);
    dynasm!(ops ; .arch x64 ; =>stored);
    emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(STORE_VALUE), r11 ; jnz >primitive
        ; test Rq(STORE_VALUE), Rq(STORE_VALUE) ; jz >primitive);
    emit_write_barrier_preserving(ops, relocations, view, STORE_SLOT, STORE_VALUE);
    dynasm!(ops ; .arch x64
        ; primitive:
        ; xor Rd(PROBE_STATUS), Rd(PROBE_STATUS)
        ; jmp =>done
        ; =>miss
        ; mov Rd(PROBE_STATUS), 1
        ; =>done
        ; add rsp, 16
        ; pop r9 ; pop r8 ; pop rdi ; pop rcx ; pop rax
        ; ret);
}

/// The edge barrier for the cell `child` just stored into `parent`, with an
/// inline fast path over `r10` and `r11` alone and a cold leaf call that
/// saves every volatile register. Expects a 16-byte aligned stack.
fn emit_write_barrier_preserving(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    parent: u8,
    child: u8,
) {
    debug_assert!(!matches!(parent, 10 | 11) && !matches!(child, 10 | 11));
    let slow = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    let layout = view.gc_barrier;
    let settled = layout.young_flag | layout.remembered_flag;
    crate::x86_64::gc_barrier::emit_young_edge(ops, layout, child, [done, slow]);
    dynasm!(ops ; .arch x64
        ; test BYTE [Rq(parent) + layout.header_flags_byte as i32], settled as i8
        ; jnz =>done
        ; =>slow);
    // Nine volatile words and sixteen vector registers, a multiple of 16.
    const SAVE: i32 = 9 * 8 + 16 * 16 + 8;
    const VOLATILE: [u8; 9] = [0, 1, 2, 6, 7, 8, 9, 10, 11];
    dynasm!(ops ; .arch x64 ; sub rsp, SAVE);
    for (index, register) in VOLATILE.into_iter().enumerate() {
        dynasm!(ops ; .arch x64 ; mov [rsp + index as i32 * 8], Rq(register));
    }
    for register in 0u8..16 {
        dynasm!(ops ; .arch x64 ; movdqu [rsp + 72 + i32::from(register) * 16], Rx(register));
    }
    let saved = |register: u8| VOLATILE.iter().position(|&r| r == register);
    for (argument, register) in [(6u8, parent), (2, child)] {
        match saved(register) {
            Some(index) => dynasm!(ops ; .arch x64 ; mov Rq(argument), [rsp + index as i32 * 8]),
            None => dynasm!(ops ; .arch x64 ; mov Rq(argument), Rq(register)),
        }
    }
    dynasm!(ops ; .arch x64
        ; mov rdi, [r15 + crate::entry::THREAD_OFFSET as i32]
        ; mov rdi, [rdi + crate::entry::VM_THREAD_GC_HEAP_OFFSET as i32]);
    emit_load_runtime_stub(
        ops,
        relocations,
        otter_vm::runtime_stubs::WRITE_BARRIER_MUTATING.entry_addr() as u64,
        abi::STUB_WRITE_BARRIER,
    );
    emit_runtime_call(ops, abi::STUB_WRITE_BARRIER);
    for register in 0u8..16 {
        dynasm!(ops ; .arch x64 ; movdqu Rx(register), [rsp + 72 + i32::from(register) * 16]);
    }
    for (index, register) in VOLATILE.into_iter().enumerate() {
        dynasm!(ops ; .arch x64 ; mov Rq(register), [rsp + index as i32 * 8]);
    }
    dynasm!(ops ; .arch x64 ; add rsp, SAVE ; =>done);
}

/// Leave the atom of the string or symbol `key` in `Rd(atom)`, or branch to
/// `miss` for any other key, to `uninterned` for a string no property key has
/// interned. An unminted symbol also misses. A string whose atom is not
/// yet recorded asks the interning leaf and records the answer in its atom
/// word. The routine inputs, `rsi`, `rcx` and `rdx`,
/// survive the leaf call; `aligned` says whether `rsp` is 16-byte aligned
/// here.
fn emit_key_atom(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    key: u8,
    atom: u8,
    aligned: bool,
    uninterned: DynamicLabel,
    miss: DynamicLabel,
) {
    let ready = ops.new_dynamic_label();
    let symbol = ops.new_dynamic_label();
    let cell = ops.new_dynamic_label();
    let atom_byte = view.string_layout.atom_byte as i32;
    // A signed Int32 key names the atom of its decimal spelling.
    emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64 ; test Rq(key), r11 ; jz =>cell);
    crate::x86_64::index::emit_index_key_atom(ops, key, atom, miss);
    dynasm!(ops ; .arch x64 ; jmp =>ready ; =>cell);
    emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(key), r11 ; jnz =>miss
        ; test Rq(key), Rq(key) ; jz =>miss
        ; movzx r11d, BYTE [Rq(key)]
        ; cmp r11d, i32::from(view.string_layout.string_type_tag) ; jne =>symbol
        // The body records the atom plus one; zero is unrecorded.
        ; mov Rd(atom), [Rq(key) + atom_byte]
        ; sub Rd(atom), 1 ; jae =>ready
        ; push rsi ; push rcx ; push rdx
    );
    if aligned {
        dynasm!(ops ; .arch x64 ; sub rsp, 8);
    }
    dynasm!(ops ; .arch x64
        ; mov r11, [r15 + crate::entry::THREAD_OFFSET as i32]
        ; mov rdi, [r11 + crate::entry::VM_THREAD_GC_HEAP_OFFSET as i32]
        ; mov rsi, Rq(key)
    );
    emit_load_runtime_stub(
        ops,
        relocations,
        otter_vm::runtime_stubs::STRING_KEY_ATOM_LEAF.entry_addr() as u64,
        abi::STUB_STRING_KEY_ATOM_LEAF,
    );
    emit_runtime_call(ops, abi::STUB_STRING_KEY_ATOM_LEAF);
    dynasm!(ops ; .arch x64 ; mov r10, rdx ; mov Rd(atom), eax);
    if aligned {
        dynasm!(ops ; .arch x64 ; add rsp, 8);
    }
    dynasm!(ops ; .arch x64
        ; pop rdx ; pop rcx ; pop rsi
        ; test r10, r10 ; jnz =>miss
        // Content never interned is no shaped object's property; the
        // string records nothing.
        ; cmp Rd(atom), -1 ; je =>uninterned
        ; lea r11d, [Rq(atom) + 1]
        ; mov [Rq(key) + atom_byte], r11d
        ; jmp =>ready
        // A symbol carries the atom of the slot it first keyed, all ones
        // before.
        ; =>symbol
        ; cmp r11d, i32::from(otter_vm::symbol::SYMBOL_BODY_TYPE_TAG) ; jne =>miss
        ; mov Rd(atom), [Rq(key) + otter_vm::symbol::SYMBOL_ATOM_BYTE as i32]
        ; cmp Rd(atom), -1 ; je =>miss
        ; =>ready
    );
}

/// `rdx == 0` with the value in `rax`, else `rdx != 0` and nothing observed.
/// Nothing allocates; the only calls are the interning leaf and, for a
/// dictionary-mode receiver the table does not hold or a key the interner
/// never saw, the generic own-data walk.
fn emit_keyed_load(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    label: DynamicLabel,
) {
    let loaded = ops.new_dynamic_label();
    let miss = ops.new_dynamic_label();
    let generic = ops.new_dynamic_label();
    let uninterned = ops.new_dynamic_label();
    let object = ops.new_dynamic_label();
    let shaped = ops.new_dynamic_label();
    let dictionary = ops.new_dynamic_label();
    let dictionary_miss = ops.new_dynamic_label();
    dynasm!(ops ; .arch x64 ; =>label);
    // A string's Latin-1 unit at an Int32 index is its shared one-unit
    // string.
    let not_string = ops.new_dynamic_label();
    crate::x86_64::string_unit::emit_unit_string_load(
        ops,
        relocations,
        view,
        [KEYED_LOAD_RECEIVER, KEYED_LOAD_KEY],
        [7, 8],
        false,
        0,
        not_string,
    );
    dynasm!(ops ; .arch x64 ; xor edx, edx ; ret ; =>not_string);
    // The key's atom first: interning records it on the string, so the
    // own-data walk below reads it back instead of hashing the units again.
    // Entered by `call`: `rsp` is eight bytes past alignment.
    emit_key_atom(
        ops,
        relocations,
        view,
        KEYED_LOAD_KEY,
        9,
        false,
        uninterned,
        miss,
    );
    // The table never holds a dictionary-mode object's keys: such a
    // receiver goes straight to the own-data walk.
    crate::x86_64::values::emit_load_u64(ops, 10, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(KEYED_LOAD_RECEIVER), r10 ; jnz =>shaped
        ; test Rq(KEYED_LOAD_RECEIVER), Rq(KEYED_LOAD_RECEIVER) ; jz =>shaped
        ; cmp BYTE [Rq(KEYED_LOAD_RECEIVER)], crate::entry::OBJECT_BODY_TYPE_TAG as i8
        ; jne =>shaped
        ; mov r11d, [Rq(KEYED_LOAD_RECEIVER) + view.object_shape_byte as i32]
        ; test r11d, r11d ; jz =>shaped
    );
    crate::x86_64::values::emit_load_u64(ops, 10, 0xffff_ffff_0000_0000);
    dynasm!(ops ; .arch x64
        ; and r10, Rq(KEYED_LOAD_RECEIVER)
        ; add r10, r11
        ; test BYTE [r10 + view.shape_state_byte as i32],
            otter_vm::object::ShapeState::DICTIONARY_MASK as i8
        ; jnz =>dictionary
        ; =>shaped
    );
    // An Array's own named data lives in its bag.
    emit_array_bag(ops, view, KEYED_LOAD_RECEIVER, object, miss);
    emit_bag_dictionary(
        ops,
        view,
        KEYED_LOAD_RECEIVER,
        KEYED_LOAD_KEY,
        dictionary,
        miss,
    );
    emit_action_probe(
        ops,
        relocations,
        view,
        view.property_action_cache,
        9,
        PropertySourceAccess::Load,
        KEYED_LOAD_RECEIVER,
        None,
        [1, 7, 8, 0],
        Some(0),
        true,
        None,
        miss,
        loaded,
        loaded,
    );
    dynasm!(ops ; .arch x64 ; =>object);
    emit_action_probe(
        ops,
        relocations,
        view,
        view.property_action_cache,
        9,
        PropertySourceAccess::Load,
        KEYED_LOAD_RECEIVER,
        None,
        [1, 7, 8, 0],
        Some(0),
        false,
        None,
        generic,
        loaded,
        loaded,
    );
    // The generic own-data walk: the leaf's pair is the routine's result.
    // The receiver is already `rsi`.
    const _: () = assert!(KEYED_LOAD_RECEIVER == 6);
    dynasm!(ops ; .arch x64
        ; =>loaded
        ; xor edx, edx
        ; ret
        // A dictionary-mode receiver's own data property, by its key table.
        ; =>dictionary
    );
    emit_dictionary_slot(
        ops,
        view,
        KEYED_LOAD_RECEIVER,
        9,
        [7, 8, 2],
        false,
        [dictionary_miss, dictionary_miss],
    );
    dynasm!(ops ; .arch x64
        ; mov rax, [rdi]
        ; xor edx, edx
        ; ret
        // A name the table does not hold, an absent own key or an accessor:
        // the generic own-data walk.
        ; =>dictionary_miss
        ; test Rq(KEYED_LOAD_KEY), Rq(KEYED_LOAD_KEY) ; jz =>miss
        ; =>generic
        ; mov rdx, Rq(KEYED_LOAD_KEY)
        ; mov rdi, [r15 + crate::entry::THREAD_OFFSET as i32]
        ; mov rdi, [rdi + crate::entry::VM_THREAD_GC_HEAP_OFFSET as i32]
        ; sub rsp, 8
    );
    emit_load_runtime_stub(
        ops,
        relocations,
        otter_vm::runtime_stubs::KEYED_NAMED_LOAD_LEAF.entry_addr() as u64,
        abi::STUB_KEYED_NAMED_LOAD_LEAF,
    );
    emit_runtime_call(ops, abi::STUB_KEYED_NAMED_LOAD_LEAF);
    dynasm!(ops ; .arch x64 ; add rsp, 8 ; ret ; =>uninterned);
    emit_uninterned_string_absence(ops, view, miss);
    dynasm!(ops ; .arch x64 ; =>miss ; mov edx, 1 ; ret);
}

/// The interner has no atom for this String's content. Every live string
/// key of an ordinary object has an atom, so only an opaque lookup could
/// return a property. A checked null terminator proves `undefined`.
fn emit_uninterned_string_absence(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    miss: DynamicLabel,
) {
    use otter_vm::object::{PROTO_CHAIN_HARD_CAP, ShapeState};
    emit_load_u64(ops, 10, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(KEYED_LOAD_RECEIVER), r10 ; jnz =>miss
        ; mov rdi, Rq(KEYED_LOAD_RECEIVER) ; test rdi, rdi ; jz =>miss);
    emit_load_u64(ops, 10, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r10, rdi
        ; mov r8d, PROTO_CHAIN_HARD_CAP as i32
        ; parent:
        ; cmp BYTE [rdi], crate::entry::OBJECT_BODY_TYPE_TAG as i8 ; jne =>miss
        ; mov r11d, [rdi + view.object_shape_byte as i32] ; test r11d, r11d ; jz =>miss
        ; add r11, r10
        ; test BYTE [r11 + view.shape_state_byte as i32], ShapeState::OPAQUE_LOOKUP_MASK as i8
        ; jnz =>miss
        ; mov r11d, [r11 + view.shape_prototype_byte as i32] ; test r11d, r11d ; jz >absent
        ; lea rdi, [r10 + r11]
        ; dec r8d ; jnz <parent ; jmp =>miss
        ; absent:
        ; mov eax, crate::entry::VALUE_UNDEFINED as i32 ; xor edx, edx ; ret
    );
}

/// `slot` = the address of the own data property `atom` names on the
/// dictionary-mode object in `receiver`. `missing` is the end of the key
/// chain. `absent` covers an opaque lookup or accessor, and for a write,
/// a prototype, read-only slot or watched slot. Clobbers `slot`, `metas`,
/// `index`, `r10` and `r11`.
fn emit_dictionary_slot(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    receiver: u8,
    atom: u8,
    [slot, metas, index]: [u8; 3],
    write: bool,
    [absent, missing]: [DynamicLabel; 2],
) {
    let layout = otter_vm::object::DictionaryLayout::current();
    let field = otter_vm::object::FieldLayout::current();
    let chain = ops.new_dynamic_label();
    let found = ops.new_dynamic_label();
    let suffix = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    let mut refused = otter_vm::object::ShapeState::OPAQUE_LOOKUP_MASK;
    if write {
        refused |= otter_vm::object::ShapeState::PROTOTYPE_MASK;
    }
    emit_load_u64(ops, 10, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r10, Rq(receiver)
        ; mov r11d, [Rq(receiver) + view.object_shape_byte as i32]
        ; add r11, r10
        ; test BYTE [r11 + view.shape_state_byte as i32], refused as i8
        ; jnz =>absent
        ; mov Rd(metas), [Rq(receiver) + layout.exotic_byte as i32]
        ; test Rd(metas), Rd(metas) ; jz =>absent
        ; add Rq(metas), r10
        ; mov Rd(slot), [Rq(metas) + layout.keys_byte as i32]
        ; test Rd(slot), Rd(slot) ; jz =>absent
        ; add Rq(slot), r10
        ; mov Rd(metas), [Rq(metas) + layout.metas_byte as i32]
        ; test Rd(metas), Rd(metas) ; jz =>absent
        ; add Rq(metas), r10
        ; mov Rd(index), Rd(atom)
    );
    emit_load_u64(ops, 11, layout.hash_multiplier);
    dynasm!(ops ; .arch x64
        ; imul Rq(index), r11
        ; shr Rq(index), 32
        ; mov r11d, [Rq(slot) + layout.mask_byte as i32]
        ; and Rd(index), r11d
        ; lea Rq(slot), [Rq(slot) + layout.buckets_byte as i32]
        ; mov Rd(index), [Rq(slot) + Rq(index) * 4]
        // The entry records follow the `mask + 1` buckets.
        ; add r11d, 1
        ; lea Rq(slot), [Rq(slot) + r11 * 4]
        ; =>chain
        ; cmp Rd(index), -1
        ; je =>missing
        ; mov r11d, Rd(index)
        ; shl r11, layout.entry_shift as i8
        ; add r11, Rq(slot)
        ; cmp [r11 + layout.entry_atom_byte as i32], Rd(atom)
        ; je =>found
        ; mov Rd(index), [r11 + layout.entry_next_byte as i32]
        ; jmp =>chain
        ; =>found
        // The entry index is the slot index; its metadata says data or
        // accessor, and for a write, writable and unwatched.
        ; imul r11d, Rd(index), layout.meta_bytes as i32
        ; add r11, Rq(metas)
        ; cmp BYTE [r11 + (layout.metas_records_byte + layout.meta_accessor_byte) as i32], 0
        ; jne =>absent
    );
    if write {
        dynasm!(ops ; .arch x64
            ; cmp BYTE [r11 + (layout.metas_records_byte + layout.meta_watched_byte) as i32], 0
            ; jne =>absent
            ; test BYTE [r11 + (layout.metas_records_byte + layout.meta_flags_byte) as i32],
                otter_vm::object::PropertyFlags::WRITABLE as i8
            ; jz =>absent
        );
    }
    dynasm!(ops ; .arch x64
        ; mov r11d, [Rq(receiver) + view.object_shape_byte as i32]
        ; add r11, r10
        ; movzx r11d, BYTE [r11 + view.shape_inline_capacity_byte as i32]
        ; cmp Rd(index), r11d
        ; jae =>suffix
        ; lea Rq(slot), [Rq(receiver) + Rq(index) * 8 + field.inline_values_byte as i32]
        ; jmp =>done
        ; =>suffix
        ; sub Rd(index), r11d
        ; mov r11d, [Rq(receiver) + field.slab_handle_byte as i32]
        ; test r11d, r11d ; jz =>absent
        ; add r11, r10
        ; lea Rq(slot), [r11 + Rq(index) * 8 + field.slab_words_byte as i32]
        ; =>done
    );
}

/// Keyed load probe result on a hit.
pub(crate) const PROBE_KEYED_RESULT: u8 = 0;

/// The keyed load's shaped table hit for an optimized site, receiver in
/// [`KEYED_LOAD_RECEIVER`] and key in [`KEYED_LOAD_KEY`]: `r11 == 0` with the
/// value in [`PROBE_KEYED_RESULT`], else `r11 != 0` and the site takes the
/// full routine. A dictionary-mode receiver reads its own key table. A key
/// whose atom is unrecorded, an absent or accessor dictionary key and a
/// table miss all decline; nothing is called. Every register but the
/// result, `r10` and `r11` is preserved.
fn emit_keyed_load_probe(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
) {
    let miss = ops.new_dynamic_label();
    let object = ops.new_dynamic_label();
    let loaded = ops.new_dynamic_label();
    let ready = ops.new_dynamic_label();
    let symbol = ops.new_dynamic_label();
    let done = ops.new_dynamic_label();
    let key = KEYED_LOAD_KEY;
    // The probe works on a copy of the receiver, which an Array's bag
    // replaces.
    dynasm!(ops ; .arch x64
        ; push rcx ; push rdi ; push r8 ; push r9 ; push rdx
        ; mov rdx, Rq(KEYED_LOAD_RECEIVER));
    // A signed Int32 key names its decimal spelling's atom.
    let cell = ops.new_dynamic_label();
    emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64 ; test Rq(key), r11 ; jz =>cell);
    crate::x86_64::index::emit_index_key_atom(ops, key, 9, miss);
    dynasm!(ops ; .arch x64 ; jmp =>ready ; =>cell);
    emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(key), r11 ; jnz =>miss
        ; test Rq(key), Rq(key) ; jz =>miss
        ; movzx r11d, BYTE [Rq(key)]
        ; cmp r11d, i32::from(view.string_layout.string_type_tag) ; jne =>symbol
        // The body records the atom plus one; zero is unrecorded.
        ; mov r9d, [Rq(key) + view.string_layout.atom_byte as i32]
        ; sub r9d, 1 ; jb =>miss
        ; jmp =>ready
        ; =>symbol
        ; cmp r11d, i32::from(otter_vm::symbol::SYMBOL_BODY_TYPE_TAG) ; jne =>miss
        ; mov r9d, [Rq(key) + otter_vm::symbol::SYMBOL_ATOM_BYTE as i32]
        ; cmp r9d, -1 ; je =>miss
        ; =>ready);
    // The table holds no dictionary-mode object's keys: such a receiver
    // reads its own key table.
    let shaped = ops.new_dynamic_label();
    emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(KEYED_LOAD_RECEIVER), r11 ; jnz =>shaped
        ; test Rq(KEYED_LOAD_RECEIVER), Rq(KEYED_LOAD_RECEIVER) ; jz =>shaped
        ; cmp BYTE [Rq(KEYED_LOAD_RECEIVER)], crate::entry::OBJECT_BODY_TYPE_TAG as i8
        ; jne =>shaped
        ; mov r11d, [Rq(KEYED_LOAD_RECEIVER) + view.object_shape_byte as i32]
        ; test r11d, r11d ; jz =>shaped
    );
    emit_load_u64(ops, 10, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r10, Rq(KEYED_LOAD_RECEIVER)
        ; add r10, r11
        ; test BYTE [r10 + view.shape_state_byte as i32],
            otter_vm::object::ShapeState::DICTIONARY_MASK as i8
        ; jz =>shaped
    );
    emit_dictionary_slot(
        ops,
        view,
        KEYED_LOAD_RECEIVER,
        9,
        [7, 8, 2],
        false,
        [miss, miss],
    );
    dynasm!(ops ; .arch x64
        ; mov Rq(PROBE_KEYED_RESULT), [rdi]
        ; jmp =>loaded
        ; =>shaped);
    // An Array reads its named bag.
    emit_array_bag(ops, view, 2, object, miss);
    emit_action_probe(
        ops,
        relocations,
        view,
        view.property_action_cache,
        9,
        PropertySourceAccess::Load,
        2,
        None,
        [1, 7, 8, 0],
        Some(PROBE_KEYED_RESULT),
        true,
        None,
        miss,
        loaded,
        loaded,
    );
    dynasm!(ops ; .arch x64 ; =>object);
    emit_action_probe(
        ops,
        relocations,
        view,
        view.property_action_cache,
        9,
        PropertySourceAccess::Load,
        2,
        None,
        [1, 7, 8, 0],
        Some(PROBE_KEYED_RESULT),
        false,
        None,
        miss,
        loaded,
        loaded,
    );
    dynasm!(ops ; .arch x64
        ; =>loaded
        ; xor Rd(PROBE_STATUS), Rd(PROBE_STATUS)
        ; jmp =>done
        ; =>miss
        ; mov Rd(PROBE_STATUS), 1
        ; =>done
        ; pop rdx ; pop r9 ; pop r8 ; pop rdi ; pop rcx
        ; ret);
}

/// A dictionary-backed Array bag uses the same own-slot probe and barrier
/// as an ordinary object. Clear the consumed key only on this branch. The
/// probe preserves it, so a zero key on a miss forbids both the prototype
/// walk and a dictionary append on the bag. Only the original Array may
/// complete those operations. A successfully decoded JS key is never zero.
fn emit_bag_dictionary(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    receiver: u8,
    key: u8,
    dictionary: DynamicLabel,
    miss: DynamicLabel,
) {
    let shaped = ops.new_dynamic_label();
    emit_load_u64(ops, 10, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; mov r11d, [Rq(receiver) + view.object_shape_byte as i32]
        ; test r11d, r11d ; jz =>miss
        ; and r10, Rq(receiver)
        ; add r10, r11
        ; test BYTE [r10 + view.shape_state_byte as i32],
            otter_vm::object::ShapeState::DICTIONARY_MASK as i8
        ; jz =>shaped
        ; xor Rd(key), Rd(key)
        ; jmp =>dictionary
        ; =>shaped
    );
}

/// Replace an Array receiver in `Rq(receiver)` with its named bag, the
/// storage its own named properties live in; jump to `object` for any other
/// receiver (the register untouched) and to `miss` for an Array without a
/// bag. Clobbers `r10`, `r11`.
fn emit_array_bag(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    receiver: u8,
    object: DynamicLabel,
    miss: DynamicLabel,
) {
    emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(receiver), r11 ; jnz =>object
        ; test Rq(receiver), Rq(receiver) ; jz =>object
        ; cmp BYTE [Rq(receiver)], view.array_layout.type_tag as i8 ; jne =>object
        ; mov r11d, [Rq(receiver) + view.array_layout.expando_byte as i32]
        ; test r11d, r11d ; jz =>miss
    );
    emit_load_u64(ops, 10, 0xffff_ffff_0000_0000);
    dynasm!(ops ; .arch x64
        ; and r10, Rq(receiver)
        ; add r11, r10
        ; mov Rq(receiver), r11
    );
}

/// `rdx == 0` once the value is stored with its barriers, else `rdx == 1`
/// and nothing written.
fn emit_keyed_store(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    label: DynamicLabel,
) {
    let appended = ops.new_dynamic_label();
    let stored = ops.new_dynamic_label();
    let miss = ops.new_dynamic_label();
    let dictionary_append = ops.new_dynamic_label();
    let dictionary = ops.new_dynamic_label();
    // Realign for the barrier calls.
    let object = ops.new_dynamic_label();
    dynasm!(ops ; .arch x64 ; =>label ; sub rsp, 8);
    emit_key_atom(ops, relocations, view, KEYED_STORE_KEY, 9, true, miss, miss);
    // A dictionary-mode receiver's writable own data slot is written in
    // place; its shape owns no field summary, so only the barrier follows.
    let shaped = ops.new_dynamic_label();
    emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(KEYED_STORE_RECEIVER), r11 ; jnz =>shaped
        ; test Rq(KEYED_STORE_RECEIVER), Rq(KEYED_STORE_RECEIVER) ; jz =>shaped
        ; cmp BYTE [Rq(KEYED_STORE_RECEIVER)], crate::entry::OBJECT_BODY_TYPE_TAG as i8
        ; jne =>shaped
        ; mov r11d, [Rq(KEYED_STORE_RECEIVER) + view.object_shape_byte as i32]
        ; test r11d, r11d ; jz =>shaped
    );
    emit_load_u64(ops, 10, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r10, Rq(KEYED_STORE_RECEIVER)
        ; add r10, r11
        ; test BYTE [r10 + view.shape_state_byte as i32],
            otter_vm::object::ShapeState::DICTIONARY_MASK as i8
        ; jz =>shaped
    );
    dynasm!(ops ; .arch x64 ; =>dictionary);
    emit_dictionary_slot(
        ops,
        view,
        KEYED_STORE_RECEIVER,
        9,
        [0, 7, 8],
        true,
        [miss, dictionary_append],
    );
    dynasm!(ops ; .arch x64
        ; mov [rax], Rq(KEYED_STORE_VALUE)
        ; jmp =>stored
        ; =>shaped);
    // An Array's own named data lives in its bag, written in place.
    emit_array_bag(ops, view, KEYED_STORE_RECEIVER, object, miss);
    emit_bag_dictionary(
        ops,
        view,
        KEYED_STORE_RECEIVER,
        KEYED_STORE_KEY,
        dictionary,
        miss,
    );
    emit_action_probe(
        ops,
        relocations,
        view,
        view.property_action_cache,
        9,
        PropertySourceAccess::Store,
        KEYED_STORE_RECEIVER,
        Some(KEYED_STORE_VALUE),
        [0, 7, 8, 1],
        None,
        true,
        None,
        miss,
        stored,
        appended,
    );
    dynasm!(ops ; .arch x64 ; =>object);
    // The probe's identity temporary (`rdi`) carries an appended child.
    emit_action_probe(
        ops,
        relocations,
        view,
        view.property_action_cache,
        9,
        PropertySourceAccess::Store,
        KEYED_STORE_RECEIVER,
        Some(KEYED_STORE_VALUE),
        [0, 7, 8, 1],
        None,
        false,
        None,
        miss,
        stored,
        appended,
    );
    dynasm!(ops ; .arch x64
        ; test edi, edi
        ; jz =>stored
        ; =>appended);
    emit_child_barrier(ops, relocations, view);
    dynasm!(ops ; .arch x64 ; =>stored);
    super::emit_template_value_barrier(ops, relocations, view, STORE_RECEIVER, STORE_VALUE);
    dynasm!(ops ; .arch x64
        ; xor edx, edx
        ; add rsp, 8
        ; ret
        ; =>dictionary_append
        ; test Rq(KEYED_STORE_KEY), Rq(KEYED_STORE_KEY) ; jz =>miss
        ; mov r8, Rq(KEYED_STORE_KEY)
        ; mov rcx, Rq(KEYED_STORE_VALUE)
        ; mov rdx, r8
        ; mov rdi, [r15 + crate::entry::THREAD_OFFSET as i32]
        ; mov rdi, [rdi + crate::entry::VM_THREAD_GC_HEAP_OFFSET as i32]
    );
    emit_load_runtime_stub(
        ops,
        relocations,
        otter_vm::runtime_stubs::DICTIONARY_STRING_STORE_LEAF.entry_addr() as u64,
        abi::STUB_DICTIONARY_STRING_STORE_LEAF,
    );
    emit_runtime_call(ops, abi::STUB_DICTIONARY_STRING_STORE_LEAF);
    dynasm!(ops ; .arch x64
        ; add rsp, 8
        ; ret
        ; =>miss
        ; mov edx, 1
        ; add rsp, 8
        ; ret);
}

/// The fit of `CONCAT_LHS + CONCAT_RHS` for two strings, placed by the
/// `CONCAT_SITE` record: `edx` is
/// zero with the new string in `CONCAT_RESULT`, or one when it does not fit
/// and nothing was published. Neither collects nor calls out.
fn emit_concat(ops: &mut Assembler, view: &JitCompileSnapshot, label: DynamicLabel) {
    let miss = ops.new_dynamic_label();
    dynasm!(ops ; .arch x64 ; =>label);
    // A record places by its run-time decision, never in old space.
    let old_cons = crate::x86_64::allocation::emit_concat(
        ops,
        15,
        view.string_layout,
        [
            crate::allocation::AllocationValue::Register(CONCAT_LHS),
            crate::allocation::AllocationValue::Register(CONCAT_RHS),
        ]
        .into(),
        crate::allocation::LabRegisters {
            buffer: 6,
            candidate: CONCAT_RESULT,
            end: 9,
            scratch: 1,
            size: 11,
        },
        crate::allocation::ConcatPlacement::Record(CONCAT_SITE),
        miss,
    );
    debug_assert!(old_cons.is_none());
    dynasm!(ops
        ; .arch x64
        ; xor edx, edx
        ; ret
        ; =>miss
        ; mov edx, 1
        ; ret
    );
}

/// Load dispatch shared by the load and method routines; a hit leaves the
/// value in `rax` and jumps to `loaded`.
fn emit_load_handlers(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    loaded: DynamicLabel,
    miss: DynamicLabel,
) {
    let megamorphic = ops.new_dynamic_label();
    property_ic::emit_slot_load(
        ops,
        view,
        LOAD_RECEIVER,
        LOAD_SLOT,
        [8, 9, 1],
        0,
        megamorphic,
        miss,
        loaded,
    );
    dynasm!(ops ; .arch x64
        ; =>megamorphic
        ; mov r9d, [Rq(LOAD_SLOT) + IC.atom_byte as i32]);
    emit_action_probe(
        ops,
        relocations,
        view,
        view.property_action_cache,
        9,
        PropertySourceAccess::Load,
        LOAD_RECEIVER,
        None,
        [1, 7, 8, 0],
        Some(0),
        false,
        None,
        miss,
        loaded,
        loaded,
    );
}

fn emit_load(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    transitions: &crate::entry::TransitionTable,
    view: &JitCompileSnapshot,
    label: DynamicLabel,
) {
    let loaded = ops.new_dynamic_label();
    let miss = ops.new_dynamic_label();
    dynasm!(ops ; .arch x64 ; =>label);
    emit_load_handlers(ops, relocations, view, loaded, miss);
    dynasm!(ops ; .arch x64
        ; =>loaded
        ; xor edx, edx
        ; ret
        ; =>miss
        ; sub rsp, 8
        ; mov rdx, [Rq(LOAD_SLOT) + IC.site_byte as i32]
        ; mov rdi, r15);
    emit_load_runtime_stub(
        ops,
        relocations,
        transitions.entry(abi::STUB_JIT_LOAD_PROPERTY),
        abi::STUB_JIT_LOAD_PROPERTY,
    );
    emit_runtime_call(ops, abi::STUB_JIT_LOAD_PROPERTY);
    dynasm!(ops ; .arch x64 ; add rsp, 8 ; ret);
}

/// `rdx == 0` with a closure or native function in `rax`, else `rdx == 1`.
/// Leaf code: no call, no allocation.
fn emit_method(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    label: DynamicLabel,
) {
    let loaded = ops.new_dynamic_label();
    let miss = ops.new_dynamic_label();
    let callable = ops.new_dynamic_label();
    dynasm!(ops ; .arch x64 ; =>label);
    emit_load_handlers(ops, relocations, view, loaded, miss);
    dynasm!(ops ; .arch x64 ; =>loaded);
    emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test rax, r11 ; jnz =>miss
        ; test rax, rax ; jz =>miss
        ; movzx r11d, BYTE [rax]
        ; cmp r11d, i32::from(otter_vm::closure::JS_CLOSURE_BODY_TYPE_TAG) ; je =>callable
        ; cmp r11d, i32::from(otter_vm::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG)
        ; jne =>miss
        ; =>callable
        ; xor edx, edx
        ; ret
        ; =>miss
        ; mov edx, 1
        ; ret);
}

/// The child-shape edge barrier for a published compressed shape in `edi`,
/// preserving the receiver and value around the collecting-free call.
fn emit_child_barrier(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
) {
    emit_load_u64(ops, 11, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r11, Rq(STORE_RECEIVER) ; mov r8d, edi ; add r8, r11
        ; sub rsp, 16
        ; mov [rsp], Rq(STORE_RECEIVER)
        ; mov [rsp + 8], Rq(STORE_VALUE));
    super::emit_template_value_barrier(ops, relocations, view, STORE_RECEIVER, 8);
    dynasm!(ops ; .arch x64
        ; mov Rq(STORE_RECEIVER), [rsp]
        ; mov Rq(STORE_VALUE), [rsp + 8]
        ; add rsp, 16);
}

fn emit_store(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    transitions: &crate::entry::TransitionTable,
    view: &JitCompileSnapshot,
    label: DynamicLabel,
) {
    let megamorphic = ops.new_dynamic_label();
    let slot_stored = ops.new_dynamic_label();
    let appended = ops.new_dynamic_label();
    let stored = ops.new_dynamic_label();
    let miss = ops.new_dynamic_label();
    // Realign for the barrier and miss calls; the slot survives in the pad
    // word because the megamorphic probe reuses its register.
    dynasm!(ops ; .arch x64
        ; =>label
        ; sub rsp, 8
        ; mov [rsp], Rq(STORE_SLOT));
    property_ic::emit_slot_store(
        ops,
        relocations,
        view,
        STORE_RECEIVER,
        STORE_VALUE,
        STORE_SLOT,
        [8, 9, 7],
        megamorphic,
        miss,
        slot_stored,
    );
    dynasm!(ops ; .arch x64
        ; =>megamorphic
        ; mov r9d, [Rq(STORE_SLOT) + IC.atom_byte as i32]);
    // The probe's identity temporary (`rdi`) carries an appended child,
    // matching the slot's child register.
    emit_action_probe(
        ops,
        relocations,
        view,
        view.property_action_cache,
        9,
        PropertySourceAccess::Store,
        STORE_RECEIVER,
        Some(STORE_VALUE),
        [0, 7, 8, 1],
        None,
        false,
        Some(0),
        miss,
        stored,
        appended,
    );
    dynasm!(ops ; .arch x64
        ; =>slot_stored
        ; mov Rq(STORE_RECEIVER), Rq(STORE_SLOT)
        ; test edi, edi
        ; jz =>stored
        ; =>appended);
    emit_child_barrier(ops, relocations, view);
    dynasm!(ops ; .arch x64 ; =>stored);
    super::emit_template_value_barrier(ops, relocations, view, STORE_RECEIVER, STORE_VALUE);
    dynasm!(ops ; .arch x64
        ; xor edx, edx
        ; add rsp, 8
        ; ret
        ; =>miss
        ; mov Rq(STORE_SLOT), [rsp]
        ; mov rcx, [Rq(STORE_SLOT) + IC.site_byte as i32]
        ; mov rdi, r15);
    emit_load_runtime_stub(
        ops,
        relocations,
        transitions.entry(abi::STUB_JIT_STORE_PROPERTY),
        abi::STUB_JIT_STORE_PROPERTY,
    );
    emit_runtime_call(ops, abi::STUB_JIT_STORE_PROPERTY);
    dynasm!(ops ; .arch x64 ; add rsp, 8 ; ret);
}
