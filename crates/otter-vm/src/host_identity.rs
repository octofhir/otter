//! Process-local identities for handles that can outlive a host turn.
//!
//! # Contents
//! - `otter_gc::root_arena::RootArenaId` distinguishes independent VM instances.
//! - [`HostRealmId`] identifies an additional realm within its owning isolate.
//!
//! # Invariants
//! Fresh and snapshot-restored isolates receive distinct identities. Host keys
//! contain only scalar data and remain valid across moving collections.
//!
//! # See also
//! - [`crate::PersistentRootId`] binds a generational slot to its isolate.

/// Opaque, non-GC identity of an additional realm in one isolate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostRealmId {
    pub(crate) owner: otter_gc::root_arena::RootArenaId,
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
