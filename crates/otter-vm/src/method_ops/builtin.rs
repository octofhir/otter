//! Resolve and execute builtin methods over caller registers.
//!
//! # Contents
//! [Builtin] is a resolved operation, independent of the caller's frame.
//! [MethodTarget] keeps a shadowing descriptor or the first unchecked prototype.
//! [Interpreter::cached_builtin] exposes only authenticated native targets.
//! Already loaded native callees select the same operation by static identity.
//! [Builtin::probe] commits only when no publication is needed.
//! [Builtin::invoke_rooted] completes a declined probe from live operands.
//!
//! # Invariants
//! A stale holder clears its site before fallback. No argument is read until
//! receiver and identity checks pass. An unsuccessful probe
//! never mutates the receiver. A successful mutation is final and the
//! caller must charge and advance exactly once without invoking guest code.
//!
//! # See also
//! [super::leaf] owns typed operations and [super::ic] owns site metadata.

#![forbid(unsafe_code)]

use super::{CollectionFastOp, MethodCallIc, leaf, prototype_override_is};
use crate::argument_window::BytecodeArgumentWindow;
use crate::array_prototype::ArrayMethodTag;
use crate::{Interpreter, Value, VmError, array, collections, object};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Builtin {
    Array(ArrayMethodTag),
    Collection(CollectionFastOp),
}

impl Builtin {
    /// The receiver and builtin identity were checked before the leaf probe.
    /// Borrow arguments once. Only a collecting array method needs the stack.
    pub(crate) fn invoke(
        self,
        vm: &mut Interpreter,
        activation: &mut crate::activation_stack::DispatchFrame<'_>,
        context: &crate::ExecutionContext,
        receiver: Value,
        registers: otter_bytecode::wordcode::ArgumentRegisters<'_>,
    ) -> Result<Value, crate::native_abi::CommittedValueError> {
        use crate::native_abi::CommittedValueError::{Fatal, JavaScript};
        let args = BytecodeArgumentWindow::new(activation.frame(), registers);
        if let Some(value) = self.probe(vm, receiver, &args).map_err(Fatal)? {
            return Ok(value);
        }
        match self {
            Self::Array(tag) => vm.dispatch_array_builtin_rooted(
                activation.stack(),
                context,
                tag,
                receiver,
                registers,
            ),
            Self::Collection(op) => {
                let key = args.argument(0).map_err(Fatal)?;
                let value = if matches!(op, CollectionFastOp::MapSet) {
                    args.argument(1).map_err(Fatal)?
                } else {
                    Value::UNDEFINED
                };
                vm.dispatch_collection_builtin_rooted(op, receiver, key, value)
                    .map_err(JavaScript)
            }
        }
    }

    pub(crate) fn probe(
        self,
        vm: &mut Interpreter,
        receiver: Value,
        args: &BytecodeArgumentWindow<'_, '_>,
    ) -> Result<Option<Value>, VmError> {
        use ArrayMethodTag as Tag;
        Ok(match self {
            Self::Array(Tag::Push) if args.len() == 1 && !vm.array_index_accessor_protector => {
                let Some(array) = receiver.as_array() else {
                    return Ok(None);
                };
                array::try_push_without_collection(array, &mut vm.gc_heap, args.argument(0)?)
                    .map(|n| Value::number_u32(n as u32))
            }
            Self::Array(Tag::Pop) => leaf::pop(&mut vm.gc_heap, receiver),
            Self::Array(Tag::Shift) => leaf::shift(&mut vm.gc_heap, receiver),
            Self::Array(_) => None,
            Self::Collection(op) => leaf::collection(
                op,
                &mut vm.gc_heap,
                receiver,
                args.argument(0)?,
                if matches!(op, CollectionFastOp::MapSet) {
                    args.argument(1)?
                } else {
                    Value::UNDEFINED
                },
            ),
        })
    }
}

impl Builtin {
    pub(crate) const fn native_fn(self) -> crate::native_function::NativeFastFn {
        match self {
            Self::Array(tag) => tag.native_fn(),
            Self::Collection(op) => op.native_fn(),
        }
    }

    fn for_receiver(receiver: Value, name: &str) -> Option<Self> {
        if receiver.as_array().is_some() {
            return ArrayMethodTag::from_name(name).map(Self::Array);
        }
        let op = if receiver.as_map().is_some() {
            CollectionFastOp::from_map_name(name)?
        } else {
            receiver.as_set()?;
            CollectionFastOp::from_set_name(name)?
        };
        Some(Self::Collection(op))
    }

    pub(super) fn matches(self, method: Value, heap: &impl crate::heap_read::HeapRead) -> bool {
        method
            .as_native_function()
            .is_some_and(|native| native.is_static_fn(heap, self.native_fn()))
    }

