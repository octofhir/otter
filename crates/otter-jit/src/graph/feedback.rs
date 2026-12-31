//! Reading the compile snapshot's per-site feedback as speculation the graph
//! builder can emit directly.
//!
//! # Contents
//! - [`OwnDataLoad`] / [`own_data_load`] — a named load whose selected
//!   storage shapes keep one own data slot at the same location.
//! - [`named_load_memory`] classifies the complete selected program bank and
//!   records the defining slots for a polymorphic own-field load.
//! - [`initial_receiver_store`] resolves a writable constructor field
//!   from the proved allocation layout and the source atom.
//! - [`own_data_store`] — the same for a store into an existing writable
//!   slot.
//! - [`NamedLoadPrograms`] / [`named_load_programs`] — source-owned indices
//!   of load programs compatible with the receiver's known ordinary shapes.
//!   Each reads the receiver, a guarded holder, a pinned intrinsic prototype,
//!   a live Array expando, a closure's own `prototype` slot, an exotic
//!   body's own data slot, or a shape-proved dictionary-mode receiver's key
//!   table.
//! - [`body_slot_store`] — a store site whose only program writes an exotic
//!   body's own data slot.
//! - [`named_store_programs`] — any store whose every program writes an
//!   existing writable slot of ordinary storage or appends one through
//!   a guarded shape transition into its persistent inline capacity.
//!
//! # Invariants
//! - A load excludes a program only when its first receiver proof is
//!   incompatible with the known ordinary shapes. Without that knowledge,
//!   every installed program participates.
//! - Every selected program is understood; an unknown compatible program
//!   keeps the site generic. The four-program bound applies after selection.
//! - Program indices retain their order in the exact source snapshot.
//! - Mutually exclusive leading shape guards can share a receiver map read.
//! - Single-slot specializations agree on the entire shape-owned FieldLocation:
//!   both storage bank and relative word index, not only the byte displacement.
//! - Array-expando shapes describe storage, never the source receiver. Known
//!   ordinary receiver shapes cannot select them, and they grant no inherited,
//!   absent-key or append proof on the original array.
//!
//! # See also
//! - `otter_vm::jit::JitCacheIrProgram` — the program format read here.
//! - [`super::builder`] — the consumer.

use super::ir::NamedLoadMemory;
use otter_vm::JitCompileSnapshot;
use otter_vm::jit::{JitCacheIrOp, PropertyStorageProjection};
use smallvec::SmallVec;

/// A named load from one own data slot of up to four receiver shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnDataLoad {
    /// Storage shape belongs to this projection, never the source receiver by accident.
    pub(crate) projection: PropertyStorageProjection,
    /// Compressed shape handles.
    pub(crate) shapes: SmallVec<[u32; 4]>,
    /// Immutable storage bank and bank-relative word index.
    pub(crate) field: otter_vm::object::FieldLocation,
    /// The key's atom: every program of one site names the same property.
    pub(crate) atom: u32,
}

/// Native load programs selected from one source-owned feedback bank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedLoadPrograms {
    /// Indices in the source snapshot's unmodified program bank.
    pub(crate) programs: SmallVec<[u32; 4]>,
    /// Ordinary shapes proved by the selected programs, when all start with
    /// an ordinary receiver shape guard.
    pub(crate) receiver_shapes: Option<SmallVec<[u32; 4]>>,
    /// Whether a selected program probes a dictionary-mode receiver's key
    /// table.
    pub(crate) dictionary: bool,
    /// Only a proof shared by all selected arms may narrow invalidation.
    pub(crate) memory: NamedLoadMemory,
    /// Nonempty only for own fields. The builder consumes these for type
    /// bounds, then retains only the memory classification in the IR.
    pub(crate) fields: OwnFields,
}

