//! Post-order traversal for JSON.parse with a callable reviver.
//!
//! # Contents
//! - `Frame` snapshots array length or enumerable names at container entry.
//! - `json_internalize_root` reads children live and applies each result once.
//!
//! # Invariants
//! - Only the original value retains source metadata, including its subtree.
//! - Every active value is rooted once, in a slot reusable by its siblings.
//! - A callback may introduce deeper objects or cycles after parsing.
//!
//! # See also
//! - [InternalizeJSONProperty](https://tc39.es/ecma262/#sec-internalizejsonproperty)

#![forbid(unsafe_code)]

use super::MAX_NESTING_DEPTH;
use super::parse::{SourceNode, Token};
use crate::native_abi::CommittedValueError;
use crate::{ActivationStack, ExecutionContext, Interpreter, Local, Value, VmPropertyKey, object};
use smallvec::smallvec;

enum Children {
    Array(std::ops::Range<usize>),
    Object(std::vec::IntoIter<String>),
    Leaf,
}

struct Frame<'a, 's> {
    name: String,
    source: Option<&'a SourceNode<'s>>,
    children: Children,
}

impl<'a, 's> Frame<'a, 's> {
    fn next_child(&mut self) -> Option<(String, Option<&'a SourceNode<'s>>)> {
        match &mut self.children {
            Children::Array(indices) => {
                let i = indices.next()?;
                Some((i.to_string(), self.source.and_then(|s| s.array_child(i))))
            }
            Children::Object(keys) => {
                let key = keys.next()?;
                let node = self.source.and_then(|s| s.object_child(&key));
                Some((key, node))
            }
            Children::Leaf => None,
        }
    }
}

impl Interpreter {
    pub(super) fn json_internalize_root(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        reviver: Local<'_>,
        original: &SourceNode<'_>,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let wrapper = vm
                .json_make_wrapper(vm.escape_scoped(original.original))
                .map_err(CommittedValueError::JavaScript)?;
            let mut path = vec![vm.scoped_value(scope, Value::object(wrapper))];
            let mut frames = Vec::new();
            // The fresh wrapper has a known own data property at "".
            let mut value = vm.escape_scoped(original.original);
            let (mut name, mut source) = (String::new(), Some(original));
            'descend: loop {
                let depth = frames.len();
                if let Some(&slot) = path.get(depth + 1) {
                    vm.set_scoped(slot, value);
                } else {
                    let slot = vm.scoped_value(scope, value);
                    path.push(slot);
                };
                let children = if !value.is_object_type() {
                    Children::Leaf
                } else if depth >= MAX_NESTING_DEPTH {
                    return Err(CommittedValueError::JavaScript(vm.err_range(
                        format!("JSON nesting exceeded {MAX_NESTING_DEPTH} levels.").into(),
                    )));
                } else if vm
                    .is_array(&value)
                    .map_err(CommittedValueError::JavaScript)?
                {
                    Children::Array(0..vm.json_length(stack, context, &value)?)
                } else {
                    let keys = vm.enumerable_own_string_keys(stack, context, value)?;
                    Children::Object(keys.into_iter())
                };
                frames.push(Frame {
                    name,
                    source,
                    children,
                });

                loop {
                    let current = path[frames.len()];
                    if let Some((key, node)) = frames.last_mut().unwrap().next_child() {
                        value = vm.get_scoped(
                            stack,
                            Some(context),
                            current,
                            &VmPropertyKey::String(&key),
                        )?;
                        source = node.filter(|n| {
                            crate::abstract_ops::same_value(
                                &value,
                                &vm.escape_scoped(n.original),
                                vm.gc_heap(),
                            )
                        });
                        name = key;
                        continue 'descend;
                    }

                    let frame = frames.pop().unwrap();
                    let holder = path[frames.len()];
                    let result = vm.with_handle_scope(|vm, args| {
                        let name = vm
                            .scoped_key_string(args, &frame.name)
                            .map_err(CommittedValueError::JavaScript)?;
                        let meta = vm
                            .scoped_object(args)
                            .map_err(CommittedValueError::JavaScript)?;
                        if let Some(Token::Primitive(text)) = frame.source.map(|node| &node.token) {
                            let text = vm
                                .scoped_string(args, text)
                                .map_err(CommittedValueError::JavaScript)?;
                            vm.scoped_define_data(
                                args,
                                meta,
                                "source",
                                text,
                                object::PropertyFlags::data_default(),
                            )
                            .map_err(CommittedValueError::JavaScript)?;
                        }
                        vm.run_callable_sync_rooted(
                            stack,
                            Some(context),
                            &vm.escape_scoped(reviver),
                            vm.escape_scoped(holder),
                            smallvec![
                                vm.escape_scoped(name),
                                vm.escape_scoped(current),
                                vm.escape_scoped(meta)
                            ],
                        )
                        .map_err(CommittedValueError::completed_call)
                    })?;
                    if frames.is_empty() {
                        return Ok(result);
                    }

                    vm.set_scoped(current, Value::undefined());
                    let key = VmPropertyKey::String(&frame.name);
                    let parent = vm.escape_scoped(holder);
                    if result.is_undefined() {
                        vm.ordinary_delete_value(stack, context, parent, &key, 0)?;
                    } else {
                        let desc = object::PartialPropertyDescriptor::from_full(
                            &object::PropertyDescriptor::data(result, true, true, true),
                        );
                        vm.define_own_property_value(stack, context, &parent, &key, desc)?;
                    }
                }
            }
        })
    }
}
