//! Flat binary encoding of a compiled module.
//!
//! The writer encodes little-endian scalars, varint instruction operands
//! and delta-encoded span tables. The reader allocates sequences from their
//! checked lengths. Static images can lend text and source maps to a module.
//! Runtime inputs produce owned data.
//!
//! # Contents
//! - [`encode_module`] — a module as flat bytes.
//! - [`encode_module_bounded`] — the same encoding with a hard output budget.
//! - [`decode_module`] — flat bytes into an immutable verified carrier.
//! - [`decode_startup_image_module`] — a linked chunk of the startup image.
//! - [`encode_module_bounded_detached`] / [`decode_module_with_source`] — the
//!   pair for a store keyed by the compile input, which leaves that input out.
//!
//! # Invariants
//! - Each template segment carries a single tag and one or two UTF-16 spellings.
//! - Ordered parameter aliases follow the overflow operands of their body.
//!   Each record carries an argument index and its storage location.
//! - Only counted instructions carry a varint length and range tag. Packed register pairs
//!   are one varint and only spilled words enter the shared table.
//! - Encoding validates every wire-length conversion. The bounded entry point
//!   stops before an append would exceed its caller's byte budget; it never
//!   constructs an oversized buffer and rejects it afterwards.
//! - Any byte string that is not something [`encode_module`] produced fails
//!   to decode rather than producing a wrong module.
//! - Reads are bounds-checked. A truncated or corrupt buffer returns a typed
//!   error and never creates a [`VerifiedBytecodeModule`] or reaches a VM
//!   consumer.
//! - The format carries no version. A reader that cannot make sense of a
//!   buffer rejects it, and the caller — which keys entries by the build that
//!   wrote them — simply produces the module again.
//! - Every decoded `String` and `Vec` shares one allocation budget. The budget
//!   has both an input-linear quota and a fixed hard ceiling, so a corrupt
//!   count cannot amplify a small cache blob into a large allocation.
//!
//! # See also
//! - [`crate::BytecodeModule`], the value this encodes.

use crate::wordcode::{FunctionCode, Instruction};
use crate::{
    ArgumentBindingStorage, ArgumentsObjectKind, BoilerplateElement, BytecodeModule, ClassHintSite,
    Constant, ExceptionHandler, Function, ImportBinding, LazyEnvironment, LazyForm, LazyFunction,
    LazyMethodKind, MappedArgumentBinding, ModuleInit, ModuleRequestKind, ModuleRequests,
    ModuleResolution, Preparse, ScopeDescriptor, ScopeFlags, ScopeKind, SkippedFunction,
    SlotDescriptor, SlotKind, SourceKind, SpanTable, TemplatePart,
    encoding::{op_from_byte, op_to_byte},
    verifier::{BytecodeVerifyError, VerifiedBytecodeModule},
};

/// Marks a buffer as this encoding. A buffer that does not start with it is
/// not something this module wrote.
const MAGIC: &[u8; 8] = b"otterbc\0";

/// Small modules need enough headroom for owned Rust collection headers, while
/// larger modules should remain proportional to their flat representation.
const DECODE_ALLOCATION_FLOOR_BYTES: usize = 64 * 1024;
const DECODE_ALLOCATION_BYTES_PER_INPUT_BYTE: usize = 16;
const DECODE_ALLOCATION_HARD_LIMIT_BYTES: usize = 256 * 1024 * 1024;

/// Encode `module` as flat bytes.
///
/// Callers accepting modules from a bounded or otherwise untrusted source
/// should use [`encode_module_bounded`]. This convenience entry point preserves
/// the historical infallible API for already-admitted in-memory modules.
#[must_use]
pub fn encode_module(module: &BytecodeModule) -> Vec<u8> {
    encode_module_with_limit(module, usize::MAX)
        .unwrap_or_else(|error| panic!("failed to encode admitted bytecode module: {error}"))
}

/// Encode `module` without ever growing the output beyond `max_bytes`.
///
/// # Errors
/// Returns [`ModuleEncodeError`] when the wire representation cannot fit its
/// fixed-width length fields, would exceed `max_bytes`, or allocation fails.
pub fn encode_module_bounded(
    module: &BytecodeModule,
    max_bytes: usize,
) -> Result<Vec<u8>, ModuleEncodeError> {
    encode_module_with_limit(module, max_bytes)
}

/// [`encode_module_bounded`] for a store keyed by the module's own compile
/// input: the function source text, which is that input, is left out and
/// marked detached, so [`decode_module_with_source`] must supply it again.
///
/// # Errors
/// See [`encode_module_bounded`].
pub fn encode_module_bounded_detached(
    module: &BytecodeModule,
    max_bytes: usize,
) -> Result<Vec<u8>, ModuleEncodeError> {
    encode_module_into(module, max_bytes, true)
}

fn encode_module_with_limit(
    module: &BytecodeModule,
    max_bytes: usize,
) -> Result<Vec<u8>, ModuleEncodeError> {
    encode_module_into(module, max_bytes, false)
}

/// The tag of a function source left out by a detached encoding.
const DETACHED_FUNCTION_SOURCE: u8 = 2;

fn encode_module_into(
    module: &BytecodeModule,
    max_bytes: usize,
    detach_source: bool,
) -> Result<Vec<u8>, ModuleEncodeError> {
    let mut out = Writer::new(max_bytes);
    out.bytes(MAGIC);
    out.string(&module.module);
    out.u8(source_kind_tag(module.source_kind));
    out.seq(&module.template_sites, |out, site| {
        out.seq(site, Writer::template_part)
    });
    out.seq(&module.functions, |out, function| {
        out.function(function, &module.module);
    });
    out.seq(&module.constants, Writer::constant);
    out.seq(&module.module_resolutions, |out, group| {
        out.string(&group.referrer);
        out.seq(&group.edges, Writer::module_resolution);
    });
    out.seq(&module.module_inits, Writer::module_init);
    match &module.function_source {
        Some(_) if detach_source => out.u8(DETACHED_FUNCTION_SOURCE),
        Some(text) => {
            out.u8(1);
            out.string(text);
        }
        None => out.u8(0),
    }
    out.seq(&module.lazy_environments, Writer::lazy_environment);
    out.finish()
}

/// Typed reason a module could not be represented as bounded flat bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModuleEncodeError {
    /// A string or sequence length does not fit the format's `u32` field.
    LengthOverflow,
    /// The next complete field would exceed the caller's output budget.
    SizeLimitExceeded,
    /// Reserving the required output storage failed.
    AllocationFailed,
}

impl std::fmt::Display for ModuleEncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LengthOverflow => write!(f, "bytecode field length exceeds u32"),
            Self::SizeLimitExceeded => write!(f, "encoded bytecode exceeds output limit"),
            Self::AllocationFailed => write!(f, "encoded bytecode allocation failed"),
        }
    }
}

impl std::error::Error for ModuleEncodeError {}

/// Typed reason a flat bytecode blob was rejected.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModuleDecodeError {
    /// The buffer is truncated, malformed, or has trailing data.
    MalformedEncoding,
    /// The flat shape decoded, but the module violates VM admission
    /// invariants.
    Verify(BytecodeVerifyError),
}

impl std::fmt::Display for ModuleDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MalformedEncoding => write!(f, "malformed flat bytecode encoding"),
            Self::Verify(error) => write!(f, "invalid bytecode module: {error}"),
        }
    }
}

impl std::error::Error for ModuleDecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MalformedEncoding => None,
            Self::Verify(error) => Some(error),
        }
    }
}