/// Select programs whose first receiver proof can match an ordinary object
/// of a known shape, at most four, observed receivers ahead of the pinned
/// intrinsic prototypes. An unrecognized proof stays selected for validation.
/// A function's bag program stands only with others of its kind: beside an
/// ordinary receiver's it is left out, as the site's unseen receivers are.
fn load_program_indices(
    programs: &[otter_vm::JitCacheIrProgram],
    receivers: Option<&[u32]>,
) -> Option<SmallVec<[u32; 4]>> {
    let function_bag = |program: &otter_vm::JitCacheIrProgram| {
        matches!(
            program.ops.first(),
            Some(JitCacheIrOp::LoadFunctionBag {
                object: 0,
                result: 1
            })
        )
    };
    let only_bags = programs.iter().all(function_bag);
    let mut candidates: SmallVec<[u32; 8]> = SmallVec::new();
    for (index, program) in programs.iter().enumerate() {
        if function_bag(program) && (!only_bags || receivers.is_some()) {
            // Known ordinary receiver shapes exclude function cells.
            continue;
        }
        if let Some(receivers) = receivers {
            match program.ops.first() {
                Some(JitCacheIrOp::GuardShape { object: 0, shape })
                    if !receivers.contains(shape) =>
                {
                    continue;
                }
                Some(JitCacheIrOp::LoadIntrinsicPrototype {
                    object: 0,
                    result: 1,
                    target,
                }) if target.is_generated_receiver()
                    && u32::from(target.type_tag) != crate::entry::OBJECT_BODY_TYPE_TAG =>
                {
                    // Admitted intrinsic body tags are disjoint from the
                    // ordinary object cells established by shape proofs.
                    continue;
                }
                Some(JitCacheIrOp::LoadNumberPrototype { .. }) => continue,
                Some(JitCacheIrOp::LoadArrayExpando {
                    object: 0,
                    result: 1,
                    ..
                }) => {
                    // Known ordinary receiver shapes exclude actual Array cells,
                    // but never compare those shapes to the bag's shape token.
                    continue;
                }
                Some(JitCacheIrOp::LoadTypedArrayStart {
                    object: 0,
                    result: 1,
                }) => {
                    // Known ordinary receiver shapes exclude typed views.
                    continue;
                }
                Some(
                    JitCacheIrOp::LoadClosurePrototype { object: 0 }
                    | JitCacheIrOp::LoadBodySlot { object: 0, .. },
                ) if program.ops.len() == 1 => {
                    continue;
                }
                _ => {}
            }
        }
        candidates.push(u32::try_from(index).ok()?);
    }
    // The receivers the site's cache observed come first. Pinned intrinsic
    // prototypes, which every site of a name carries whether or not it met
    // their receivers, fill the remaining places.
    let speculative = |index: &u32| {
        matches!(
            programs[*index as usize].ops.first(),
            Some(
                JitCacheIrOp::LoadIntrinsicPrototype { .. }
                    | JitCacheIrOp::LoadNumberPrototype { .. }
            )
        )
    };
    if candidates.len() > 4 {
        let observed = candidates
            .iter()
            .filter(|index| !speculative(index))
            .count();
        if observed > 4 {
            return None;
        }
        let mut room = 4 - observed;
        candidates.retain(|index| {
            if !speculative(index) {
                return true;
            }
            let keep = room > 0;
            room = room.saturating_sub(1);
            keep
        });
    }
    let selected: SmallVec<[u32; 4]> = candidates.into_iter().collect();
    (!selected.is_empty()).then_some(selected)
}

/// Storage and ordinary own-slot suffix of a complete field program.
fn own_storage_program(
    program: &otter_vm::JitCacheIrProgram,
) -> (PropertyStorageProjection, u8, &[JitCacheIrOp]) {
    if let Some((
        JitCacheIrOp::LoadArrayExpando {
            object: 0,
            result: 1,
            ..
        },
        rest,
    )) = program.ops.split_first()
    {
        (PropertyStorageProjection::ArrayExpando, 1, rest)
    } else if let Some((
        JitCacheIrOp::LoadFunctionBag {
            object: 0,
            result: 1,
        },
        rest,
    )) = program.ops.split_first()
    {
        (PropertyStorageProjection::LookupStart, 1, rest)
    } else {
        (PropertyStorageProjection::Receiver, 0, &program.ops)
    }
}

fn own_field_program(
    program: &otter_vm::JitCacheIrProgram,
) -> Option<(
    PropertyStorageProjection,
    u32,
    otter_vm::object::FieldLocation,
    u32,
)> {
    let (projection, operand, ops) = own_storage_program(program);
    let [
        JitCacheIrOp::GuardShape {
            object: shape_operand,
            shape,
        },
        JitCacheIrOp::GuardAtomSlot {
            object: slot_operand,
            atom,
            field,
            writable: false,
        },
        JitCacheIrOp::LoadField {
            object: load_operand,
            field: load_field,
        },
    ] = *ops
    else {
        return None;
    };
    (shape_operand == operand
        && slot_operand == operand
        && load_operand == operand
        && field == load_field)
        .then_some((projection, shape, field, atom))
}

type OwnFields = SmallVec<[(u32, otter_vm::object::FieldLocation); 4]>;

/// Use the same complete slot proof for alias analysis and value bounds.
/// Different physical offsets are fine. Projected storage, mixed atoms,
/// dictionary lookups and inherited holders require their other guards.
fn named_load_memory(
    programs: &[otter_vm::JitCacheIrProgram],
    selected: &[u32],
    site_atom: Option<u32>,
    ordinary: bool,
) -> (NamedLoadMemory, OwnFields) {
    if ordinary {
        let mut atom = site_atom;
        let fields: Option<OwnFields> = selected
            .iter()
            .map(|&index| {
                let (storage, shape, field, key) = own_field_program(&programs[index as usize])?;
                (storage == PropertyStorageProjection::Receiver && *atom.get_or_insert(key) == key)
                    .then_some((shape, field))
            })
            .collect();
        if let (Some(key), Some(fields)) = (atom, fields) {
            return (NamedLoadMemory::OwnField(key), fields);
        }
        return (NamedLoadMemory::GuardedObject, OwnFields::new());
    }
    if let Some(atom) = site_atom
        && selected.iter().all(|&index| {
            matches!(
                programs[index as usize].ops.as_ref(),
                [JitCacheIrOp::LoadIntrinsicPrototype { target, .. }, ..,
                 JitCacheIrOp::GuardAtomSlot { object: 1, atom: key, field, writable: false },
                 JitCacheIrOp::LoadField { object: 1, field: loaded }]
                    if target.type_tag == otter_vm::string::JS_STRING_BODY_TYPE_TAG
                        && *key == atom && field == loaded
            )
        })
    {
        return (NamedLoadMemory::StringPrototype(atom), OwnFields::new());
    }
    (NamedLoadMemory::General, OwnFields::new())
}

