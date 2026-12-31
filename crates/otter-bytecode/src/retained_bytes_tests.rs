//! Physical retained compiler capacity used by code-space admission.
//!
//! # Contents
//! - Spare module rows, nested vectors, strings and handlers are counted.
//! - Boxed wordcode geometry remains exactly its immutable arrays.
//! - Shared contexts preserve physical slot order at the ordinal boundary.
//!
//! # Invariants
//! Retention follows actual allocated capacity; clearing a logical row never
//! silently refunds memory its Vec/String still owns.

use super::*;

#[test]
fn retained_module_counts_spare_rows_nested_strings_and_exception_capacity() {
    let mut module = BytecodeModule {
        module: String::new(),
        template_sites: Vec::new(),
        source_kind: SourceKind::JavaScript,
        functions: Vec::new(),
        function_source: None,
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
    };
    assert_eq!(module.retained_bytes(), 0);
    module.module.try_reserve_exact(129).unwrap();
    module.functions.try_reserve_exact(3).unwrap();
    module.constants.try_reserve_exact(5).unwrap();
    let base = module.module.capacity() as u64
        + (module.functions.capacity() * std::mem::size_of::<Function>()) as u64
        + (module.constants.capacity() * std::mem::size_of::<Constant>()) as u64;
    assert_eq!(module.retained_bytes(), base);
    let mut function = Function {
        name: "вызов".into(),
        module_url: "node:http".into(),
        ..Function::default()
    };
    assert_eq!(function.retained_bytes(), function.code.retained_bytes());
    function.name.try_reserve(67).unwrap();
    function.handlers.try_reserve_exact(7).unwrap();
    function.scopes.try_reserve_exact(2).unwrap();
    let mut scope = ScopeDescriptor {
        kind: ScopeKind::Body,
        flags: ScopeFlags::default(),
        slots: Vec::new(),
    };
    scope.slots.try_reserve_exact(4).unwrap();
    let mut name = String::new();
    name.try_reserve_exact(83).unwrap();
    name.push('x');
    let name_capacity = name.capacity();
    scope.slots.push(SlotDescriptor {
        name: crate::CompactString::from_string_buffer(name),
        kind: SlotKind::Var,
        exported: false,
    });
    let scope_bytes =
        (scope.slots.capacity() * std::mem::size_of::<SlotDescriptor>() + name_capacity) as u64;
    assert_eq!(scope.retained_bytes(), scope_bytes);
    let expected = function.code.retained_bytes()
        + function.name.capacity() as u64
        + (function.handlers.capacity() * std::mem::size_of::<ExceptionHandler>()) as u64
        + (function.scopes.capacity() * std::mem::size_of::<ScopeDescriptor>()) as u64
        + scope_bytes;
    function.scopes.push(scope);
    assert_eq!(function.retained_bytes(), expected);
    let handler_bytes =
        (function.handlers.capacity() * std::mem::size_of::<ExceptionHandler>()) as u64;
    function.handlers.clear();
    assert_eq!(
        function.retained_bytes(),
        expected,
        "clearing an empty table does not release its physical buffer"
    );
    module.functions.push(function);
    assert_eq!(module.retained_bytes(), base + expected);
    module.functions[0].handlers.shrink_to_fit();
    assert_eq!(module.retained_bytes(), base + expected - handler_bytes);
}

#[test]
fn scoped_ordinals_cover_the_last_verified_slot_without_truncation() {
    let count = usize::from(ContextCoord::MAX_SLOT) + 1;
    assert_eq!(SharedScope::index_len(8), 0);
    assert_eq!(SharedScope::index_len(9), 9);
    assert_eq!(SharedScope::index_len(count), count);
    let mut slots = (0..count)
        .map(|index| SlotDescriptor {
            name: format!("s{:05}", count - index).into(),
            kind: SlotKind::Var,
            exported: false,
        })
        .collect::<Vec<_>>();
    slots[count - 1].kind = SlotKind::DerivedThis;
    let scope = SharedScope::try_new(ScopeDescriptor {
        kind: ScopeKind::Params,
        flags: ScopeFlags::default(),
        slots,
    })
    .unwrap();
    assert_eq!(scope.slot_index("s00001"), Some(count - 1));
    assert_eq!(scope.derived_this_slot(), Some(ContextCoord::MAX_SLOT));
    assert_eq!(scope.slot_index("s00000"), None);
    assert_eq!(scope.slots[0].name, "s65535");
}

#[test]
fn a_shared_scope_finds_every_slot_by_name_at_any_size() {
    for count in [0usize, 3, 8, 9, 5000] {
        let descriptor = crate::ScopeDescriptor {
            kind: crate::ScopeKind::Body,
            flags: crate::ScopeFlags::default(),
            slots: (0..count)
                .map(|index| crate::SlotDescriptor {
                    name: format!("v{index}").into(),
                    kind: crate::SlotKind::Var,
                    exported: false,
                })
                .collect(),
        };
        let shared = crate::SharedScope::new(descriptor);
        for index in 0..count {
            assert_eq!(shared.slot_index(&format!("v{index}")), Some(index));
        }
        assert_eq!(shared.slot_index("absent"), None);
        // A clone shares nothing mutable and answers the same.
        assert_eq!(shared.clone().slot_index("v1"), (count > 1).then_some(1));
    }
}