/// Decode a base-zero module the product build produced and verified, whose
/// bytes are embedded in this executable (see
/// [`VerifiedBytecodeModule::from_build_artifact`]). Never for bytes read or
/// received at runtime: those go through [`decode_module`].
///
/// # Errors
/// Returns [`ModuleDecodeError`] for malformed bytes.
pub fn decode_build_artifact(
    bytes: &'static [u8],
) -> Result<VerifiedBytecodeModule, ModuleDecodeError> {
    let module = decode_module_parts(Reader::embedded(bytes), None)
        .ok_or(ModuleDecodeError::MalformedEncoding)?;
    VerifiedBytecodeModule::from_build_artifact(module).map_err(ModuleDecodeError::Verify)
}

/// [`decode_build_artifact`] for a linked chunk the executable's startup
/// image carries, its function ids already based at `function_base`.
///
/// # Errors
/// Returns [`ModuleDecodeError`] for malformed bytes.
pub fn decode_startup_image_module(
    bytes: &'static [u8],
    function_base: u32,
) -> Result<VerifiedBytecodeModule, ModuleDecodeError> {
    let module = decode_module_parts(Reader::embedded(bytes), None)
        .ok_or(ModuleDecodeError::MalformedEncoding)?;
    VerifiedBytecodeModule::from_build_artifact_at_base(module, function_base)
        .map_err(ModuleDecodeError::Verify)
}

/// Decode and verify a normal base-zero module.
///
/// # Errors
/// Returns [`ModuleDecodeError`] for malformed bytes or a structurally invalid
/// module.
pub fn decode_module(bytes: &[u8]) -> Result<VerifiedBytecodeModule, ModuleDecodeError> {
    let module = decode_unverified_module(bytes).ok_or(ModuleDecodeError::MalformedEncoding)?;
    VerifiedBytecodeModule::new(module).map_err(ModuleDecodeError::Verify)
}

/// [`decode_module`] for bytes [`encode_module_bounded_detached`] wrote:
/// `source` is the compile input the store keyed them by, and becomes the
/// function source again.
///
/// # Errors
/// See [`decode_module`].
pub fn decode_module_with_source(
    bytes: &[u8],
    source: &str,
) -> Result<VerifiedBytecodeModule, ModuleDecodeError> {
    let module = decode_module_parts(Reader::new(bytes), Some(source))
        .ok_or(ModuleDecodeError::MalformedEncoding)?;
    VerifiedBytecodeModule::new(module).map_err(ModuleDecodeError::Verify)
}

/// [`decode_module`] without the verifier, for a caller that links the
/// module next: linking verifies it, so it is verified once. `source` is
/// the text a detached encoding left out, as [`decode_module_with_source`]
/// takes it.
///
/// # Errors
/// [`ModuleDecodeError::MalformedEncoding`] when `bytes` hold no module.
pub fn decode_module_for_link(
    bytes: &[u8],
    source: Option<&str>,
) -> Result<BytecodeModule, ModuleDecodeError> {
    decode_module_parts(Reader::new(bytes), source).ok_or(ModuleDecodeError::MalformedEncoding)
}

fn decode_unverified_module(bytes: &[u8]) -> Option<BytecodeModule> {
    decode_module_parts(Reader::new(bytes), None)
}

fn decode_module_parts(
    mut input: Reader<'_>,
    detached_source: Option<&str>,
) -> Option<BytecodeModule> {
    if input.bytes(MAGIC.len())? != MAGIC {
        return None;
    }
    let module = input.string()?;
    let source_kind = source_kind_from_tag(input.u8()?)?;
    let template_sites = input.seq(Reader::template_site)?;
    let functions = input.seq(|input| input.function(&module))?;
    let constants = input.seq(Reader::constant)?;
    let module_resolutions = input.seq(|input| {
        Some(ModuleRequests {
            referrer: input.string()?,
            edges: input.seq(Reader::module_resolution)?,
        })
    })?;
    let module_inits = input.seq(Reader::module_init)?;
    let function_source = match input.u8()? {
        0 => None,
        1 => Some(if let Some(image) = input.image {
            let len = input.u32()? as usize;
            let start = input.at;
            input.bytes(len)?;
            std::borrow::Cow::Borrowed(std::str::from_utf8(&image[start..input.at]).ok()?)
        } else {
            std::borrow::Cow::Owned(input.string()?)
        }),
        // The caller supplies a detached source; its copy is bounded by
        // that source, not by the encoded bytes the budget guards.
        DETACHED_FUNCTION_SOURCE => Some(std::borrow::Cow::Owned(detached_source?.to_owned())),
        _ => return None,
    };
    let lazy_environments = input.seq(Reader::lazy_environment)?;
    if !input.is_at_end() {
        return None;
    }
    Some(BytecodeModule {
        module,
        template_sites,
        source_kind,
        functions,
        function_source,
        constants,
        module_resolutions,
        module_inits,
        lazy_environments,
    })
}

struct Writer {
    out: Vec<u8>,
    max_bytes: usize,
    error: Option<ModuleEncodeError>,
}

impl Writer {
    fn new(max_bytes: usize) -> Self {
        let initial_capacity = max_bytes.min(64 * 1024);
        let mut out = Vec::new();
        let error = out
            .try_reserve_exact(initial_capacity)
            .err()
            .map(|_| ModuleEncodeError::AllocationFailed);
        Self {
            out,
            max_bytes,
            error,
        }
    }

    fn finish(self) -> Result<Vec<u8>, ModuleEncodeError> {
        self.error.map_or(Ok(self.out), Err)
    }

    fn has_failed(&self) -> bool {
        self.error.is_some()
    }

