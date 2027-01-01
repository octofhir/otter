//! Private-member operations for interpreted and compiled frames.
//!
//! # Contents
//! - Shared receiver and private-name decoding for reads, writes and brand checks.
//! - Own-only brand checks and inherited class member resolution.
//! - Private data-field initialization for the class member-definition opcode.
//!
//! # Invariants
//! - The published frame owns the receiver, name and input throughout lookup.
//!   Data stores and accessor calls reload their operands after observable work.
//! - Accessor getter/setter reentry runs through the shared ActivationStack/VmThread
//!   path; a committed private effect is never replayed by an exact side exit.
//!
//! # See also
//! - [`crate::Interpreter::private_element_lookup`]

use crate::activation_stack::DispatchFrame;
use crate::native_abi::CommittedValueError;
use CommittedValueError::{Fatal, JavaScript};
use otter_bytecode::Op;

use crate::{
    ExecutionContext, Interpreter, Value, VmError, VmPropertyKey,
    activation_stack::ActivationStack, object, read_register, write_register,
};

impl Interpreter {
    /// §7.3.28 PrivateFieldAdd uses an own-brand check. The ordinary shaped
    /// receiver needs neither key coercion nor a walk up its prototype chain.
    pub(crate) fn initialize_private_field(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        receiver: Value,
        key: Value,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        let sym = key
            .as_symbol(&self.gc_heap)
            .filter(|sym| sym.is_private_name())
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let duplicate = |vm: &mut Interpreter| {
            CommittedValueError::JavaScript(
                vm.err_type(
                    "Cannot initialize private field twice on the same object"
                        .to_owned()
                        .into(),
                ),
            )
        };
        let descriptor = |data| object::PartialPropertyDescriptor {
            value: Some(data),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(true),
            ..Default::default()
        };
        if let Some(mut obj) = receiver.as_object() {
            if object::has_own_symbol(obj, &self.gc_heap, sym) {
                return Err(duplicate(self));
            }
            let added = object::define_own_symbol_property_partial(
                &mut obj,
                &mut self.gc_heap,
                sym,
                descriptor(value),
            )
            .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
            if added {
                return Ok(());
            }
            return Err(CommittedValueError::JavaScript(
                self.err_type("Cannot define private field".to_owned().into()),
            ));
        }
        if let Some(proxy) = receiver.as_proxy() {
            return if proxy
                .define_private(&mut self.gc_heap, sym.handle(), value, false)
                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            {
                Ok(())
            } else {
                Err(duplicate(self))
            };
        }
        self.with_handle_scope(|vm, scope| {
            let receiver = vm.scoped_value(scope, receiver);
            let key = vm.scoped_value(scope, key);
            let value = vm.scoped_value(scope, value);
            if vm
                .ordinary_get_own_property_descriptor_value(
                    stack,
                    Some(context),
                    vm.escape_scoped(receiver),
                    &VmPropertyKey::Symbol(sym),
                    0,
                )?
                .is_some()
            {
                return Err(duplicate(vm));
            }
            let key = vm
                .escape_scoped(key)
                .as_symbol(&vm.gc_heap)
                .expect("rooted private name");
            if vm.define_own_property_value(
                stack,
                context,
                &vm.escape_scoped(receiver),
                &VmPropertyKey::Symbol(key),
                descriptor(vm.escape_scoped(value)),
            )? {
                Ok(())
            } else {
                Err(CommittedValueError::JavaScript(
                    vm.err_type("Cannot define private field".to_owned().into()),
                ))
            }
        })
    }

    /// §7.3.31–32. Get takes [dst, receiver, key]. Set and brand checks
    /// start with [receiver, key]. Only data reads publish a result directly.
    pub(crate) fn run_private_op(
        &mut self,
        context: &ExecutionContext,
        active: &mut DispatchFrame<'_>,
        op: Op,
        words: [u32; 3],
    ) -> Result<(), CommittedValueError> {
        let [first, second, third] = words.map(|word| word as u16);
        let (base, key) = match op {
            Op::PrivateGet => (second, third),
            Op::PrivateSet | Op::PrivateBrandCheck => (first, second),
            _ => return Err(Fatal(VmError::InvalidOperand)),
        };
        let missing = |vm: &mut Interpreter| {
            let message = if op == Op::PrivateSet {
                "Cannot write private member to an object whose class did not declare it"
            } else {
                "Cannot read private member from an object whose class did not declare it"
            };
            JavaScript(vm.err_type(message.into()))
        };
        let receiver = read_register(active.frame(), base).map_err(Fatal)?;
        let symbol = read_register(active.frame(), key)
            .map_err(Fatal)?
            .as_symbol(&self.gc_heap)
            .ok_or_else(|| missing(self))?;
        if op == Op::PrivateBrandCheck {
            // A proxy keeps its own brands. Neither its traps nor its target
            // participate in this check.
            let found = if let Some(proxy) = receiver.as_proxy() {
                self.proxy_private_find(&proxy, symbol).is_some()
            } else {
                self.ordinary_get_own_property_descriptor_value(
                    active.stack(),
                    Some(context),
                    receiver,
                    &VmPropertyKey::Symbol(symbol),
                    0,
                )?
                .is_some()
            };
            return if found { Ok(()) } else { Err(missing(self)) };
        }
        let (holder, descriptor) = self
            .private_element_lookup(active.stack(), context, &receiver, symbol)?
            .ok_or_else(|| missing(self))?;
        let load = op == Op::PrivateGet;
        let result = match descriptor.kind {
            object::DescriptorKind::Data { value } if load => value,
            object::DescriptorKind::Data { .. } => {
                let receiver = read_register(active.frame(), base).map_err(Fatal)?;
                if holder != receiver || !descriptor.flags.writable() {
                    return Err(JavaScript(
                        self.err_type("Private method is not writable".into()),
                    ));
                }
                let symbol = read_register(active.frame(), key)
                    .map_err(Fatal)?
                    .as_symbol(&self.gc_heap)
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                let value = read_register(active.frame(), third).map_err(Fatal)?;
                let descriptor = object::PartialPropertyDescriptor {
                    value: Some(value),
                    ..Default::default()
                };
                self.define_own_property_value(
                    active.stack(),
                    context,
                    &receiver,
                    &VmPropertyKey::Symbol(symbol),
                    descriptor,
                )?;
                return Ok(());
            }
            object::DescriptorKind::Accessor { getter, setter } => {
                let (method, args) = if load {
                    (
                        getter.ok_or_else(|| {
                            JavaScript(self.err_type("'#x' was defined without a getter".into()))
                        })?,
                        smallvec::SmallVec::new(),
                    )
                } else {
                    let setter = setter.ok_or_else(|| {
                        JavaScript(self.err_type("'#x' was defined without a setter".into()))
                    })?;
                    let value = read_register(active.frame(), third).map_err(Fatal)?;
                    (setter, smallvec::smallvec![value])
                };
                let receiver = read_register(active.frame(), base).map_err(Fatal)?;
                let value = self
                    .run_callable_sync_rooted(
                        active.stack(),
                        Some(context),
                        &method,
                        receiver,
                        args,
                    )
                    .map_err(CommittedValueError::completed_call)?;
                if !load {
                    return Ok(());
                }
                value
            }
        };
        write_register(active.frame_mut(), first, result).map_err(Fatal)
    }
}