/// The own-data load the site at `byte_pc` observed, if every selected
/// program reads one own slot and all agree on its complete location.
pub(crate) fn own_data_load(
    view: &JitCompileSnapshot,
    byte_pc: u32,
    receivers: Option<&[u32]>,
) -> Option<OwnDataLoad> {
    let programs = view.property_programs.get(&byte_pc)?;
    let selected = load_program_indices(programs, receivers)?;
    let mut shapes = SmallVec::new();
    let mut location = None;
    let mut atom = None;
    let mut projection = None;
    for index in selected {
        let program = &programs[index as usize];
        let (storage, shape, field, slot_atom) = own_field_program(program)?;
        if projection.is_some_and(|known| known != storage) {
            return None;
        }
        projection = Some(storage);
        i32::try_from(field.byte_offset()).ok()?;
        if location.is_some_and(|known| known != field)
            || atom.is_some_and(|known| known != slot_atom)
        {
            return None;
        }
        location = Some(field);
        atom = Some(slot_atom);
        if !shapes.contains(&shape) {
            shapes.push(shape);
        }
    }
    Some(OwnDataLoad {
        projection: projection?,
        shapes,
        field: location?,
        atom: atom?,
    })
}

/// The receiver shapes of a named site whose every program found the key
/// as the receiver's own data field: each shape fixes that the key is
/// present, whatever slot holds it.
pub(crate) fn own_key_shapes(
    view: &JitCompileSnapshot,
    byte_pc: u32,
) -> Option<SmallVec<[u32; 4]>> {
    let programs = view.property_programs.get(&byte_pc)?;
    if programs.is_empty() || programs.len() > 4 {
        return None;
    }
    programs
        .iter()
        .map(|program| match &*program.ops {
            [
                JitCacheIrOp::GuardShape { object: 0, shape },
                JitCacheIrOp::GuardAtomSlot { object: 0, .. },
                JitCacheIrOp::LoadField { object: 0, .. },
            ] => Some(*shape),
            _ => None,
        })
        .collect()
}

/// Resolve an ordinary store on the exact layout a constructor allocated.
/// Feedback may contain only transitions from warmup or no program at all.
/// The new receiver's family guard proves the initial shape. A current
/// singleton shape proof excludes intervening layout changes. The source
/// atom and defining record together prove an existing writable data slot.
pub(super) fn initial_receiver_store(
    view: &JitCompileSnapshot,
    byte_pc: u32,
    receivers: Option<&[u32]>,
    plan: otter_vm::jit::JitReceiverAllocationPlan,
) -> Option<OwnDataLoad> {
    let [shape] = receivers? else { return None };
    if *shape == 0
        || *shape != plan.receiver_shape
        || plan.initial_field_count > plan.inline_capacity
    {
        return None;
    }
    let atom = view.property_accesses.get(&byte_pc)?.atom;
    let field = (0..u32::from(plan.initial_field_count))
        .map(otter_vm::object::FieldLocation::inline)
        .find(|field| {
            view.field_types
                .get(&(*shape, *field))
                .is_some_and(|record| record.writable_atom == Some(atom))
        })?;
    Some(OwnDataLoad {
        projection: PropertyStorageProjection::Receiver,
        shapes: smallvec::smallvec![*shape],
        field,
        atom,
    })
}

/// The existing writable own data slot every receiver shape the store site
/// at `byte_pc` observed writes, if all agree on its offset. With
/// `receivers`, the shapes the receiver is already proved to have, only the
/// programs of those shapes count.
pub(crate) fn own_data_store(
    view: &JitCompileSnapshot,
    byte_pc: u32,
    receivers: Option<&[u32]>,
) -> Option<OwnDataLoad> {
    let programs = view.property_programs.get(&byte_pc)?;
    if programs.is_empty() || programs.len() > 4 {
        return None;
    }
    let mut shapes = SmallVec::new();
    let mut location = None;
    let mut atom = None;
    let mut projection = None;
    for program in programs {
        if let (Some(receivers), Some(JitCacheIrOp::GuardShape { object: 0, shape })) =
            (receivers, program.ops.first())
            && !receivers.contains(shape)
        {
            continue;
        }
        let (storage, operand, ops) = own_storage_program(program);
        if projection.is_some_and(|known| known != storage) {
            return None;
        }
        projection = Some(storage);
        let [
            JitCacheIrOp::GuardShape {
                object: shape_operand,
                shape,
            },
            JitCacheIrOp::GuardAtomSlot {
                object: slot_operand,
                atom: slot_atom,
                field,
                writable: true,
            },
            JitCacheIrOp::StoreField {
                object: store_operand,
                field: store_byte,
            },
        ] = ops
        else {
            return None;
        };
        if *shape_operand != operand
            || *slot_operand != operand
            || *store_operand != operand
            || field != store_byte
        {
            return None;
        }
        let (shape, field) = (*shape, *field);
        i32::try_from(field.byte_offset()).ok()?;
        if location.is_some_and(|known| known != field)
            || atom.is_some_and(|known| known != *slot_atom)
        {
            return None;
        }
        location = Some(field);
        atom = Some(*slot_atom);
        if !shapes.contains(&shape) {
            shapes.push(shape);
        }
    }
    Some(OwnDataLoad {
        projection: projection?,
        shapes,
        field: location?,
        atom: atom?,
    })
}