    fn set_error(&mut self, error: ModuleEncodeError) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if self.has_failed() {
            return;
        }
        let Some(new_len) = self.out.len().checked_add(bytes.len()) else {
            self.set_error(ModuleEncodeError::SizeLimitExceeded);
            return;
        };
        if new_len > self.max_bytes {
            self.set_error(ModuleEncodeError::SizeLimitExceeded);
            return;
        }
        let spare = self.out.capacity().saturating_sub(self.out.len());
        if spare < bytes.len() {
            let target_capacity = self
                .out
                .capacity()
                .saturating_mul(2)
                .max(new_len)
                .min(self.max_bytes);
            let additional = target_capacity.saturating_sub(self.out.len());
            if self.out.try_reserve_exact(additional).is_err() {
                self.set_error(ModuleEncodeError::AllocationFailed);
                return;
            }
        }
        self.out.extend_from_slice(bytes);
    }

    fn wire_len(&mut self, len: usize) -> Option<u32> {
        match u32::try_from(len) {
            Ok(len) => Some(len),
            Err(_) => {
                self.set_error(ModuleEncodeError::LengthOverflow);
                None
            }
        }
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.append(bytes);
    }

    fn u8(&mut self, value: u8) {
        self.append(&[value]);
    }

    fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    fn u16(&mut self, value: u16) {
        self.append(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.append(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.append(&value.to_le_bytes());
    }

    /// Unsigned LEB128.
    fn varint(&mut self, value: u32) {
        self.varint_wide(u64::from(value));
    }

    /// Unsigned LEB128 of a value of at most 35 bits.
    fn varint_wide(&mut self, mut value: u64) {
        let mut buffer = [0u8; 5];
        let mut len = 0;
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                buffer[len] = byte;
                len += 1;
                break;
            }
            buffer[len] = byte | 0x80;
            len += 1;
        }
        self.append(&buffer[..len]);
    }

    fn span(&mut self, span: (u32, u32)) {
        self.u32(span.0);
        self.u32(span.1);
    }

    fn string(&mut self, value: &str) {
        let Some(len) = self.wire_len(value.len()) else {
            return;
        };
        self.u32(len);
        self.bytes(value.as_bytes());
    }

    fn optional_string(&mut self, value: Option<&String>) {
        match value {
            Some(value) => {
                self.bool(true);
                self.string(value);
            }
            None => self.bool(false),
        }
    }

    fn utf16(&mut self, units: &[u16]) {
        let Some(len) = self.wire_len(units.len()) else {
            return;
        };
        self.u32(len);
        for unit in units {
            if self.has_failed() {
                break;
            }
            self.u16(*unit);
        }
    }

    fn seq<T>(&mut self, items: &[T], mut write: impl FnMut(&mut Self, &T)) {
        let Some(len) = self.wire_len(items.len()) else {
            return;
        };
        self.u32(len);
        for item in items {
            if self.has_failed() {
                break;
            }
            write(self, item);
        }
    }

    fn u32_seq(&mut self, items: &[u32]) {
        let Some(len) = self.wire_len(items.len()) else {
            return;
        };
        self.u32(len);
        for item in items {
            if self.has_failed() {
                break;
            }
            self.u32(*item);
        }
    }

    fn template_part(&mut self, part: &TemplatePart) {
        match part {
            TemplatePart::Verbatim(text) => {
                self.u8(0);
                self.utf16(text);
            }
            TemplatePart::Escaped { raw, cooked } => {
                self.u8(1);
                self.utf16(raw);
                self.utf16(cooked);
            }
            TemplatePart::Invalid(raw) => {
                self.u8(2);
                self.utf16(raw);
            }
        }
    }

    fn constant(&mut self, constant: &Constant) {
        match constant {
            Constant::String { utf16 } => {
                self.u8(0);
                self.utf16(utf16);
            }
            Constant::StringLiteral { utf16 } => {
                self.u8(6);
                self.utf16(utf16);
            }
            Constant::Number { bits } => {
                self.u8(1);
                self.u64(*bits);
            }
            Constant::FunctionId { index } => {
                self.u8(2);
                self.u32(*index);
            }
            Constant::BigInt { decimal } => {
                self.u8(3);
                self.string(decimal);
            }
            Constant::RegExp {
                pattern_utf16,
                flags,
            } => {
                self.u8(4);
                self.utf16(pattern_utf16);
                self.string(flags);
            }
            Constant::ArrayBoilerplate { elements } => {
                self.u8(5);
                self.seq(elements, |writer, element| {
                    writer.boilerplate_element(element)
                });
            }
        }
    }

    fn boilerplate_element(&mut self, element: &BoilerplateElement) {
        match element {
            BoilerplateElement::Number { bits } => {
                self.u8(0);
                self.u64(*bits);
            }
            BoilerplateElement::String { utf16 } => {
                self.u8(1);
                self.utf16(utf16);
            }
            BoilerplateElement::Boolean { value } => {
                self.u8(2);
                self.bool(*value);
            }
            BoilerplateElement::Null => self.u8(3),
            BoilerplateElement::Undefined => self.u8(4),
            BoilerplateElement::Hole => self.u8(5),
        }
    }

    fn module_resolution(&mut self, edge: &ModuleResolution) {
        self.string(&edge.specifier);
        self.optional_string(edge.attr_type.as_ref());
        self.string(&edge.target);
        self.u8(match edge.kind {
            ModuleRequestKind::Eager => 0,
            ModuleRequestKind::Deferred => 1,
            ModuleRequestKind::Dynamic => 2,
        });
    }

    fn module_init(&mut self, init: &ModuleInit) {
        self.string(&init.url);
        self.u32(init.function_id);
    }

    fn spans(&mut self, spans: &SpanTable) {
        let (Some(count), Some(len)) = (
            self.wire_len(spans.len()),
            self.wire_len(spans.as_bytes().len()),
        ) else {
            return;
        };
        self.u32(count);
        self.u32(len);
        self.append(spans.as_bytes());
    }

    fn class_hint_site(&mut self, site: &ClassHintSite) {
        self.u32(site.pc);
        self.u32(site.class_function_id);
    }

    fn exception_handler(&mut self, handler: &ExceptionHandler) {
        self.u32(handler.start);
        self.u32(handler.end);
        self.u32(handler.target);
        self.u16(handler.exception);
    }

    fn slot_descriptor(&mut self, slot: &SlotDescriptor) {
        self.string(&slot.name);
        let (tag, payload) = slot_kind_tag(slot.kind);
        self.u8(tag);
        if let Some(payload) = payload {
            self.bool(payload);
        }
        self.bool(slot.exported);
    }

    fn scope_descriptor(&mut self, scope: &ScopeDescriptor) {
        self.u8(scope_kind_tag(scope.kind));
        self.bool(scope.flags.strict);
        self.bool(scope.flags.var_scope);
        self.bool(scope.flags.has_extension);
        self.seq(&scope.slots, Self::slot_descriptor);
    }

    fn mapped_argument_binding(&mut self, binding: &MappedArgumentBinding) {
        self.u16(binding.argument_index);
        match binding.storage {
            ArgumentBindingStorage::Register { reg } => {
                self.u8(0);
                self.u16(reg);
            }
            ArgumentBindingStorage::Context { reg, slot } => {
                self.u8(1);
                self.u16(reg);
                self.u16(slot);
            }
        }
    }

    fn function_code(&mut self, code: &FunctionCode) {
        let (instructions, overflow) = code.raw_parts();
        let Some(len) = self.wire_len(instructions.len()) else {
            return;
        };
        self.u32(len);
        for instruction in instructions {
            if self.has_failed() {
                break;
            }
            self.u8(op_to_byte(instruction.op));
            if let Some(list) = instruction.encoded_list() {
                self.varint(list);
            }
            for &word in instruction.encoded_words() {
                self.varint(word);
            }
        }
        self.u32_seq(overflow);
        self.seq(
            code.mapped_argument_bindings(),
            Self::mapped_argument_binding,
        );
        self.seq(code.handlers().as_slice(), Self::exception_handler);
    }

    fn function(&mut self, function: &Function, module_url: &str) {
        self.u32(function.id);
        self.string(&function.name);
        self.span(function.span);
        self.u16(function.locals);
        self.u16(function.scratch);
        self.u16(function.param_count);
        self.u16(function.length);
        self.seq(&function.scopes, |writer, scope| {
            writer.scope_descriptor(scope)
        });
        for flag in [
            function.is_strict,
            function.is_arrow,
            function.is_method,
            function.has_rest,
            function.is_async,
            function.is_generator,
            function.is_async_generator,
            function.is_module,
            function.is_derived_constructor,
            function.needs_arguments,
            function.contains_direct_eval,
            function.primordial_iteration,
            function.ignores_this,
            function.asm_module,
        ] {
            self.bool(flag);
        }
        self.u8(match function.arguments_object_kind {
            ArgumentsObjectKind::Unmapped => 0,
            ArgumentsObjectKind::Mapped => 1,
        });
        if function.module_url == module_url {
            self.bool(true);
        } else {
            self.bool(false);
            self.string(&function.module_url);
        }
        match function.source_text_range {
            Some(range) => {
                self.bool(true);
                self.span(range);
            }
            None => self.bool(false),
        }
        match &function.lazy {
            Some(lazy) => {
                self.bool(true);
                self.lazy_function(lazy);
            }
            None => self.bool(false),
        }
        match &function.preparse {
            Some(preparse) => {
                self.bool(true);
                self.seq(&preparse.names, |out, name| out.string(name));
                self.seq(&preparse.skipped, Self::skipped_function);
            }
            None => self.bool(false),
        }
        self.function_code(&function.code);
        self.spans(&function.spans);
        self.u32_seq(&function.number_hint_sites);
        self.seq(&function.class_hint_sites, Self::class_hint_site);
    }
}

impl Writer {
    fn skipped_function(&mut self, skipped: &SkippedFunction) {
        self.span(skipped.span);
        self.span(skipped.blank);
        self.u32_seq(&skipped.escape);
        self.u32_seq(&skipped.escape_writes);
        self.bool(skipped.escape_eval);
        self.bool(skipped.contains_eval);
        self.seq(&skipped.children, Self::skipped_function);
    }

