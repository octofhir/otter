//! Terminal release and finalization of a registered payload.
//!
//! # Contents
//! - [retire] consumes one stopped claim and lends its body to both hooks.
//!
//! # Invariants
//! The page owner remains armed through both hooks and any unwind.
//! Neither hook can access the cell or its header.
//!
//! # See also
//! - [super::cell::Retired] binds the cell to its registered type.

#![forbid(unsafe_code)]

use super::cell::Retired;

#[inline(always)]
pub(super) fn retire<T: crate::SafeTraceable>(
    retired: Retired<'_>,
    hooks: Option<&super::Lifecycle>,
    hosts: Option<&mut crate::host_refs::HostRefTable>,
) {
    let release = hooks.and_then(|row| row.release).zip(hosts);
    let finalize = hooks.and_then(|row| row.finalize);
    if !std::mem::needs_drop::<T>() && release.is_none() && finalize.is_none() {
        return;
    }
    // The same typed owner covers normal return and hook unwind. No hook
    // receives the ability to reproject the page or disarm destruction.
    retired.with_payload::<T>(|body| {
        if let Some((release, table)) = release {
            release(body, table);
        }
        if let Some(finalize) = finalize {
            finalize(body, &mut super::Finalize);
        }
    });
}
