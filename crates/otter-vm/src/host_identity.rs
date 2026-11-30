//! Process-local identities for handles that can outlive a host turn.
//!
//! # Contents
//! - `IsolateId` distinguishes independent VM instances.
//! - [`HostRealmId`] identifies an additional realm within its owning isolate.
//!
//! # Invariants
//! Fresh and snapshot-restored isolates receive distinct identities. Host keys
//! contain only scalar data and remain valid across moving collections.
//!
//! # See also
//! - [`crate::PersistentRootId`] binds a generational slot to its isolate.

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct IsolateId(u64);

impl IsolateId {
    pub(crate) fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(
            NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .expect("isolate identity space exhausted"),
        )
    }
}

/// Opaque, non-GC identity of an additional realm in one isolate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostRealmId {
    pub(crate) owner: IsolateId,
    pub(crate) index: u32,
}

#[cfg(test)]
mod tests {
    use crate::Interpreter;

    #[test]
    fn vm_realm_operations_check_the_issuing_isolate() {
        let mut first = Interpreter::new().unwrap();
        let foreign = first.create_host_realm().unwrap();
        let mut second = Interpreter::new().unwrap();
        let local = second.create_host_realm().unwrap();
        assert_eq!(local.index, foreign.index);
        assert_ne!(local, foreign);
        assert!(!second.has_host_realm(foreign));
        assert!(
            second
                .with_host_realm::<()>(foreign, |_| panic!("entered foreign realm"))
                .is_err()
        );
        assert!(!second.dispose_host_realm(foreign));
        second
            .with_host_realm(local, |vm| {
                assert!(vm.has_host_realm(local));
                Ok(())
            })
            .unwrap();
        assert!(second.dispose_host_realm(local));
        assert!(first.has_host_realm(foreign));
    }
}
