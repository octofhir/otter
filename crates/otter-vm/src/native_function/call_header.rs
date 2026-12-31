//! Machine-readable dispatch metadata for host callables.
//!
//! # Contents
//! - [`NativeCallHeader`] owns callable identity, entry payload and policy.
//! - [`NativeEntryKind`] selects the payload's interpretation.
//! - Typed access to static entries, VM intrinsics and host-reference indices.
//!
//! # Invariants
//! Allocation initializes the complete header before publishing a body. Entry
//! kind and the optional static builtin id are immutable. Image restore
//! slides static entry addresses without changing the builtin id, and
//! property mutations change only policy bits.
//! The payload contains no moving pointers or values and needs no tracing.
//! A typed union member is read only after checking its immutable kind. Host
//! closures stay in the isolate's host-reference table, with one owning body.
//!
//! # See also
//! - [`super::NativeFunctionBody`] owns the traced captures after this header.
//! - [`crate::jit::JitNativeCallLayout`] describes this one layout to both JITs.

use super::{
    NativeCallStorage, NativeCallTarget, NativeCapturesFn, NativeFastFn, NativeFunctionMetadata,
    VmIntrinsicFunction,
};
use crate::snapshot::DynamicNativePayload;

/// Fixed discriminants used by generated native-callee dispatch.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeEntryKind {
    /// NativeCtx function with no captures.
    Static = 0,
    /// NativeCtx function with a traced capture slab.
    StaticWithCaptures = 1,
    /// VM operation requiring JavaScript activation access.
    VmIntrinsic = 2,
    /// Shared host closure retained by a host-reference index.
    Dynamic = 3,
    /// Isolate-local host closure retained by a host-reference index.
    LocalDynamic = 4,
}

#[repr(C)]
#[derive(Clone, Copy)]
union NativeEntryPayload {
    static_entry: NativeFastFn,
    captures_entry: NativeCapturesFn,
    bits: u64,
}

/// Authoritative non-GC prefix of every native callable body.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct NativeCallHeader {
    pub(super) native_ref: u32,
    pub(super) kind: NativeEntryKind,
    flags: u8,
    pub(super) length: u8,
    /// One-based descriptor id for an exact static declaration, zero otherwise.
    pub(super) leaf_id: u8,
    payload: NativeEntryPayload,
}

impl otter_gc::trace::ImageScalar for NativeEntryKind {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        (*self as u8).write_image_scalar(dst);
    }
}

impl otter_gc::trace::ImageScalar for NativeCallHeader {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        use std::mem::offset_of;
        let Self {
            native_ref,
            kind,
            flags,
            length,
            leaf_id,
            payload: _,
        } = self;
        native_ref.write_image_at(dst, offset_of!(Self, native_ref));
        kind.write_image_at(dst, offset_of!(Self, kind));
        flags.write_image_at(dst, offset_of!(Self, flags));
        length.write_image_at(dst, offset_of!(Self, length));
        leaf_id.write_image_at(dst, offset_of!(Self, leaf_id));
        self.payload_word()
            .write_image_at(dst, offset_of!(Self, payload));
    }
}

impl NativeCallHeader {
    pub(super) const NAME_CONFIGURABLE: u8 = 1 << 0;
    pub(super) const LENGTH_CONFIGURABLE: u8 = 1 << 1;
    pub(super) const CONSTRUCTABLE: u8 = 1 << 2;
    pub(super) const EXTENSIBLE: u8 = 1 << 3;
    /// A `[[Prototype]]` override is installed; without one the callable
    /// inherits from `%Function.prototype%`.
    pub(super) const PROTOTYPE_OVERRIDE: u8 = 1 << 4;
    /// `[[Construct]]` hands the body an ordinary object created from
    /// `new.target` as its receiver. Without it the body allocates its own
    /// result, the way every built-in constructor specifies its own
    /// OrdinaryCreateFromConstructor step.
    pub(super) const ORDINARY_RECEIVER: u8 = 1 << 5;
    /// An own `@@hasInstance` has been installed on this callable. A
    /// generated default-handler proof must consult the full protocol.
    pub(super) const INSTANCE_OVERRIDE: u8 = 1 << 6;