    /// Cold resolution and cached slots require exactly the same receiver.
    fn holder(self, vm: &Interpreter, receiver: Value) -> Option<crate::JsObject> {
        let heap = &vm.gc_heap;
        let (proto, own, custom) = match self {
            Self::Array(_) => {
                if vm.active_realm_id != 0 || !array::is_ordinary_dense(receiver.as_array()?, heap)
                {
                    return None;
                }
                return vm.default_array_prototype();
            }
            Self::Collection(op) if op.is_map() => {
                let map = receiver.as_map()?;
                (
                    vm.realm_intrinsics().map_prototype()?,
                    collections::map_expando(map, heap),
                    collections::map_prototype_override(map, heap),
                )
            }
            Self::Collection(_) => {
                let set = receiver.as_set()?;
                (
                    vm.realm_intrinsics().set_prototype()?,
                    collections::set_expando(set, heap),
                    collections::set_prototype_override(set, heap),
                )
            }
        };
        (own.is_none() && prototype_override_is(custom, proto)).then_some(proto)
    }
}

/// A validated holder is already the first object of the lookup. Replacing
/// a builtin changes invocation, not the receiver or the starting point.
pub(crate) enum MethodTarget {
    Builtin(Builtin, Value),
    Property(crate::LoadHit),
    Parent(Value),
}

impl MethodTarget {
    fn builtin(self) -> Option<(Builtin, Value)> {
        match self {
            Self::Builtin(target, value) => Some((target, value)),
            _ => None,
        }
    }
}

impl Interpreter {
    /// Compiled probes require the exact native identity.
    pub(crate) fn resolve_builtin(
        &mut self,
        site: usize,
        receiver: Value,
        name: &str,
    ) -> Option<(Builtin, Value)> {
        self.lookup_builtin_holder(site, receiver, self.atomized_key(name))?
            .builtin()
    }

    /// Probe an interpreter method site once, retaining a shadowing property
    /// or the first unexamined prototype when the intrinsic no longer matches.
    pub(crate) fn builtin_method_target(
        &mut self,
        site: usize,
        receiver: Value,
        key: crate::property_atom::AtomizedPropertyKey<'_>,
    ) -> Option<MethodTarget> {
        self.cached_method_target(site, receiver)
            .or_else(|| self.lookup_builtin_holder(site, receiver, key))
    }

    fn lookup_builtin_holder(
        &mut self,
        site: usize,
        receiver: Value,
        key: crate::property_atom::AtomizedPropertyKey<'_>,
    ) -> Option<MethodTarget> {
        let target = Builtin::for_receiver(receiver, key.name())?;
        let proto = target.holder(self, receiver)?;
        let key = if key.atom().id() == crate::property_atom::AtomId::NONE {
            self.atomized_key(key.name())
        } else {
            key
        };
        let own = object::lookup_own_atom(proto, &self.gc_heap, key);
        let Some(hit) = crate::LoadHit::from_own(own.lookup) else {
            return Some(match object::prototype_value(proto, &self.gc_heap) {
                Some(parent) => MethodTarget::Parent(parent),
                None => MethodTarget::Property(crate::LoadHit::Value(Value::UNDEFINED)),
            });
        };
        let crate::LoadHit::Value(value) = hit else {
            return Some(MethodTarget::Property(hit));
        };
        if !target.matches(value, &self.gc_heap) {
            return Some(MethodTarget::Property(hit));
        }
        if let Some(hit) = own.hit {
            self.method_feedback_mut().install_method_ic(
                site,
                MethodCallIc {
                    proto_shape: hit.shape_id,
                    proto_slot: hit.slot,
                    target,
                },
            );
        }
        Some(MethodTarget::Builtin(target, value))
    }

    /// A shape-valid data slot remains authoritative even after replacement.
    pub(super) fn cached_method_target(
        &mut self,
        site: usize,
        receiver: Value,
    ) -> Option<MethodTarget> {
        let ic = self.method_feedback().method_ic(site)?;
        let value = ic.target.holder(self, receiver).and_then(|proto| {
            if object::shape_id(proto, &self.gc_heap) != ic.proto_shape {
                return None;
            }
            object::data_slot_value_at(proto, &self.gc_heap, ic.proto_slot)
        });
        if let Some(value) = value
            && ic.target.matches(value, &self.gc_heap)
        {
            return Some(MethodTarget::Builtin(ic.target, value));
        }
        self.method_feedback_mut().clear_method_ic(site);
        value.map(|v| MethodTarget::Property(crate::LoadHit::Value(v)))
    }

    pub(crate) fn cached_builtin(
        &mut self,
        site: usize,
        receiver: Value,
    ) -> Option<(Builtin, Value)> {
        self.cached_method_target(site, receiver)?.builtin()
    }
}
