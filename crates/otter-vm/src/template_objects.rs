//! Scoped construction of source-owned frozen template arrays.
//!
//! # Contents
//! - Cooked/raw template strings allocated through native handle scopes.
//! - The ordinary expando descriptor for `.raw` and shared Array integrity.
//!
//! # Invariants
//! Raw and cooked strings retain exact UTF-16 units, including unpaired surrogates.
//! Every string and array remains rooted across later allocations. The source
//! function owns both the template site and realm; disposal has no ambient
//! fallback. `.raw` is non-enumerable, non-writable and non-configurable, and
//! both arrays are frozen before the cooked array becomes observable.
//!
//! # See also
//! - `eval_source` restores raw and cooked text from dynamic source.
//! - `object_internal_ops::array_define` owns Array descriptors and integrity.

#![forbid(unsafe_code)]

use crate::{
    ExecutionContext, Interpreter, JsArray, Value, VmError, VmPropertyKey, gc_trace::RootCell,
    object,
};
use otter_bytecode::TemplatePart;

impl Interpreter {
    /// §13.2.8.4 GetTemplateObject. Enter the source realm before even
    /// checking the cache: a caller cannot own or revive another realm's site.
    pub(crate) fn get_template_object(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        site_idx: u32,
    ) -> Result<JsArray, VmError> {
        let key = (context.function_base(), site_idx);
        let lookup = |vm: &mut Self| {
            if let Some(slot) = vm.cached_roots().realm.template_objects.get(&key) {
                return Ok(slot.get());
            }
            let site = context
                .template_site(site_idx)
                .ok_or(VmError::InvalidOperand)?;
            let array = vm.build_template_object(site)?;
            vm.cached_roots_mut()
                .realm
                .template_objects
                .insert(key, RootCell::new(array));
            Ok(array)
        };
        match self.foreign_function_realm(function_id) {
            Some(realm) => self.with_host_realm_id(realm, lookup),
            None => lookup(self),
        }
    }

    fn build_template_object(&mut self, site: &[TemplatePart]) -> Result<JsArray, VmError> {
        self.with_handle_scope(|vm, scope| {
            let mut raw = Vec::with_capacity(site.len());
            let mut cooked = Vec::with_capacity(site.len());
            for part in site {
                let (source, value) = match part {
                    TemplatePart::Verbatim(units) => {
                        let text = vm.scoped_utf16_string(scope, units)?;
                        (text, text)
                    }
                    TemplatePart::Escaped { raw, cooked } => (
                        vm.scoped_utf16_string(scope, raw)?,
                        vm.scoped_utf16_string(scope, cooked)?,
                    ),
                    TemplatePart::Invalid(raw) => (
                        vm.scoped_utf16_string(scope, raw)?,
                        vm.scoped_value(scope, Value::undefined()),
                    ),
                };
                raw.push(source);
                cooked.push(value);
            }
            let raw = vm.scoped_array_from(scope, &raw)?;
            let strings = vm.scoped_array_from(scope, &cooked)?;
            let array = vm
                .escape_scoped(strings)
                .as_array()
                .ok_or(VmError::InvalidOperand)?;
            if !vm.define_array_expando_property(
                array,
                &VmPropertyKey::String("raw"),
                object::PartialPropertyDescriptor {
                    value: Some(vm.escape_scoped(raw)),
                    writable: Some(false),
                    enumerable: Some(false),
                    configurable: Some(false),
                    ..Default::default()
                },
            )? {
                return Err(VmError::InvalidOperand);
            }
            let array = vm
                .escape_scoped(raw)
                .as_array()
                .ok_or(VmError::InvalidOperand)?;
            vm.set_array_integrity_level(array, true)?;
            let array = vm
                .escape_scoped(strings)
                .as_array()
                .ok_or(VmError::InvalidOperand)?;
            vm.set_array_integrity_level(array, true)?;
            vm.escape_scoped(strings)
                .as_array()
                .ok_or(VmError::InvalidOperand)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_template_cache_belongs_to_the_source_realm() {
        let mut vm = Interpreter::new().unwrap();
        let realm = vm.create_host_realm().unwrap();
        let mut module = crate::test_support::minimal_bytecode_module("template.js");
        module
            .template_sites
            .push(vec![TemplatePart::Verbatim(vec![97])]);
        let context = vm
            .with_host_realm(realm, |vm| {
                vm.link_module(module, crate::source_registry::SourceRegistry::default())
                    .map_err(|_| VmError::InvalidOperand)
            })
            .unwrap();
        let fid = context.function_base();
        vm.with_handle_scope(|vm, scope| {
            let array = vm.get_template_object(&context, fid, 0).unwrap();
            let saved = vm.scoped_value(scope, Value::array(array));
            assert!(vm.cached_roots().realm.template_objects.is_empty());
            vm.collect_minor_tracing_runtime_roots();
            let hit = vm
                .with_host_realm(realm, |vm| vm.get_template_object(&context, fid, 0))
                .unwrap();
            assert_eq!(Value::array(hit), vm.escape_scoped(saved));
            assert_eq!(vm.get_template_object(&context, fid, 0).unwrap(), hit);
        });
        assert!(vm.dispose_host_realm(realm));
        assert!(vm.get_template_object(&context, fid, 0).is_err());
    }
}
