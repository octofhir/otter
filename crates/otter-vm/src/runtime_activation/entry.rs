//! Entry-scoped access to services published by the trampoline.
//!
//! # Contents
//! - `Entry` lends one service at a time, independently of source metadata.
//! - Frame access validates windows again after operations that can reenter.
//!
//! # Invariants
//! - Only the binding boundary can claim exclusive ownership of a descriptor.
//! - No Rust reference is retained for the whole native entry. Each loan is
//!   bounded by a borrow of the non-copyable token, including frame views.
//!
//! # See also
//! - [`super::RuntimeCall::bind`] and [`crate::active_frame`].

use super::{BoundSource, RuntimeCall};
use crate::activation_stack::{ActivationStack, DispatchFrame};
use crate::jit::VmRuntimeActivation;
use crate::{ActiveFrameMut, ActiveFrameRef, Frame, VmError};
use std::{marker::PhantomData, ptr::NonNull};

pub(super) struct Entry<'entry, T> {
    ptr: NonNull<T>,
    exclusive: PhantomData<&'entry mut T>,
}

impl<'entry, T> Entry<'entry, T> {
    /// # Safety
    /// The caller owns exclusive mutator access to the initialized service
    /// for the entry. Frame descriptors, windows and caller chains must
    /// remain published and valid throughout that entry.
    pub(super) unsafe fn claim(ptr: NonNull<T>) -> Self {
        Self {
            ptr,
            exclusive: PhantomData,
        }
    }

    #[inline]
    pub(super) fn get(&self) -> &T {
        // SAFETY: claim guarantees live storage; the token excludes writers.
        unsafe { self.ptr.as_ref() }
    }

    #[inline]
    pub(super) fn get_mut(&mut self) -> &mut T {
        // SAFETY: the unique token cannot be borrowed again during this loan.
        unsafe { self.ptr.as_mut() }
    }
}

impl Entry<'_, Frame> {
    /// Reject a detached or foreign frame before charging work or performing
    /// an effect. The resulting guard lends either the frame or the stack.
    pub(super) fn published<'s>(
        &'s mut self,
        stack: &'s mut ActivationStack,
    ) -> Result<DispatchFrame<'s>, VmError> {
        DispatchFrame::current(stack)
            .filter(|active| std::ptr::eq(active.frame(), self.get()))
            .ok_or(VmError::InvalidOperand)
    }

    #[inline]
    pub(super) fn view(&self) -> Result<ActiveFrameRef<'_>, VmError> {
        // SAFETY: claim retains the descriptor and windows for this borrow.
        unsafe { ActiveFrameRef::from_ptr(self.ptr.as_ptr()) }.map_err(|_| VmError::InvalidOperand)
    }

    #[inline]
    pub(super) fn view_mut(&mut self) -> Result<ActiveFrameMut<'_>, VmError> {
        // SAFETY: the entry owns the windows and this loan is exclusive.
        unsafe { ActiveFrameMut::from_ptr(self.ptr.as_ptr()) }.map_err(|_| VmError::InvalidOperand)
    }
}

impl<'a> RuntimeCall<'a> {
    /// Bind the opaque entry-lifetime record to its currently published frame.
    ///
    /// VM-service pointer validation happens here once. Operation methods open
    /// short references only for the exact semantic call they perform.
    ///
    /// # Safety
    ///
    /// `activation` must be the live record created from exclusive VM/stack
    /// borrows for this entry. `frame` and all non-empty windows it describes
    /// must remain initialized, published, and exclusively mutator-owned for
    /// the returned call's lifetime.
    pub(crate) unsafe fn bind(
        activation: NonNull<VmRuntimeActivation>,
        frame: NonNull<Frame>,
    ) -> Result<Self, VmError> {
        // SAFETY: the caller keeps the activation record live for `'a`. Copy
        // only its opaque pointers; no reference is retained across a VM call.
        let activation = unsafe { activation.as_ref() };
        let vm = NonNull::new(activation.vm).ok_or(VmError::InvalidOperand)?;
        let stack = NonNull::new(activation.stack).ok_or(VmError::InvalidOperand)?;

        // Validate both published windows before exposing any semantic method.
        // SAFETY: the entry contract retains the initialized raw descriptor for
        // `'a`; ActiveFrameRef itself stores no native Rust reference.
        unsafe { ActiveFrameRef::from_ptr(frame.as_ptr()) }.map_err(|_| VmError::InvalidOperand)?;
        let function_id = unsafe { frame.as_ref().header.function_id };
        // A host-only entry may have no admitted source. Once a bytecode
        // frame is published, its own live FunctionID is the authoritative
        // metadata owner, including transparent Proxy/Bound child entries.
        let context = unsafe { activation.owner_context(vm.as_ref(), function_id) }
            .ok_or(VmError::InvalidOperand)?;
        // SAFETY: the entry contract grants independent, exclusive
        // mutator access to each service and retains the published frame.
        unsafe {
            Ok(Self {
                vm: Entry::claim(vm),
                stack: Entry::claim(stack),
                frame: Entry::claim(frame),
                source: BoundSource {
                    context,
                    bound_function_id: function_id,
                },
            })
        }
    }
}