    pub(super) const fn has_default_instance_handler(self) -> bool {
        self.flags & (Self::PROTOTYPE_OVERRIDE | Self::INSTANCE_OVERRIDE) == 0
    }

    pub(super) fn note_instance_override(&mut self) {
        self.flags |= Self::INSTANCE_OVERRIDE;
    }

    pub(super) fn allocate(
        heap: &mut otter_gc::GcHeap,
        call: NativeCallStorage,
        metadata: NativeFunctionMetadata,
        length: u8,
    ) -> Self {
        let leaf_id = match &call {
            NativeCallStorage::Static(entry) => crate::jit_static_native::classify_static(*entry),
            _ => 0,
        };
        let native_ref = heap.intern_external_ref(match &call {
            NativeCallStorage::Static(f) => *f as *const () as usize,
            NativeCallStorage::StaticWithCaptures(f) => *f as *const () as usize,
            NativeCallStorage::VmIntrinsic(intrinsic) => intrinsic.identity_address(),
            NativeCallStorage::Dynamic(_) | NativeCallStorage::LocalDynamic(_) => 0,
        });
        let (kind, payload) = match call {
            NativeCallStorage::Static(f) => (
                NativeEntryKind::Static,
                NativeEntryPayload { static_entry: f },
            ),
            NativeCallStorage::StaticWithCaptures(f) => (
                NativeEntryKind::StaticWithCaptures,
                NativeEntryPayload { captures_entry: f },
            ),
            NativeCallStorage::VmIntrinsic(intrinsic) => (
                NativeEntryKind::VmIntrinsic,
                NativeEntryPayload {
                    bits: intrinsic as u64,
                },
            ),
            NativeCallStorage::Dynamic(arc) => (
                NativeEntryKind::Dynamic,
                NativeEntryPayload {
                    bits: u64::from(heap.intern_host_ref::<super::NativeFunctionBody>(
                        DynamicNativePayload::Shared(arc),
                    )),
                },
            ),
            NativeCallStorage::LocalDynamic(arc) => (
                NativeEntryKind::LocalDynamic,
                NativeEntryPayload {
                    bits: u64::from(heap.intern_host_ref::<super::NativeFunctionBody>(
                        DynamicNativePayload::Local(arc),
                    )),
                },
            ),
        };
        Self {
            native_ref,
            kind,
            flags: (u8::from(metadata.name_configurable) * Self::NAME_CONFIGURABLE)
                | (u8::from(metadata.length_configurable) * Self::LENGTH_CONFIGURABLE)
                | (u8::from(metadata.constructable) * Self::CONSTRUCTABLE)
                | (u8::from(metadata.extensible) * Self::EXTENSIBLE)
                | (u8::from(metadata.ordinary_receiver) * Self::ORDINARY_RECEIVER),
            length,
            leaf_id,
            payload,
        }
    }

    pub(super) const fn name_configurable(self) -> bool {
        self.flags & Self::NAME_CONFIGURABLE != 0
    }

    pub(super) const fn length_configurable(self) -> bool {
        self.flags & Self::LENGTH_CONFIGURABLE != 0
    }

    pub(super) const fn constructable(self) -> bool {
        self.flags & Self::CONSTRUCTABLE != 0
    }

    pub(super) const fn extensible(self) -> bool {
        self.flags & Self::EXTENSIBLE != 0
    }

    pub(super) const fn ordinary_receiver(self) -> bool {
        self.flags & Self::ORDINARY_RECEIVER != 0
    }

    pub(super) fn prevent_extensions(&mut self) {
        self.flags &= !Self::EXTENSIBLE;
    }

    pub(super) fn set_prototype_overridden(&mut self, overridden: bool) {
        self.flags = self.flags & !Self::PROTOTYPE_OVERRIDE
            | (u8::from(overridden) * Self::PROTOTYPE_OVERRIDE);
    }

    /// Every entry occupies a full machine word. Only typed function
    /// resolution interprets the word as a callable.
    #[inline]
    pub(super) fn payload_word(self) -> u64 {
        const {
            assert!(size_of::<NativeFastFn>() == size_of::<u64>());
            assert!(size_of::<NativeCapturesFn>() == size_of::<u64>());
        }
        // SAFETY: every constructor initializes eight bytes, with no padding.
        unsafe { self.payload.bits }
    }