    fn lazy_function(&mut self, lazy: &LazyFunction) {
        self.span(lazy.range);
        match lazy.form {
            LazyForm::Function => self.u8(0),
            LazyForm::Arrow {
                enclosing_async,
                enclosing_generator,
                new_target_allowed,
                in_field_initializer,
            } => {
                self.u8(1);
                self.bool(enclosing_async);
                self.bool(enclosing_generator);
                self.bool(new_target_allowed);
                self.bool(in_field_initializer);
            }
            LazyForm::FunctionDeclaration => self.u8(4),
            LazyForm::ObjectMethod(kind) => {
                self.u8(2);
                self.u8(lazy_method_kind_tag(kind));
            }
            LazyForm::ClassMethod(kind) => {
                self.u8(3);
                self.u8(lazy_method_kind_tag(kind));
            }
        }
        self.u8(lazy.super_binding as u8);
        for flag in [
            lazy.outer_strict,
            lazy.self_binding,
            lazy.module_goal,
            lazy.typescript,
            lazy.jsx,
        ] {
            self.bool(flag);
        }
    }

    fn lazy_environment(&mut self, environment: &LazyEnvironment) {
        self.string(&environment.module_url);
        self.seq(&environment.imports, |out, (alias, binding)| {
            out.string(alias);
            match binding {
                ImportBinding::Named { target, name } => {
                    out.u8(0);
                    out.string(target);
                    out.string(name);
                }
                ImportBinding::Namespace { target, deferred } => {
                    out.u8(1);
                    out.string(target);
                    out.bool(*deferred);
                }
            }
        });
        self.seq(&environment.script_lexicals, |out, name| out.string(name));
    }
}

const fn lazy_method_kind_tag(kind: LazyMethodKind) -> u8 {
    match kind {
        LazyMethodKind::Method => 0,
        LazyMethodKind::Getter => 1,
        LazyMethodKind::Setter => 2,
    }
}

fn lazy_method_kind_from_tag(tag: u8) -> Option<LazyMethodKind> {
    Some(match tag {
        0 => LazyMethodKind::Method,
        1 => LazyMethodKind::Getter,
        2 => LazyMethodKind::Setter,
        _ => return None,
    })
}

struct Reader<'a> {
    // Only embedded() can retain the input beyond the decode call.
    image: Option<&'static [u8]>,
    input: &'a [u8],
    at: usize,
    allocation_budget: usize,
}

impl<'a> Reader<'a> {
    fn embedded(input: &'static [u8]) -> Self {
        Self {
            image: Some(input),
            ..Self::new(input)
        }
    }

    fn new(input: &'a [u8]) -> Self {
        let allocation_budget = input
            .len()
            .checked_mul(DECODE_ALLOCATION_BYTES_PER_INPUT_BYTE)
            .and_then(|bytes| bytes.checked_add(DECODE_ALLOCATION_FLOOR_BYTES))
            .unwrap_or(DECODE_ALLOCATION_HARD_LIMIT_BYTES)
            .min(DECODE_ALLOCATION_HARD_LIMIT_BYTES);
        Self {
            input,
            image: None,
            at: 0,
            allocation_budget,
        }
    }

    fn is_at_end(&self) -> bool {
        self.at == self.input.len()
    }

