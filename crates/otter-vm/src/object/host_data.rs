//! Typed storage and tracing for exotic object sidecars.
//!
//! # Contents
//! - [HostData] distinguishes external records, traced host values and
//!   the VM's own mapped arguments.
//!
//! # Invariants
//! Only a traced host payload accepts host slot stores. A parameter map
//! owns a single typed context edge and is never exposed to host borrows.
//! Heap images omit sidecar payloads.
//!
//! # See also
//! [super::ExoticSlots] owns the optional payload and its barrier.

#![forbid(unsafe_code)]

use super::{
    BodyTracer, HostCodeLivenessTracer, HostDataTracer, MappedArgumentsData, TracedHostObjectData,
};
use otter_gc::host_refs::{ErasedPageKey, HostRefTable, HostSlots};
use std::any::Any;

pub(super) enum HostData {
    Paged(ErasedPageKey),
    Traced(Box<dyn TracedHostObjectData>),
    Arguments(Box<MappedArgumentsData>),
}

impl HostData {
    pub(super) fn payload<'a>(&'a self, table: &'a HostRefTable) -> Option<&'a dyn Any> {
        match self {
            Self::Paged(record) => Some(record.get(table).expect("live host record")),
            Self::Traced(data) => Some(data.as_ref()),
            Self::Arguments(_) => None,
        }
    }

    pub(super) fn traced_mut(&mut self) -> Option<&mut dyn Any> {
        match self {
            Self::Traced(data) => Some(data.as_mut()),
            _ => None,
        }
    }

    pub(super) fn payload_name(&self) -> &'static str {
        match self {
            Self::Paged(record) => record.name(),
            Self::Traced(_) => "traced host data",
            Self::Arguments(_) => "arguments parameter map",
        }
    }

    pub(super) fn trace(&mut self, visitor: &mut BodyTracer<'_>) {
        match self {
            Self::Paged(_) => {}
            Self::Arguments(map) => visitor.handle(&mut map.context),
            Self::Traced(data) => data.trace_gc_slots(&mut HostDataTracer {
                visitor: &mut |value| value.trace_body(visitor),
            }),
        }
    }

    pub(super) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if let Self::Traced(data) = self {
            data.visit_function_ids(&mut HostCodeLivenessTracer { visitor });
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
