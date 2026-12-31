//! Storage and tracing policy for Rust payloads in exotic object sidecars.
//!
//! # Contents
//! - [HostData] separates page-owned records from collector-traced state.
//! - [Traced] and [ErasedPageKey] distinguish the contract at installation, even
//!   for the same Rust payload type.
//!
//! # Invariants
//! - Ordinary typed borrows see the inner payload. A JavaScript slot store
//!   must downcast the owner itself to [Traced] before selecting a slot.
//! - Only [MappedArgumentsData] owns the parameter context edge.
//! - The heap image omits host storage entirely.
//!
//! # See also
//! - [super::ExoticSlots] owns and traces the optional payload.

use std::any::Any;

use super::{
    BodyTracer, HostCodeLivenessTracer, HostDataTracer, MappedArgumentsData, TracedHostObjectData,
};

use otter_gc::host_refs::{ErasedPageKey, HostRefTable, HostSlots};

pub(super) enum HostData {
    Paged(ErasedPageKey),
    Traced(Box<dyn HostPayload>),
}

impl HostData {
    pub(super) fn payload<'a>(&'a self, table: &'a HostRefTable) -> &'a dyn Any {
        match self {
            Self::Paged(record) => record.get(table).expect("live host record"),
            Self::Traced(data) => data.payload(),
        }
    }

    pub(super) fn payload_name(&self) -> &'static str {
        match self {
            Self::Paged(record) => record.name(),
            Self::Traced(data) => data.payload_name(),
        }
    }

    pub(super) fn traced_mut(&mut self) -> Option<&mut dyn HostPayload> {
        match self {
            Self::Traced(data) => Some(data.as_mut()),
            Self::Paged(_) => None,
        }
    }
}

impl otter_gc::trace::ReleaseHostRefs for super::ExoticSlots {
    fn release_host_refs(&mut self, mut slots: HostSlots<'_>) {
        if let Some(stack) = self.error_stack_frames.take() {
            super::error_stack::ErrorStackBody::release(stack, slots.reborrow());
        }
        if let Some(HostData::Paged(record)) = self.host_data {
            self.host_data = None;
            record.release(slots);
        }
    }
}

pub(super) trait HostPayload: Any {
    fn payload(&self) -> &dyn Any;
    fn payload_mut(&mut self) -> &mut dyn Any;
    fn payload_name(&self) -> &'static str;
    fn trace_gc_slots(&mut self, visitor: &mut BodyTracer<'_>);
    fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32));
}

pub(super) struct Traced<T>(pub(super) T);

impl<T: TracedHostObjectData> HostPayload for Traced<T> {
    fn payload(&self) -> &dyn Any {
        &self.0
    }

    fn payload_mut(&mut self) -> &mut dyn Any {
        &mut self.0
    }

    fn payload_name(&self) -> &'static str {
        "traced host data"
    }

    fn trace_gc_slots(&mut self, visitor: &mut BodyTracer<'_>) {
        self.0.trace_gc_slots(&mut HostDataTracer {
            visitor: &mut |value| value.trace_body(visitor),
        });
    }

    fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        self.0
            .visit_function_ids(&mut HostCodeLivenessTracer { visitor });
    }
}

impl HostPayload for MappedArgumentsData {
    fn payload(&self) -> &dyn Any {
        self
    }

    fn payload_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn payload_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    fn trace_gc_slots(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.context);
    }

    fn visit_function_ids(&self, _: &mut dyn FnMut(u32)) {}
}