    fn remaining(&self) -> usize {
        self.input.len() - self.at
    }

    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(count)?;
        let slice = self.input.get(self.at..end)?;
        self.at = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }

    fn bool(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }

    /// Canonical unsigned LEB128 of a `u32`.
    fn varint(&mut self) -> Option<u32> {
        u32::try_from(self.varint_wide()?).ok()
    }

    /// Canonical unsigned LEB128 of at most five bytes: no redundant trailing
    /// zero group.
    fn varint_wide(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for index in 0..5 {
            let byte = self.u8()?;
            value |= u64::from(byte & 0x7f) << (7 * index);
            if byte & 0x80 == 0 {
                if index > 0 && byte == 0 {
                    return None;
                }
                return Some(value);
            }
        }
        None
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }

    fn span(&mut self) -> Option<(u32, u32)> {
        Some((self.u32()?, self.u32()?))
    }

    /// A sequence length, rejected when it exceeds what is left to read.
    ///
    /// `per_item` is the smallest number of bytes one item can occupy, so a
    /// corrupt count cannot make the reader pre-size a huge vector.
    fn count(&mut self, per_item: usize) -> Option<usize> {
        let count = self.u32()? as usize;
        if count.checked_mul(per_item.max(1))? > self.remaining() {
            return None;
        }
        Some(count)
    }

    fn charge_allocation(&mut self, bytes: usize) -> Option<()> {
        self.allocation_budget = self.allocation_budget.checked_sub(bytes)?;
        Some(())
    }

    fn vec_with_exact_capacity<T>(&mut self, count: usize) -> Option<Vec<T>> {
        let bytes = count.checked_mul(std::mem::size_of::<T>())?;
        self.charge_allocation(bytes)?;
        let mut items = Vec::new();
        items.try_reserve_exact(count).ok()?;
        Some(items)
    }

    fn compact(&mut self) -> Option<crate::CompactString> {
        let len = self.u32()? as usize;
        let text = std::str::from_utf8(self.bytes(len)?).ok()?;
        self.metadata_text(text)
    }

    fn metadata_text(&mut self, text: &str) -> Option<crate::CompactString> {
        if text.len() > size_of::<crate::CompactString>() {
            self.charge_allocation(text.len())?;
        }
        crate::CompactString::try_new(text).ok()
    }

    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        let value = std::str::from_utf8(self.bytes(len)?).ok()?;
        self.charge_allocation(len)?;
        let mut decoded = String::new();
        decoded.try_reserve_exact(len).ok()?;
        decoded.push_str(value);
        Some(decoded)
    }

    fn optional_string(&mut self) -> Option<Option<String>> {
        if self.bool()? {
            Some(Some(self.string()?))
        } else {
            Some(None)
        }
    }

    fn constant_units(&mut self) -> Option<smallvec::SmallVec<[u16; 16]>> {
        let count = self.count(2)?;
        let mut units = smallvec::SmallVec::new();
        if count > units.inline_size() {
            self.charge_allocation(count.checked_mul(size_of::<u16>())?)?;
            units.try_reserve_exact(count).ok()?;
        }
        for _ in 0..count {
            units.push(self.u16()?);
        }
        Some(units)
    }

    fn utf16(&mut self) -> Option<Vec<u16>> {
        let count = self.count(2)?;
        let mut units = self.vec_with_exact_capacity(count)?;
        for _ in 0..count {
            units.push(self.u16()?);
        }
        Some(units)
    }

    fn seq<T>(&mut self, mut read: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let count = self.count(1)?;
        let mut items = self.vec_with_exact_capacity(count)?;
        for _ in 0..count {
            items.push(read(self)?);
        }
        Some(items)
    }

    fn u32_seq(&mut self) -> Option<Vec<u32>> {
        let count = self.count(4)?;
        let mut items = self.vec_with_exact_capacity(count)?;
        for _ in 0..count {
            items.push(self.u32()?);
        }
        Some(items)
    }

    fn template_site(&mut self) -> Option<Vec<TemplatePart>> {
        // Every segment needs at least a tag and a UTF-16 length.
        let count = self.count(5)?;
        let mut parts = self.vec_with_exact_capacity(count)?;
        for _ in 0..count {
            parts.push(match self.u8()? {
                0 => TemplatePart::Verbatim(self.utf16()?),
                1 => TemplatePart::Escaped {
                    raw: self.utf16()?,
                    cooked: self.utf16()?,
                },
                2 => TemplatePart::Invalid(self.utf16()?),
                _ => return None,
            });
        }
        Some(parts)
    }

    fn constant(&mut self) -> Option<Constant> {
        Some(match self.u8()? {
            0 => Constant::String {
                utf16: self.constant_units()?,
            },
            6 => Constant::StringLiteral {
                utf16: self.constant_units()?,
            },
            1 => Constant::Number { bits: self.u64()? },
            2 => Constant::FunctionId { index: self.u32()? },
            3 => Constant::BigInt {
                decimal: self.string()?,
            },
            4 => Constant::RegExp {
                pattern_utf16: self.utf16()?,
                flags: self.string()?,
            },
            5 => Constant::ArrayBoilerplate {
                elements: self.seq(Self::boilerplate_element)?,
            },
            _ => return None,
        })
    }

    fn boilerplate_element(&mut self) -> Option<BoilerplateElement> {
        Some(match self.u8()? {
            0 => BoilerplateElement::Number { bits: self.u64()? },
            1 => BoilerplateElement::String {
                utf16: self.utf16()?,
            },
            2 => BoilerplateElement::Boolean {
                value: self.bool()?,
            },
            3 => BoilerplateElement::Null,
            4 => BoilerplateElement::Undefined,
            5 => BoilerplateElement::Hole,
            _ => return None,
        })
    }

    fn module_resolution(&mut self) -> Option<ModuleResolution> {
        Some(ModuleResolution {
            specifier: self.string()?,
            attr_type: self.optional_string()?,
            target: self.string()?,
            kind: match self.u8()? {
                0 => ModuleRequestKind::Eager,
                1 => ModuleRequestKind::Deferred,
                2 => ModuleRequestKind::Dynamic,
                _ => return None,
            },
        })
    }

    fn module_init(&mut self) -> Option<ModuleInit> {
        Some(ModuleInit {
            url: self.string()?,
            function_id: self.u32()?,
        })
    }

    /// The table bytes are taken as stored; the verifier checks they decode
    /// before the function runs.
    fn spans(&mut self) -> Option<SpanTable> {
        let count = self.u32()?;
        let len = self.u32()? as usize;
        // Each entry occupies at least a tag and an end delta.
        if (count as usize).checked_mul(2)? > len {
            return None;
        }
        if let Some(image) = self.image {
            let start = self.at;
            self.bytes(len)?;
            return Some(SpanTable::from_image(count, &image[start..self.at]));
        }
        self.charge_allocation(len)?;
        Some(SpanTable::from_parts(count, self.bytes(len)?.into()))
    }

    fn class_hint_site(&mut self) -> Option<ClassHintSite> {
        Some(ClassHintSite {
            pc: self.u32()?,
            class_function_id: self.u32()?,
        })
    }

    fn exception_handler(&mut self) -> Option<ExceptionHandler> {
        Some(ExceptionHandler {
            start: self.u32()?,
            end: self.u32()?,
            target: self.u32()?,
            exception: self.u16()?,
        })
    }

    fn slot_descriptor(&mut self) -> Option<SlotDescriptor> {
        let name = self.compact()?;
        let tag = self.u8()?;
        let payload = if slot_kind_has_payload(tag) {
            Some(self.bool()?)
        } else {
            None
        };
        Some(SlotDescriptor {
            name,
            kind: slot_kind_from_tag(tag, payload)?,
            exported: self.bool()?,
        })
    }

    fn scope_descriptor(&mut self) -> Option<ScopeDescriptor> {
        Some(ScopeDescriptor {
            kind: scope_kind_from_tag(self.u8()?)?,
            flags: ScopeFlags {
                strict: self.bool()?,
                var_scope: self.bool()?,
                has_extension: self.bool()?,
            },
            slots: self.seq(Self::slot_descriptor)?,
        })
    }

    fn mapped_argument_binding(&mut self) -> Option<MappedArgumentBinding> {
        let argument_index = self.u16()?;
        let storage = match self.u8()? {
            0 => ArgumentBindingStorage::Register { reg: self.u16()? },
            1 => ArgumentBindingStorage::Context {
                reg: self.u16()?,
                slot: self.u16()?,
            },
            _ => return None,
        };
        Some(MappedArgumentBinding {
            argument_index,
            storage,
        })
    }

    fn function_code(&mut self) -> Option<FunctionCode> {
        // A zero-operand record is just its opcode.
        let count = self.count(1)?;
        let mut instructions = self.vec_with_exact_capacity(count)?;
        for _ in 0..count {
            let op = op_from_byte(self.u8()?)?;
            let list = if crate::opcode_schema::opcode_schema(op)
                .operand_shape
                .variadic()
                .is_some()
            {
                Some(self.varint()?)
            } else {
                None
            };
            let mut inst = Instruction::from_encoding(op, list)?;
            for word in inst.encoded_words_mut() {
                *word = self.varint()?;
            }
            instructions.push(inst);
        }
        let overflow = self.u32_seq()?;
        let aliases = self.seq(Self::mapped_argument_binding)?;
        Some(FunctionCode::from_raw_parts(
            instructions,
            overflow,
            self.seq(Self::exception_handler)?,
            aliases,
        ))
    }

    fn function(&mut self, module_url: &str) -> Option<Function> {
        let id = self.u32()?;
        let name = self.compact()?;
        let span = self.span()?;
        let locals = self.u16()?;
        let scratch = self.u16()?;
        let param_count = self.u16()?;
        let length = self.u16()?;
        let scopes = self.seq(|reader| {
            let scope = reader.scope_descriptor()?;
            reader
                .charge_allocation(crate::SharedScope::shared_bytes(scope.slots.len()) as usize)?;
            Some(scope)
        })?;
        self.charge_allocation(crate::ScopeTable::table_bytes(scopes.len()) as usize)?;
        let scopes = scopes.into();
        let is_strict = self.bool()?;
        let is_arrow = self.bool()?;
        let is_method = self.bool()?;
        let has_rest = self.bool()?;
        let is_async = self.bool()?;
        let is_generator = self.bool()?;
        let is_async_generator = self.bool()?;
        let is_module = self.bool()?;
        let is_derived_constructor = self.bool()?;
        let needs_arguments = self.bool()?;
        let contains_direct_eval = self.bool()?;
        let primordial_iteration = self.bool()?;
        let ignores_this = self.bool()?;
        let asm_module = self.bool()?;
        let arguments_object_kind = match self.u8()? {
            0 => ArgumentsObjectKind::Unmapped,
            1 => ArgumentsObjectKind::Mapped,
            _ => return None,
        };
        let module_url = if self.bool()? {
            self.metadata_text(module_url)?
        } else {
            self.compact()?
        };
        let source_text_range = if self.bool()? {
            Some(self.span()?)
        } else {
            None
        };
        let lazy = if self.bool()? {
            Some(self.lazy_function()?)
        } else {
            None
        };
        let preparse = if self.bool()? {
            Some(Box::new(Preparse {
                names: self.seq(Reader::string)?,
                skipped: self.seq(Self::skipped_function)?,
            }))
        } else {
            None
        };
        let code = self.function_code()?;
        let spans = self.spans()?;
        let number_hint_sites = self.u32_seq()?;
        let class_hint_sites = self.seq(Self::class_hint_site)?;
        Some(Function {
            id,
            name,
            span,
            locals,
            scratch,
            param_count,
            length,
            scopes,
            is_strict,
            is_arrow,
            is_method,
            has_rest,
            is_async,
            is_generator,
            is_async_generator,
            is_module,
            is_derived_constructor,
            needs_arguments,
            arguments_object_kind,
            module_url,
            contains_direct_eval,
            primordial_iteration,
            ignores_this,
            asm_module,
            source_text_range,
            lazy,
            preparse,
            code,
            spans,
            number_hint_sites,
            class_hint_sites,
        })
    }

    fn skipped_function(&mut self) -> Option<SkippedFunction> {
        Some(SkippedFunction {
            span: self.span()?,
            blank: self.span()?,
            escape: self.u32_seq()?,
            escape_writes: self.u32_seq()?,
            escape_eval: self.bool()?,
            contains_eval: self.bool()?,
            children: self.seq(Self::skipped_function)?,
        })
    }

    fn lazy_function(&mut self) -> Option<LazyFunction> {
        let range = self.span()?;
        let form = match self.u8()? {
            0 => LazyForm::Function,
            1 => LazyForm::Arrow {
                enclosing_async: self.bool()?,
                enclosing_generator: self.bool()?,
                new_target_allowed: self.bool()?,
                in_field_initializer: self.bool()?,
            },
            4 => LazyForm::FunctionDeclaration,
            2 => LazyForm::ObjectMethod(lazy_method_kind_from_tag(self.u8()?)?),
            3 => LazyForm::ClassMethod(lazy_method_kind_from_tag(self.u8()?)?),
            _ => return None,
        };
        Some(LazyFunction {
            range,
            form,
            super_binding: crate::SuperBinding::from_tag(self.u8()?)?,
            outer_strict: self.bool()?,
            self_binding: self.bool()?,
            module_goal: self.bool()?,
            typescript: self.bool()?,
            jsx: self.bool()?,
        })
    }

    fn lazy_environment(&mut self) -> Option<LazyEnvironment> {
        let module_url = self.string()?;
        let imports = self.seq(|input| {
            let alias = input.string()?;
            let binding = match input.u8()? {
                0 => ImportBinding::Named {
                    target: input.string()?,
                    name: input.string()?,
                },
                1 => ImportBinding::Namespace {
                    target: input.string()?,
                    deferred: input.bool()?,
                },
                _ => return None,
            };
            Some((alias, binding))
        })?;
        let script_lexicals = self.seq(Reader::string)?;
        Some(LazyEnvironment {
            module_url,
            imports,
            script_lexicals,
        })
    }
}

