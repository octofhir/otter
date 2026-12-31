//! Stack-owned class construction operations.
//!
//! # Contents
//! - [`ClassRuntimeOp`] is the decoded class-operation descriptor.
//! - [`RuntimeCall::class_op`] handles class construction, heritage checks, and
//!   computed function naming for either physical activation representation.
//!
//! # Invariants
//! - Class assembly and rooted result publication share the interpreter path.
//! - Heritage/name inputs are copied from the published root window before VM work.
//! - `SetFunctionName` performs its one observable property definition exactly once.
//! - A failed check or name definition never requests replay at the bytecode site.
//! - Moving-GC inputs remain reachable through the active frame while scoped
//!   handles protect intermediate allocations.
//!
//! # See also
//! - [`crate::class_ops`]

#![forbid(unsafe_code)]

use crate::VmError;

use super::RuntimeCall;

/// Decoded class-construction operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassRuntimeOp {
    /// Assemble one class wrapper from compiler-built constructor, prototype,
    /// statics, and optional parent values.
    MakeClass {
        /// Result register.
        destination: u16,
        /// Constructor callable register.
        constructor: u16,
        /// Instance prototype object register.
        prototype: u16,
        /// Static-side object register.
        statics: u16,
        /// Optional heritage value register.
        parent: Option<u16>,
    },
    /// Validate a heritage value or computed static key.
    Check {
        /// Register containing the value to validate.
        register: u16,
        /// Zero for heritage validation; nonzero for a computed static key.
        kind: u32,
    },
    /// Apply `SetFunctionName` to one computed class member.
    SetFunctionName {
        /// Register containing the function or class constructor.
        function: u16,
        /// Register containing the computed property key.
        key: u16,
        /// Function-local constant index for the optional name prefix.
        prefix_index: u32,
    },
}

impl RuntimeCall<'_> {
    /// Complete one decoded class operation without materializing the caller.
    pub fn class_op(&mut self, operation: ClassRuntimeOp) -> Result<(), VmError> {
        let vm = self.vm.get_mut();
        vm.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        match operation {
            ClassRuntimeOp::MakeClass {
                destination,
                constructor,
                prototype,
                statics,
                parent,
            } => {
                let scope = otter_gc::HandleScope::new(vm.gc_heap.handle_stack());
                let class = vm.prepare_class(
                    self.stack.get(),
                    &scope,
                    self.frame.view()?,
                    constructor,
                    prototype,
                    statics,
                    parent,
                )?;
                vm.publish_class(self.frame.view_mut()?, destination, &class)
            }
            ClassRuntimeOp::Check { register, kind } => {
                let value = self.frame.view()?.read(register)?;
                vm.check_class_value(&self.source.context, kind, value)
            }
            ClassRuntimeOp::SetFunctionName {
                function,
                key,
                prefix_index,
            } => {
                let frame = self.frame.view()?;
                vm.set_function_name(
                    &self.source.context,
                    self.stack.get_mut(),
                    frame.function_id(),
                    frame.read(function)?,
                    frame.read(key)?,
                    prefix_index,
                )
            }
        }
    }
}