/// The selected load programs of the site at `byte_pc`, when every one
/// proves its receiver and reads one data slot through generated operations:
/// the receiver (operand 0) or its holder (operand 1) — a guarded prototype
/// holder, a pinned intrinsic prototype or a typed view's lookup start —
/// ending in one field read, a closure's own `prototype` slot, or a
/// dictionary-mode receiver's own table or proven absence.
pub(crate) fn named_load_programs(
    view: &JitCompileSnapshot,
    byte_pc: u32,
    receivers: Option<&[u32]>,
) -> Option<NamedLoadPrograms> {
    let programs = view.property_programs.get(&byte_pc)?;
    let selected = load_program_indices(programs, receivers)?;
    for &index in &selected {
        let program = &programs[index as usize];
        // Number primitives select a pinned ordinary prototype. A shape
        // proves own data, and a retained chain proof authorizes absence.
        if matches!(
            program.ops.first(),
            Some(JitCacheIrOp::LoadNumberPrototype { .. })
        ) {
            let rest = &program.ops[1..];
            if matches!(
                rest,
                [
                    JitCacheIrOp::GuardShape { object: 1, .. },
                    JitCacheIrOp::LoadUndefined
                ] | [
                    JitCacheIrOp::GuardShape { object: 1, .. },
                    JitCacheIrOp::GuardPrototypeValidity { .. },
                    JitCacheIrOp::LoadUndefined
                ]
            ) {
                continue;
            }
        }
        // A closure's own `prototype` slot read stands alone.
        if let [JitCacheIrOp::LoadClosurePrototype { object: 0 }] = *program.ops {
            continue;
        }
        // So does a dictionary-mode receiver's key-table read behind its
        // shape proof.
        if let [
            JitCacheIrOp::GuardShape { object: 0, .. },
            JitCacheIrOp::LoadDictionaryField { object: 0, .. },
        ] = *program.ops
        {
            continue;
        }
        // A key that dictionary-mode receiver's table lacks, absent along
        // the chain too.
        if let [
            JitCacheIrOp::GuardShape { object: 0, .. },
            JitCacheIrOp::GuardDictionaryAbsent { object: 0, .. },
            ref rest @ ..,
        ] = *program.ops
            && matches!(
                rest,
                [JitCacheIrOp::LoadUndefined]
                    | [
                        JitCacheIrOp::GuardPrototypeValidity { .. },
                        JitCacheIrOp::LoadUndefined
                    ]
            )
        {
            continue;
        }
        // So does an exotic body's own data slot read.
        if let [JitCacheIrOp::LoadBodySlot { object: 0, slot }] = *program.ops {
            if !slot.is_generated(false) {
                return None;
            }
            continue;
        }
        let mut holder = false;
        let (last, guards) = program.ops.split_last()?;
        let JitCacheIrOp::LoadField { object, .. } = *last else {
            return None;
        };
        for (index, op) in guards.iter().enumerate() {
            match *op {
                JitCacheIrOp::LoadIntrinsicPrototype {
                    object: 0,
                    result: 1,
                    target,
                } if index == 0 && target.is_generated_receiver() => holder = true,
                JitCacheIrOp::LoadNumberPrototype { .. } if index == 0 => holder = true,
                JitCacheIrOp::LoadArrayExpando {
                    object: 0,
                    result: 1,
                    ..
                } if index == 0 => holder = true,
                JitCacheIrOp::LoadTypedArrayStart {
                    object: 0,
                    result: 1,
                } if index == 0 => holder = true,
                JitCacheIrOp::LoadPrototypeHolder { result: 1, .. } => holder = true,
                JitCacheIrOp::GuardPrototypeValidity { .. } => {}
                // A dictionary-mode receiver's table lacks the key its
                // prototype holder serves.
                JitCacheIrOp::GuardDictionaryAbsent { object: 0, .. } if index == 1 => {}
                JitCacheIrOp::GuardShape { object, .. }
                    if object == 0 || (object == 1 && holder) => {}
                JitCacheIrOp::GuardDictionaryLayout { object: 1, .. } if holder => {}
                JitCacheIrOp::GuardAtomSlot {
                    object,
                    writable: false,
                    ..
                } if object == 0 || (object == 1 && holder) => {}
                _ => return None,
            }
        }
        if object > 1 || (object == 1 && !holder) {
            return None;
        }
        // An ordinary receiver must be proved before its field is read.
        let intrinsic = matches!(
            program.ops.first(),
            Some(
                JitCacheIrOp::LoadIntrinsicPrototype { .. }
                    | JitCacheIrOp::LoadNumberPrototype { .. }
                    | JitCacheIrOp::LoadArrayExpando { .. }
                    | JitCacheIrOp::LoadTypedArrayStart { .. }
            )
        );
        if !intrinsic
            && !matches!(
                program.ops.first(),
                Some(JitCacheIrOp::GuardShape { object: 0, .. })
            )
        {
            return None;
        }
    }
    let receiver_shapes: Option<SmallVec<[u32; 4]>> = selected
        .iter()
        .map(|&index| match programs[index as usize].ops.first() {
            Some(JitCacheIrOp::GuardShape { object: 0, shape }) => Some(*shape),
            _ => None,
        })
        .collect();
    let dictionary = selected.iter().any(|&index| {
        programs[index as usize].ops.iter().any(|op| {
            matches!(
                op,
                JitCacheIrOp::LoadDictionaryField { .. }
                    | JitCacheIrOp::GuardDictionaryAbsent { .. }
            )
        })
    });
    let (memory, fields) = named_load_memory(
        programs,
        &selected,
        view.property_accesses.get(&byte_pc).map(|site| site.atom),
        receiver_shapes.is_some(),
    );
    Some(NamedLoadPrograms {
        programs: selected,
        receiver_shapes,
        dictionary,
        memory,
        fields,
    })
}