const fn scope_kind_tag(kind: ScopeKind) -> u8 {
    match kind {
        ScopeKind::FunctionName => 0,
        ScopeKind::Callee => 1,
        ScopeKind::Params => 2,
        ScopeKind::Body => 3,
        ScopeKind::Lexical => 4,
        ScopeKind::Block => 5,
        ScopeKind::Catch => 6,
        ScopeKind::ForHead => 7,
        ScopeKind::Switch => 8,
        ScopeKind::With => 9,
        ScopeKind::Class => 10,
        ScopeKind::ObjectHome => 11,
        ScopeKind::EvalVar => 12,
        ScopeKind::EvalLexical => 13,
        ScopeKind::Module => 14,
    }
}

const fn scope_kind_from_tag(tag: u8) -> Option<ScopeKind> {
    Some(match tag {
        0 => ScopeKind::FunctionName,
        1 => ScopeKind::Callee,
        2 => ScopeKind::Params,
        3 => ScopeKind::Body,
        4 => ScopeKind::Lexical,
        5 => ScopeKind::Block,
        6 => ScopeKind::Catch,
        7 => ScopeKind::ForHead,
        8 => ScopeKind::Switch,
        9 => ScopeKind::With,
        10 => ScopeKind::Class,
        11 => ScopeKind::ObjectHome,
        12 => ScopeKind::EvalVar,
        13 => ScopeKind::EvalLexical,
        14 => ScopeKind::Module,
        _ => return None,
    })
}

/// Slot-kind tag plus the Boolean payload `Param` and `CatchParam` carry.
const fn slot_kind_tag(kind: SlotKind) -> (u8, Option<bool>) {
    match kind {
        SlotKind::Var => (0, None),
        SlotKind::FunctionDecl => (1, None),
        SlotKind::Arguments => (2, None),
        SlotKind::Param { checked } => (3, Some(checked)),
        SlotKind::Let => (4, None),
        SlotKind::Const => (5, None),
        SlotKind::Class => (6, None),
        SlotKind::DerivedThis => (7, None),
        SlotKind::FnSelfName => (8, None),
        SlotKind::CatchParam { simple } => (9, Some(simple)),
        SlotKind::WithObject => (10, None),
        SlotKind::PrivateName => (11, None),
        SlotKind::PrivateBrand => (12, None),
        SlotKind::SuperHome => (13, None),
        SlotKind::ClassSelf => (16, None),
        SlotKind::ModuleEnv => (17, None),
        SlotKind::ImportMeta => (18, None),
        SlotKind::Synthetic => (19, None),
        SlotKind::PrivateMethod => (20, None),
    }
}

const fn slot_kind_has_payload(tag: u8) -> bool {
    matches!(tag, 3 | 9)
}

const fn slot_kind_from_tag(tag: u8, payload: Option<bool>) -> Option<SlotKind> {
    Some(match (tag, payload) {
        (0, None) => SlotKind::Var,
        (1, None) => SlotKind::FunctionDecl,
        (2, None) => SlotKind::Arguments,
        (3, Some(checked)) => SlotKind::Param { checked },
        (4, None) => SlotKind::Let,
        (5, None) => SlotKind::Const,
        (6, None) => SlotKind::Class,
        (7, None) => SlotKind::DerivedThis,
        (8, None) => SlotKind::FnSelfName,
        (9, Some(simple)) => SlotKind::CatchParam { simple },
        (10, None) => SlotKind::WithObject,
        (11, None) => SlotKind::PrivateName,
        (12, None) => SlotKind::PrivateBrand,
        (13, None) => SlotKind::SuperHome,
        (16, None) => SlotKind::ClassSelf,
        (17, None) => SlotKind::ModuleEnv,
        (18, None) => SlotKind::ImportMeta,
        (20, None) => SlotKind::PrivateMethod,
        (19, None) => SlotKind::Synthetic,
        _ => return None,
    })
}

const fn source_kind_tag(kind: SourceKind) -> u8 {
    match kind {
        SourceKind::JavaScript => 0,
        SourceKind::TypeScript => 1,
    }
}