    #[cfg(test)]
    pub(super) fn policy_bits(self) -> u8 {
        self.flags
    }

    /// Relocate static code pointers after restoring a program image.
    pub(super) fn slide_entry(&mut self, slide: isize) {
        if let Some(address) = self.static_address() {
            self.payload.bits = address.wrapping_add_signed(slide) as u64;
        }
    }

    pub(super) fn host_ref(self) -> Option<u32> {
        match self.kind {
            NativeEntryKind::Dynamic | NativeEntryKind::LocalDynamic => {
                Some(self.payload_word() as u32)
            }
            _ => None,
        }
    }

    pub(super) fn static_fn(self) -> Option<NativeFastFn> {
        (self.kind == NativeEntryKind::Static).then(|| {
            // SAFETY: allocation wrote this exact typed member for Static.
            unsafe { self.payload.static_entry }
        })
    }

    pub(super) fn static_address(self) -> Option<usize> {
        match self.kind {
            NativeEntryKind::Static | NativeEntryKind::StaticWithCaptures => {
                Some(self.payload_word() as usize)
            }
            _ => None,
        }
    }

    pub(super) fn intrinsic(self) -> Option<VmIntrinsicFunction> {
        if self.kind != NativeEntryKind::VmIntrinsic {
            return None;
        }
        Some(match self.payload_word() {
            0 => VmIntrinsicFunction::FunctionPrototypeCall,
            1 => VmIntrinsicFunction::FunctionPrototypeApply,
            2 => VmIntrinsicFunction::FunctionPrototypeBind,
            3 => VmIntrinsicFunction::FunctionPrototypeToString,
            4 => VmIntrinsicFunction::FunctionPrototypeSymbolHasInstance,
            5 => VmIntrinsicFunction::ReflectApply,
            _ => unreachable!("native intrinsic payload was initialized by allocation"),
        })
    }

    pub(super) fn target(
        self,
        heap: &otter_gc::GcHeap,
        captures: crate::value_slab::ValueSlabHandle,
    ) -> NativeCallTarget {
        match self.kind {
            NativeEntryKind::Static => {
                NativeCallTarget::Static(self.static_fn().expect("static entry kind"))
            }
            NativeEntryKind::StaticWithCaptures => NativeCallTarget::StaticWithCaptures {
                // SAFETY: immutable kind selects the member written at allocation.
                call: unsafe { self.payload.captures_entry },
                captures,
            },
            NativeEntryKind::VmIntrinsic => {
                NativeCallTarget::VmIntrinsic(self.intrinsic().expect("intrinsic entry kind"))
            }
            NativeEntryKind::Dynamic => NativeCallTarget::Dynamic {
                call: heap
                    .host_refs()
                    .get(self.host_ref().expect("host-reference entry kind"))
                    .and_then(|value| match value {
                        DynamicNativePayload::Shared(call) => Some(call),
                        _ => None,
                    })
                    .cloned()
                    .expect("dynamic native's host-ref index resolves to its closure"),
                captures,
            },
            NativeEntryKind::LocalDynamic => NativeCallTarget::Dynamic {
                call: heap
                    .host_refs()
                    .get(self.host_ref().expect("host-reference entry kind"))
                    .and_then(|value| match value {
                        DynamicNativePayload::Local(call) => Some(call),
                        _ => None,
                    })
                    .cloned()
                    .expect("local dynamic native's host-ref index resolves to its closure"),
                captures,
            },
        }
    }
}

pub(super) const NATIVE_REF_OFFSET: usize = std::mem::offset_of!(NativeCallHeader, native_ref);
pub(super) const KIND_OFFSET: usize = std::mem::offset_of!(NativeCallHeader, kind);
pub(super) const FLAGS_OFFSET: usize = std::mem::offset_of!(NativeCallHeader, flags);
pub(super) const PAYLOAD_OFFSET: usize = std::mem::offset_of!(NativeCallHeader, payload);

const _: () = {
    assert!(std::mem::size_of::<NativeCallHeader>() == 16);
    assert!(NATIVE_REF_OFFSET == 0);
    assert!(KIND_OFFSET == 4);
    assert!(FLAGS_OFFSET == 5);
    assert!(PAYLOAD_OFFSET == 8);
};