/// The exotic body slot the store site at `byte_pc` writes, when its only
/// program is that write: the site saw no ordinary receiver.
pub(crate) fn body_slot_store(
    view: &JitCompileSnapshot,
    byte_pc: u32,
) -> Option<otter_vm::jit::JitBodySlot> {
    match view.property_programs.get(&byte_pc)?.as_slice() {
        [program] => match *program.ops {
            [JitCacheIrOp::StoreBodySlot { object: 0, slot }] if slot.is_generated(true) => {
                Some(slot)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The programs a `StoreNamedProperty` node of the site at `byte_pc` runs:
/// the site's own, or for a `proved` node the source's one program for its
/// proved `receiver_shape`.
/// Whether a named store emits at least one program and each first guards
/// the receiver's exact shape.
pub(crate) fn store_programs_guard_receiver<'a>(
    programs: impl IntoIterator<Item = &'a otter_vm::JitCacheIrProgram>,
) -> bool {
    let mut any = false;
    for program in programs {
        if !matches!(
            program.ops.first(),
            Some(JitCacheIrOp::GuardShape { object: 0, .. })
        ) {
            return false;
        }
        any = true;
    }
    any
}

/// Distinct leading receiver shapes in program order. A receiver failing a
/// suffix guard cannot match another program in this selection.
pub(crate) fn dispatch_receiver_shapes<'a>(
    programs: impl IntoIterator<Item = &'a otter_vm::JitCacheIrProgram>,
) -> Option<SmallVec<[u32; 4]>> {
    let mut shapes = SmallVec::new();
    for program in programs {
        let Some(JitCacheIrOp::GuardShape { object: 0, shape }) = program.ops.first() else {
            return None;
        };
        if shapes.contains(shape) {
            return None;
        }
        shapes.push(*shape);
    }
    (shapes.len() > 1).then_some(shapes)
}

pub(crate) fn store_node_programs(
    view: &JitCompileSnapshot,
    byte_pc: u32,
    receiver_shape: Option<u32>,
    proved: bool,
) -> Option<&[otter_vm::JitCacheIrProgram]> {
    if proved {
        let program = view.proved_store_program(byte_pc, receiver_shape?)?;
        return Some(std::slice::from_ref(program));
    }
    view.property_programs.get(&byte_pc).map(Vec::as_slice)
}

/// The store programs of the site at `byte_pc`, when every one proves an
/// ordinary receiver by shape and either writes an existing writable own
/// slot, or appends the slot within the receiver's storage and publishes the
/// child shape, with its prototype chain proved by validity cell, holder
/// shapes or a null link.
///
/// An overflow append may need to allocate or grow the suffix slab: a
/// receiver shape alone does not prove resident storage. A receiver the
/// program proves that lacks it completes the same append through the
/// committed cached store, which collects; [`store_programs_grow`] tells the
/// builder so.
pub(crate) fn named_store_programs(
    view: &JitCompileSnapshot,
    byte_pc: u32,
) -> Option<(PropertyStorageProjection, &[otter_vm::JitCacheIrProgram])> {
    let programs = view.property_programs.get(&byte_pc)?;
    if programs.is_empty() || programs.len() > 4 {
        return None;
    }
    let mut projection = None;
    for program in programs {
        let (storage, operand, ops) = own_storage_program(program);
        if projection.is_some_and(|known| known != storage) {
            return None;
        }
        projection = Some(storage);
        if !matches!(
            ops.first(),
            Some(JitCacheIrOp::GuardShape { object, .. }) if *object == operand
        ) {
            return None;
        }
        let mut holder = false;
        let mut stored = false;
        let mut published = false;
        let mut receiver_shape = None;
        let mut stored_field = None;
        for op in ops {
            if published {
                return None;
            }
            match *op {
                JitCacheIrOp::LoadPrototypeHolder { result: 1, .. } if !stored => holder = true,
                JitCacheIrOp::GuardPrototypeValidity { .. } if !stored => {}
                JitCacheIrOp::GuardShape { object, shape }
                    if !stored
                        && (object == operand || (operand == 0 && object == 1 && holder)) =>
                {
                    if object == operand {
                        receiver_shape = Some(shape);
                    }
                }
                JitCacheIrOp::GuardPrototypeNull { object }
                    if !stored
                        && (object == operand || (operand == 0 && object == 1 && holder)) => {}
                JitCacheIrOp::GuardAtomSlot {
                    object,
                    writable: true,
                    ..
                } if !stored && object == operand => {}
                JitCacheIrOp::GuardExtensible { object: 0, .. } if !stored && operand == 0 => {}
                JitCacheIrOp::StoreField { object, field, .. } if !stored && object == operand => {
                    stored = true;
                    stored_field = Some(field);
                }
                JitCacheIrOp::PublishShape { object: 0, shape } if stored && operand == 0 => {
                    published = true;
                    receiver_shape = Some(shape);
                }
                _ => return None,
            }
        }
        if !stored {
            return None;
        }
        view.field_types.get(&(receiver_shape?, stored_field?))?;
    }
    Some((projection?, programs))
}

/// Whether one of `programs` appends a suffix slot, whose storage a proved
/// receiver may lack.
pub(crate) fn store_programs_grow<'p>(
    mut programs: impl Iterator<Item = &'p otter_vm::JitCacheIrProgram>,
) -> bool {
    programs.any(|program| {
        program.ops.iter().any(|op| {
            matches!(*op, JitCacheIrOp::GuardExtensible { object: 0, field } if !field.is_inline())
        })
    })
}

/// Select a complete ordinary inline append. The VM's StoreTransition
/// producer has verified exact immutable parent/count/capacity/slot geometry.
/// Every prototype/extensibility guard remains before the first write.
pub(crate) fn inline_store_transition(program: &otter_vm::JitCacheIrProgram) -> bool {
    if !matches!(
        program.ops.first(),
        Some(JitCacheIrOp::GuardShape { object: 0, .. })
    ) || !matches!(
        program.ops.last(),
        Some(JitCacheIrOp::PublishShape { object: 0, .. })
    ) {
        return false;
    }
    let mut fields = program.ops.iter().filter_map(|op| match *op {
        JitCacheIrOp::StoreField { object: 0, field } => Some(field),
        _ => None,
    });
    let Some(field) = fields.next() else {
        return false;
    };
    fields.next().is_none()
        && field.is_inline()
        && program.ops.iter().any(|op| {
            matches!(*op,
        JitCacheIrOp::GuardExtensible { object: 0, field: guarded } if guarded == field)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_vm::object::FieldLocation;

    fn own_program(shape: u32, field: FieldLocation) -> otter_vm::JitCacheIrProgram {
        otter_vm::JitCacheIrProgram {
            ops: vec![
                JitCacheIrOp::GuardShape { object: 0, shape },
                JitCacheIrOp::GuardAtomSlot {
                    object: 0,
                    atom: 1,
                    field,
                    writable: false,
                },
                JitCacheIrOp::LoadField { object: 0, field },
            ]
            .into_boxed_slice(),
        }
    }

    #[test]
    fn expando_shapes_are_storage_proofs_and_never_receiver_selection() {
        let mut view = JitCompileSnapshot::without_feedback(1, 0, 1, Vec::new());
        let field = FieldLocation::inline(0);
        view.array_layout = otter_vm::jit::JitArrayLayout::current();
        view.property_programs.insert(
            0,
            vec![otter_vm::JitCacheIrProgram {
                ops: Box::new([
                    JitCacheIrOp::LoadArrayExpando {
                        object: 0,
                        result: 1,
                        layout: view.array_layout,
                    },
                    JitCacheIrOp::GuardShape {
                        object: 1,
                        shape: 128,
                    },
                    JitCacheIrOp::GuardAtomSlot {
                        object: 1,
                        atom: 1,
                        field,
                        writable: false,
                    },
                    JitCacheIrOp::LoadField { object: 1, field },
                ]),
            }],
        );
        let access = own_data_load(&view, 0, None).unwrap();
        assert_eq!(access.projection, PropertyStorageProjection::ArrayExpando);
        assert_eq!(access.shapes.as_slice(), &[128]);
        assert!(
            own_data_load(&view, 0, Some(&[128])).is_none(),
            "ordinary receiver shape never means Array bag identity"
        );
        assert_eq!(
            named_load_programs(&view, 0, None).unwrap().receiver_shapes,
            None
        );
    }

    #[test]
    fn shape_dispatch_requires_mutually_exclusive_programs() {
        let first = own_program(128, FieldLocation::inline(0));
        let other = own_program(256, FieldLocation::inline(1));
        let same_shape = own_program(128, FieldLocation::inline(1));
        assert_eq!(
            dispatch_receiver_shapes([&first, &other])
                .unwrap()
                .as_slice(),
            &[128, 256]
        );
        assert!(dispatch_receiver_shapes([&first, &same_shape]).is_none());
        assert!(dispatch_receiver_shapes([&first, &string_program()]).is_none());
    }

    #[test]
    fn function_bag_programs_stand_only_with_their_kind() {
        let mut view = JitCompileSnapshot::without_feedback(1, 0, 1, Vec::new());
        let field = FieldLocation::inline(0);
        let bag = otter_vm::JitCacheIrProgram {
            ops: Box::new([
                JitCacheIrOp::LoadFunctionBag {
                    object: 0,
                    result: 1,
                },
                JitCacheIrOp::GuardShape {
                    object: 1,
                    shape: 128,
                },
                JitCacheIrOp::GuardAtomSlot {
                    object: 1,
                    atom: 1,
                    field,
                    writable: false,
                },
                JitCacheIrOp::LoadField { object: 1, field },
            ]),
        };
        view.property_programs.insert(0, vec![bag.clone()]);
        let access = own_data_load(&view, 0, None).unwrap();
        assert_eq!(access.projection, PropertyStorageProjection::LookupStart);
        assert_eq!(access.shapes.as_slice(), &[128]);
        assert!(
            own_data_load(&view, 0, Some(&[128])).is_none(),
            "ordinary receiver shapes exclude function cells"
        );
        view.property_programs
            .insert(0, vec![bag, own_program(8, FieldLocation::inline(0))]);
        let access = own_data_load(&view, 0, None).unwrap();
        assert_eq!(
            (access.projection, access.shapes.as_slice()),
            (PropertyStorageProjection::Receiver, &[8][..]),
            "beside an ordinary receiver a bag program is left out"
        );
    }

    fn string_program() -> otter_vm::JitCacheIrProgram {
        otter_vm::JitCacheIrProgram {
            ops: vec![
                JitCacheIrOp::LoadIntrinsicPrototype {
                    object: 0,
                    result: 1,
                    target: otter_vm::jit::JitIntrinsicPrototype {
                        type_tag: otter_vm::string::JS_STRING_BODY_TYPE_TAG,
                        guard: None,
                        proto_offset: 8,
                        active_realm: None,
                    },
                },
                JitCacheIrOp::GuardDictionaryLayout {
                    object: 1,
                    layout: 7,
                },
                JitCacheIrOp::GuardAtomSlot {
                    object: 1,
                    atom: 1,
                    field: FieldLocation::inline(0),
                    writable: false,
                },
                JitCacheIrOp::LoadField {
                    object: 1,
                    field: FieldLocation::inline(0),
                },
            ]
            .into_boxed_slice(),
        }
    }

    #[test]
    fn primitive_number_absence_composes_with_string_and_excludes_ordinary_shapes() {
        let mut view = JitCompileSnapshot::without_feedback(1, 0, 1, Vec::new());
        let number = otter_vm::JitCacheIrProgram {
            ops: Box::new([
                JitCacheIrOp::LoadNumberPrototype {
                    proto_offset: 128,
                    active_realm: 0,
                },
                JitCacheIrOp::GuardShape {
                    object: 1,
                    shape: 256,
                },
                JitCacheIrOp::GuardPrototypeValidity {
                    validity: otter_vm::jit::JitPrototypeValidity {
                        address: 16,
                        identity: 1,
                    },
                },
                JitCacheIrOp::LoadUndefined,
            ]),
        };
        view.property_programs
            .insert(0, vec![string_program(), number]);
        let selected = named_load_programs(&view, 0, None).unwrap();
        assert_eq!(selected.programs.as_slice(), &[0, 1]);
        assert!(selected.receiver_shapes.is_none());
        assert!(!selected.dictionary);
        assert!(named_load_programs(&view, 0, Some(&[256])).is_none());
    }

    #[test]
    fn equal_displacements_in_different_banks_are_not_one_own_slot() {
        let mut view = JitCompileSnapshot::without_feedback(1, 0, 1, Vec::new());
        view.property_programs.insert(
            0,
            vec![
                own_program(8, FieldLocation::inline(0)),
                own_program(16, FieldLocation::overflow(0)),
            ],
        );
        assert!(own_data_load(&view, 0, None).is_none());
        view.property_programs.insert(
            0,
            vec![
                own_program(8, FieldLocation::inline(0)),
                own_program(16, FieldLocation::inline(0)),
            ],
        );
        assert_eq!(
            own_data_load(&view, 0, None).expect("same bank").field,
            FieldLocation::inline(0)
        );
    }

    #[test]
    fn known_shapes_select_before_program_count_and_field_location() {
        let mut view = JitCompileSnapshot::without_feedback(1, 0, 1, Vec::new());
        view.property_programs.insert(
            0,
            (1..=5)
                .map(|index| {
                    own_program(
                        index * 8,
                        if index == 2 {
                            FieldLocation::overflow(0)
                        } else {
                            FieldLocation::inline(0)
                        },
                    )
                })
                .collect(),
        );
        assert!(own_data_load(&view, 0, None).is_none());
        assert!(named_load_programs(&view, 0, None).is_none());
        assert_eq!(
            own_data_load(&view, 0, Some(&[16])).unwrap(),
            OwnDataLoad {
                projection: PropertyStorageProjection::Receiver,
                shapes: smallvec::smallvec![16],
                field: FieldLocation::overflow(0),
                atom: 1,
            }
        );
        assert_eq!(
            named_load_programs(&view, 0, Some(&[16, 48])).unwrap(),
            NamedLoadPrograms {
                programs: smallvec::smallvec![1],
                receiver_shapes: Some(smallvec::smallvec![16]),
                dictionary: false,
                memory: NamedLoadMemory::OwnField(1),
                fields: smallvec::smallvec![(16, FieldLocation::overflow(0))],
            }
        );
        assert!(own_data_load(&view, 0, Some(&[48])).is_none());
        assert!(named_load_programs(&view, 0, Some(&[48])).is_none());
    }

    #[test]
    fn ordinary_shapes_exclude_intrinsic_and_closure_programs_only_when_proved() {
        let mut view = JitCompileSnapshot::without_feedback(1, 0, 1, Vec::new());
        view.property_accesses.insert(
            0,
            otter_vm::jit::JitPropertyAccess {
                atom: 1,
                shared: false,
                inline_field: None,
                ic_slot: 0,
            },
        );
        view.property_programs.insert(
            0,
            vec![
                own_program(8, FieldLocation::inline(0)),
                string_program(),
                otter_vm::JitCacheIrProgram {
                    ops: Box::new([JitCacheIrOp::LoadClosurePrototype { object: 0 }]),
                },
                own_program(16, FieldLocation::overflow(0)),
            ],
        );
        assert_eq!(
            named_load_programs(&view, 0, None).unwrap(),
            NamedLoadPrograms {
                programs: smallvec::smallvec![0, 1, 2, 3],
                receiver_shapes: None,
                dictionary: false,
                memory: NamedLoadMemory::General,
                fields: OwnFields::new(),
            }
        );
        assert!(own_data_load(&view, 0, None).is_none());
        assert_eq!(
            named_load_programs(&view, 0, Some(&[16])).unwrap(),
            NamedLoadPrograms {
                programs: smallvec::smallvec![3],
                receiver_shapes: Some(smallvec::smallvec![16]),
                dictionary: false,
                memory: NamedLoadMemory::OwnField(1),
                fields: smallvec::smallvec![(16, FieldLocation::overflow(0))],
            }
        );
        assert_eq!(
            own_data_load(&view, 0, Some(&[16])).unwrap().field,
            FieldLocation::overflow(0)
        );
        assert!(named_load_programs(&view, 0, Some(&[24])).is_none());
        view.property_programs.insert(0, vec![string_program()]);
        assert_eq!(
            named_load_programs(&view, 0, None).unwrap().memory,
            NamedLoadMemory::StringPrototype(1)
        );
    }

    #[test]
    fn field_bounds_and_memory_require_one_key_across_the_selected_banks() {
        let mut view = JitCompileSnapshot::without_feedback(1, 0, 1, Vec::new());
        view.property_programs.insert(
            0,
            vec![
                own_program(8, FieldLocation::inline(0)),
                own_program(16, FieldLocation::overflow(1)),
            ],
        );
        let precise = named_load_programs(&view, 0, None).unwrap();
        assert_eq!(precise.memory, NamedLoadMemory::OwnField(1));
        assert_eq!(
            precise.fields.as_slice(),
            &[
                (8, FieldLocation::inline(0)),
                (16, FieldLocation::overflow(1)),
            ]
        );
        let JitCacheIrOp::GuardAtomSlot { atom, .. } =
            &mut view.property_programs.get_mut(&0).unwrap()[1].ops[1]
        else {
            unreachable!()
        };
        *atom = 2;
        let mixed = named_load_programs(&view, 0, None).unwrap();
        assert_eq!(mixed.memory, NamedLoadMemory::GuardedObject);
        assert!(mixed.fields.is_empty());
        let selected = named_load_programs(&view, 0, Some(&[8])).unwrap();
        assert_eq!(selected.memory, NamedLoadMemory::OwnField(1));
        assert_eq!(selected.fields.len(), 1);
    }

    #[test]
    fn unknown_compatible_programs_forbid_specialization() {
        let mut view = JitCompileSnapshot::without_feedback(1, 0, 1, Vec::new());
        let unknown = otter_vm::JitCacheIrProgram {
            ops: Box::new([
                JitCacheIrOp::GuardShape {
                    object: 0,
                    shape: 16,
                },
                JitCacheIrOp::GuardPrototypeNull { object: 0 },
                JitCacheIrOp::LoadField {
                    object: 0,
                    field: FieldLocation::inline(0),
                },
            ]),
        };
        view.property_programs
            .insert(0, vec![unknown, own_program(8, FieldLocation::inline(0))]);
        assert!(named_load_programs(&view, 0, None).is_none());
        assert!(named_load_programs(&view, 0, Some(&[16])).is_none());
        assert!(own_data_load(&view, 0, Some(&[16])).is_none());
        assert_eq!(
            named_load_programs(&view, 0, Some(&[8]))
                .unwrap()
                .programs
                .as_slice(),
            &[1]
        );

        let mut unknown_intrinsic = string_program();
        let JitCacheIrOp::LoadIntrinsicPrototype { target, .. } = &mut unknown_intrinsic.ops[0]
        else {
            unreachable!();
        };
        target.type_tag = crate::entry::OBJECT_BODY_TYPE_TAG as u8;
        view.property_programs.insert(
            0,
            vec![own_program(8, FieldLocation::inline(0)), unknown_intrinsic],
        );
        assert!(named_load_programs(&view, 0, Some(&[8])).is_none());
        assert!(own_data_load(&view, 0, Some(&[8])).is_none());
    }
}