const fn source_kind_from_tag(tag: u8) -> Option<SourceKind> {
    match tag {
        0 => Some(SourceKind::JavaScript),
        1 => Some(SourceKind::TypeScript),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FunctionCodeBuilder, Op, Operand};

    fn slot(name: &str, kind: SlotKind) -> SlotDescriptor {
        SlotDescriptor {
            name: name.into(),
            kind,
            exported: false,
        }
    }

    fn sample_scopes() -> Vec<ScopeDescriptor> {
        vec![
            ScopeDescriptor {
                kind: ScopeKind::Params,
                flags: ScopeFlags {
                    strict: false,
                    var_scope: true,
                    has_extension: true,
                },
                slots: vec![
                    slot("x", SlotKind::Param { checked: false }),
                    slot("arguments", SlotKind::Arguments),
                ],
            },
            ScopeDescriptor {
                kind: ScopeKind::Catch,
                flags: ScopeFlags {
                    strict: true,
                    ..ScopeFlags::default()
                },
                slots: vec![
                    slot("e", SlotKind::CatchParam { simple: false }),
                    slot("y", SlotKind::Param { checked: true }),
                    SlotDescriptor {
                        name: "z".into(),
                        kind: SlotKind::Const,
                        exported: true,
                    },
                ],
            },
            ScopeDescriptor {
                kind: ScopeKind::Module,
                flags: ScopeFlags::default(),
                slots: Vec::new(),
            },
        ]
    }

    fn sample_module() -> BytecodeModule {
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadUndefined, &[Operand::Register(0)]);
        code.push(Op::Return, &[Operand::Register(0)]);
        code.mapped_argument_bindings.push(MappedArgumentBinding {
            argument_index: 0,
            storage: ArgumentBindingStorage::Context { reg: 1, slot: 0 },
        });
        code.handlers = vec![ExceptionHandler {
            start: 0,
            end: 1,
            target: 1,
            exception: 0,
        }];
        BytecodeModule {
            module: "file:///entry.ts".to_string(),
            template_sites: vec![vec![
                TemplatePart::Escaped {
                    raw: vec![0x61],
                    cooked: vec![0x61, 0xd800, 0xfffd, 0xdc00],
                },
                TemplatePart::Invalid("\\u{}".encode_utf16().collect()),
            ]],
            source_kind: SourceKind::TypeScript,
            functions: vec![Function {
                id: 0,
                name: "<main>".into(),
                span: (0, 12),
                locals: 2,
                scratch: 1,
                param_count: 1,
                length: 1,
                scopes: sample_scopes().into(),
                is_strict: true,
                is_arrow: false,
                is_method: true,
                has_rest: false,
                is_async: true,
                is_generator: false,
                is_async_generator: false,
                is_module: true,
                is_derived_constructor: false,
                needs_arguments: true,
                arguments_object_kind: ArgumentsObjectKind::Mapped,
                module_url: "file:///entry.ts".into(),
                contains_direct_eval: true,
                primordial_iteration: false,
                ignores_this: false,
                asm_module: false,
                source_text_range: Some((0, 18)),
                lazy: None,
                preparse: None,
                code: code.finish(),
                spans: SpanTable::new(&[crate::SpanEntry {
                    pc: 0,
                    span: (0, 4),
                }]),
                number_hint_sites: vec![0, 1],
                class_hint_sites: vec![ClassHintSite {
                    pc: 1,
                    class_function_id: 0,
                }],
            }],
            function_source: Some("function main() {}".into()),
            constants: vec![
                Constant::String {
                    utf16: vec![0xD83D, 0xDE00].into(),
                },
                Constant::Number {
                    bits: f64::NAN.to_bits(),
                },
                Constant::FunctionId { index: 0 },
                Constant::BigInt {
                    decimal: "9007199254740993".to_string(),
                },
                Constant::RegExp {
                    pattern_utf16: vec![0x61, 0x2B],
                    flags: "gu".to_string(),
                },
                Constant::ArrayBoilerplate {
                    elements: vec![
                        BoilerplateElement::Number {
                            bits: 1.5f64.to_bits(),
                        },
                        BoilerplateElement::String { utf16: vec![0x61] },
                        BoilerplateElement::Boolean { value: true },
                        BoilerplateElement::Null,
                        BoilerplateElement::Undefined,
                        BoilerplateElement::Hole,
                    ],
                },
            ],
            module_resolutions: vec![ModuleRequests {
                referrer: "file:///entry.ts".to_string(),
                edges: vec![ModuleResolution {
                    specifier: "./other.ts".to_string(),
                    attr_type: Some("xml".to_string()),
                    target: "file:///other.ts".to_string(),
                    kind: ModuleRequestKind::Deferred,
                }],
            }],
            module_inits: vec![ModuleInit {
                url: "file:///entry.ts".to_string(),
                function_id: 0,
            }],
            lazy_environments: Vec::new(),
        }
    }

    #[test]
    fn a_module_survives_a_round_trip() {
        let module = sample_module();
        let bytes = encode_module(&module);
        let restored = decode_module(&bytes).expect("round trip");
        assert_eq!(
            crate::dump::to_json_pretty(restored.module()).unwrap(),
            crate::dump::to_json_pretty(&module).unwrap()
        );
    }

    #[test]
    fn rejects_ambiguous_module_request_owners() {
        let mut module = sample_module();
        module
            .module_resolutions
            .push(module.module_resolutions[0].clone());
        assert!(decode_module(&encode_module(&module)).is_err());
    }

    #[test]
    fn mixed_instruction_layouts_round_trip_with_logical_pcs_intact() {
        use Operand::{ConstIndex, Imm32, Register};
        let mut module = sample_module();
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadUndefined, &[Register(0)]);
        code.push(Op::AddImm, &[Register(1), Register(0), Imm32(i32::MIN)]);
        code.push(Op::NewArray, &[Register(2), ConstIndex(1), Register(1)]);
        code.push(
            Op::Call,
            &[Register(0), Register(1), ConstIndex(1), Register(2)],
        );
        code.push(
            Op::StoreProperty,
            &[Register(0), ConstIndex(0), Register(1), Register(2)],
        );
        code.push(Op::Return, &[Register(0)]);
        module.functions[0].code = code.finish();
        let restored = decode_module(&encode_module(&module)).expect("mixed physical layouts");
        let before = &module.functions[0].code;
        let after = &restored.module().functions[0].code;
        assert_eq!(before, after);
        assert_eq!(after[2].site_ordinal(), 1);
        for (source, decoded) in before.iter().zip(after.iter()) {
            assert_eq!(source.site_ordinal(), decoded.site_ordinal());
            assert_eq!(source.work_units(), decoded.work_units());
        }
        assert_eq!(
            crate::encoding::layout_wordcode_function(before).unwrap(),
            crate::encoding::layout_wordcode_function(after).unwrap()
        );
    }

    #[test]
    fn scope_descriptors_and_context_mapped_arguments_round_trip() {
        let module = sample_module();
        let restored = decode_module(&encode_module(&module)).expect("round trip");
        let original = &module.functions[0];
        let decoded = &restored.module().functions[0];
        assert_eq!(decoded.scopes, original.scopes);
        assert_eq!(decoded.scopes, crate::ScopeTable::from(sample_scopes()));
        assert_eq!(
            decoded.code.mapped_argument_bindings()[0].storage,
            ArgumentBindingStorage::Context { reg: 1, slot: 0 }
        );
        assert!(decoded.contains_direct_eval);
    }

    #[test]
    fn every_scope_and_slot_kind_tag_round_trips() {
        for tag in 0..=u8::MAX {
            if let Some(kind) = scope_kind_from_tag(tag) {
                assert_eq!(scope_kind_tag(kind), tag);
            }
            for payload in [None, Some(false), Some(true)] {
                if let Some(kind) = slot_kind_from_tag(tag, payload) {
                    assert_eq!(slot_kind_tag(kind), (tag, payload));
                    assert_eq!(slot_kind_has_payload(tag), payload.is_some());
                }
            }
        }
        assert_eq!(scope_kind_from_tag(15), None);
        assert_eq!(slot_kind_from_tag(3, None), None);
        assert_eq!(slot_kind_from_tag(0, Some(true)), None);
        assert_eq!(slot_kind_from_tag(20, None), Some(SlotKind::PrivateMethod));
        assert_eq!(slot_kind_from_tag(21, None), None);
    }

    #[test]
    fn embedded_source_and_positions_borrow_only_static_images() {
        let bytes: &'static [u8] = Box::leak(encode_module(&sample_module()).into_boxed_slice());
        let owned = decode_module(bytes).unwrap();
        let image = decode_build_artifact(bytes).unwrap();
        let snapshot = decode_startup_image_module(bytes, 0).unwrap();
        let module = owned.module();
        assert!(matches!(
            module.function_source,
            Some(std::borrow::Cow::Owned(_))
        ));
        for decoded in [image, snapshot] {
            let embedded = decoded.module();
            let source = embedded.function_source.as_deref().unwrap();
            assert!(bytes.as_ptr_range().contains(&source.as_ptr()));
            let spans = &embedded.functions[0].spans;
            assert!(bytes.as_ptr_range().contains(&spans.as_bytes().as_ptr()));
            assert_eq!(spans, &module.functions[0].spans);
            assert_eq!(spans.retained_bytes(), 0);
            assert_eq!(encode_module(embedded), bytes);
            assert!(embedded.retained_bytes() < module.retained_bytes());
        }
    }

    #[test]
    fn a_small_module_decodes_with_a_large_detached_source() {
        // A lazily compiled bundle encodes far fewer bytes than its source.
        let mut module = sample_module();
        let source = "x".repeat(4 * 1024 * 1024);
        module.function_source = Some(source.clone().into());
        let bytes = encode_module_bounded_detached(&module, usize::MAX).expect("encodes");
        assert!(bytes.len() < source.len() / 16);
        let restored = decode_module_with_source(&bytes, &source).expect("decodes");
        assert_eq!(
            restored.module().function_source.as_deref(),
            Some(source.as_str())
        );
    }

    #[test]
    fn lazy_records_and_environments_round_trip() {
        let mut module = sample_module();
        module.functions[0].lazy = Some(LazyFunction {
            range: (3, 17),
            form: LazyForm::Arrow {
                enclosing_async: true,
                enclosing_generator: false,
                new_target_allowed: true,
                in_field_initializer: false,
            },
            outer_strict: true,
            super_binding: crate::SuperBinding::Derived,
            self_binding: false,
            module_goal: true,
            typescript: false,
            jsx: true,
        });
        module.lazy_environments = vec![LazyEnvironment {
            module_url: "file:///entry.ts".to_string(),
            imports: vec![
                (
                    "a".into(),
                    ImportBinding::Named {
                        target: "file:///c.js".into(),
                        name: "b".into(),
                    },
                ),
                (
                    "ns".into(),
                    ImportBinding::Namespace {
                        target: "file:///c.js".into(),
                        deferred: true,
                    },
                ),
            ],
            script_lexicals: vec!["z".to_string()],
        }];
        for form in [
            LazyForm::Function,
            LazyForm::FunctionDeclaration,
            LazyForm::ObjectMethod(LazyMethodKind::Getter),
            LazyForm::ClassMethod(LazyMethodKind::Setter),
        ] {
            let mut variant = module.clone();
            if let Some(lazy) = &mut variant.functions[0].lazy {
                lazy.form = form;
            }
            let restored = decode_unverified_module(&encode_module(&variant)).expect("round trip");
            assert_eq!(restored.functions[0].lazy, variant.functions[0].lazy);
        }
        let restored = decode_unverified_module(&encode_module(&module)).expect("round trip");
        assert_eq!(restored.functions[0].lazy, module.functions[0].lazy);
        assert_eq!(restored.lazy_environments, module.lazy_environments);
        // A record's preparse tree survives with its nesting.
        let mut with_preparse = module.clone();
        let leaf = SkippedFunction {
            span: (40, 90),
            blank: (55, 89),
            escape: vec![1],
            escape_writes: vec![],
            escape_eval: false,
            contains_eval: true,
            children: Vec::new(),
        };
        with_preparse.functions[0].preparse = Some(Box::new(Preparse {
            names: vec!["inner".to_string(), "outer".to_string()],
            skipped: vec![SkippedFunction {
                span: (10, 120),
                blank: (20, 119),
                escape: vec![1],
                escape_writes: vec![1],
                escape_eval: true,
                contains_eval: true,
                children: vec![leaf],
            }],
        }));
        let encoded = encode_module(&with_preparse);
        let restored = decode_module(&encoded).unwrap().into_module();
        assert_eq!(
            restored.functions[0].preparse,
            with_preparse.functions[0].preparse
        );
    }

    #[test]
    fn an_encoding_is_byte_stable() {
        let module = sample_module();
        assert_eq!(encode_module(&module), encode_module(&module));
    }

    #[test]
    fn bounded_encoding_never_constructs_an_oversized_result() {
        let module = sample_module();
        let expected = encode_module(&module);
        assert_eq!(
            encode_module_bounded(&module, expected.len()).unwrap(),
            expected
        );
        assert_eq!(
            encode_module_bounded(&module, expected.len() - 1).unwrap_err(),
            ModuleEncodeError::SizeLimitExceeded
        );
        assert_eq!(
            encode_module_bounded(&module, 0).unwrap_err(),
            ModuleEncodeError::SizeLimitExceeded
        );
    }

    #[test]
    fn bytes_this_encoding_did_not_write_are_rejected() {
        assert_eq!(
            decode_module(b"").unwrap_err(),
            ModuleDecodeError::MalformedEncoding
        );
        assert_eq!(
            decode_module(b"not a module at all").unwrap_err(),
            ModuleDecodeError::MalformedEncoding
        );
        let mut bytes = encode_module(&sample_module());
        bytes[0] = b'X';
        assert_eq!(
            decode_module(&bytes).unwrap_err(),
            ModuleDecodeError::MalformedEncoding
        );
    }

    #[test]
    fn a_truncated_buffer_is_rejected_at_every_length() {
        let bytes = encode_module(&sample_module());
        for end in 0..bytes.len() {
            assert!(
                matches!(
                    decode_module(&bytes[..end]),
                    Err(ModuleDecodeError::MalformedEncoding)
                ),
                "prefix of {end} bytes decoded as a module"
            );
        }
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut bytes = encode_module(&sample_module());
        bytes.push(0);
        assert_eq!(
            decode_module(&bytes).unwrap_err(),
            ModuleDecodeError::MalformedEncoding
        );
    }

    #[test]
    fn a_corrupt_length_prefix_does_not_ask_for_a_huge_allocation() {
        let module = sample_module();
        let mut bytes = encode_module(&module);
        // The count following the magic and the module string is the template
        // site count; a hostile value must be rejected against the buffer.
        let at = MAGIC.len() + 4 + module.module.len() + 1;
        bytes[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            decode_module(&bytes).unwrap_err(),
            ModuleDecodeError::MalformedEncoding
        );
    }

    #[test]
    fn a_padded_sequence_cannot_amplify_into_a_large_allocation() {
        const PADDED_COUNT: u32 = 64 * 1024;

        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&0u32.to_le_bytes()); // Empty module name.
        bytes.push(source_kind_tag(SourceKind::JavaScript));
        bytes.extend_from_slice(&0u32.to_le_bytes()); // No template sites.
        bytes.extend_from_slice(&PADDED_COUNT.to_le_bytes());
        bytes.resize(bytes.len() + PADDED_COUNT as usize, 0);

        let decoded = std::panic::catch_unwind(|| decode_module(&bytes))
            .expect("decoder panicked while rejecting an amplified sequence");
        assert_eq!(decoded.unwrap_err(), ModuleDecodeError::MalformedEncoding);
    }

    #[test]
    fn structurally_invalid_module_is_a_typed_decode_error() {
        let mut module = sample_module();
        module.functions[0].id = 1;
        let bytes = encode_module(&module);
        assert!(matches!(
            decode_module(&bytes),
            Err(ModuleDecodeError::Verify(
                BytecodeVerifyError::FunctionId { .. }
            ))
        ));
    }

    #[test]
    fn single_byte_mutations_never_panic_or_escape_verification() {
        let encoded = encode_module(&sample_module());
        for index in 0..encoded.len() {
            let mut mutated = encoded.clone();
            mutated[index] ^= 0xa5;
            let decoded = std::panic::catch_unwind(|| decode_module(&mutated));
            let decoded =
                decoded.unwrap_or_else(|_| panic!("decoder panicked after mutating byte {index}"));
            // A decoded module may still reject a function when its proof is
            // asked for; once every proof is handed out, the whole module
            // must verify.
            if let Ok(module) = decoded
                && (0..module.module().functions.len())
                    .all(|function| module.function(function).is_ok())
            {
                crate::verify_module_at_base(module.module(), module.function_base())
                    .unwrap_or_else(|error| panic!("decoder admitted byte {index}: {error}"));
            }
        }
    }
}
