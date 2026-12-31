//! Collector storage and the VM publication boundary.
//!
//! # Contents
//! Tracing and relocation primitives, and phase-bound VM access.
//!
//! # Invariants
//! An offset carries no generation. Each operation consumes the edge with
//! its issuing context. A copied offset cannot implement this contract.
//!
//! # See also
//! [crate::Local] survives collection. [crate::Observed] checks heap
//! identity and epoch before allowing access.

pub use crate::compressed::{AtomicWeakSlot, RawGc};
pub use crate::handle::LocalTransfer;
#[cfg(debug_assertions)]
pub use crate::heap::publication::ResidentLayout;
pub use crate::heap::publication::{
    Access, AllocateWords, AppendBytes, ChildPair, ChildSelector, Children, CopyCell, CurrentTag,
    Drain, GeneratedStore, GeneratedWordStore, GrowWords, InlineLoad, InlineStore, InlineUnits,
    Inspect, Install, InstallBank, InstallUnits, InstallWords, LiveUnits, Metadata, Mutate,
    OwnedChild, PruneUnits, Read, Relayout, ResidentSuffix, RootWrite, ScalarChange, SetScalar,
    SharedWindow, StoreWord, SuffixAccess, TableUnits, TracedWrite, TrimHead, WordLinks, WordSlice,
    resolve,
};
pub use crate::heap::{PendingRoots, Prepared};
pub use crate::image_cage::rebase_image_address;
pub use crate::trace::{ConcurrentSlotVisitor, Resident, TraceTable};
