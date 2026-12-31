//! `couch!` proc macro — class intrinsic generator.
//!
//! See the crate-level docs and
//! [`docs/book/src/macros/design.md`](../../../docs/book/src/macros/design.md)
//! for the naming theme and the full surface. This module owns the
//! parsing + expansion for the `couch!` invocation only.
//!
//! # Contents
//! - [`expand`] — entry called from the proc-macro shim in
//!   [`crate::couch`](super) re-exported as `couch!`.
//! - [`CouchInput`] — parsed top-level fields.
//! - [`ConstructorSpecArgs`] — parsed `constructor = (length = N, call = path)`
//!   tuple.
//!
//! # Surface
//!
//! Minimum invocation:
//!
//! ```rust,ignore
//! couch! {
//!     name = "Proxy",
//!     feature = CORE,
//!     constructor = (length = 2, call = proxy_ctor_call),
//! }
//! ```
//!
//! Optional fields:
//!
//! - `constructor = (length = N, call = path
//!     [, callable_only = true]
//!     [, is_abstract = true]
//!     [, ordinary_receiver = true])` — `ordinary_receiver = true` makes
//!   `[[Construct]]` create an ordinary receiver from `new.target` for
//!   the body to fill in (primitive wrappers, `Date`, `Object`); every
//!   other constructor allocates its own result. `callable_only = true` drops the
//!   `[[Construct]]` slot so `new Foo(x)` throws via §10.1.10
//!   (Symbol / BigInt / Number / Boolean / String). `is_abstract`
//!   documents intent for things like `%TypedArray%`; the install
//!   path is unchanged.
//! - `statics = { "name" / length => path, ... }` — inline rows
//!   pinned as own data properties on the constructor
//!   (`Proxy.revocable`).
//! - `static_method_specs = [path::TO_SLICE, ...]` — references to
//!   pre-built `&[MethodSpec]` slices pinned as own data properties
//!   on the constructor. Used when the same slice is also consumed
//!   elsewhere (e.g. `Op::CallMethod` intrinsic dispatch fast path
//!   for `String.fromCharCode`).
//! - `static_constants = [("NAME", Kind(expr) [, attrs]), ...]` —
//!   numeric / boolean / nullish constants pinned as own data
//!   properties on the constructor (`Number.MAX_VALUE`,
//!   `Number.NaN`). `Kind` is one of `Undefined`, `Null`, `Boolean`,
//!   `Number`. Defaults to `Attr::read_only()` per §21.1.2.
//! - `prototype = { methods = { ... }, accessors = [...],
//!     method_specs = [...], parent = path }` — the prototype block.
//!   Inline `methods` rows generate a `&[MethodSpec]` slice;
//!   `method_specs` accepts pre-built slice paths (parallel to
//!   `static_method_specs`). The optional `parent = path` overrides
//!   the default `%Object.prototype%` link with whatever
//!   `path(global, heap) -> JsObject` returns — used by per-kind
//!   TypedArrays that chain to `%TypedArray%.prototype`.
//! - `no_prototype = true` — suppresses the constructor's own
//!   `.prototype` property for spec outliers such as `%Proxy%`.
//! - `prototype_constants = [("NAME", Kind(expr) [, attrs]), ...]` —
//!   mirrors `static_constants` but pins on the prototype. Used for
//!   `TypedArray.prototype.BYTES_PER_ELEMENT` per §23.2.6.1.
//! - `ctor_parent = path` — resolver fn for the constructor's
//!   `[[Prototype]]` override. `path(global, heap) -> Value`. Used
//!   by per-kind TypedArrays to inherit from `%TypedArray%`.
//! - `install_on = path` — resolver fn for the parent host object
//!   the constructor binds on. `path(global, heap) -> JsObject`.
//!   Without it, the constructor binds on `globalThis`. Used for
//!   nested ctors (e.g. `Temporal.Instant`, `Temporal.Duration`).
//!   Used for nested ctors (e.g. `Temporal.Instant`,
//!   `Temporal.Duration`) — see [crate::holt::HoltInput].
//! - `post_install = path` — escape hatch. When set, the generated
//!   install body calls `path(heap, global, ctor)?` after pinning
//!   the constructor on `globalThis`. Used for things that don't
//!   fit declarative rows: setting hidden internal slots on the
//!   prototype (e.g. `[[BooleanData]] = false`), legacy accessors
//!   that need captures bound to the ctor identity (`RegExp.input`
//!   / `$_` / `$1`..`$9`), identity-shared globals
//!   (`Number.parseInt === globalThis.parseInt`).
//! - `spec = MY_SPEC,` — override the derived `<NAME>_SPEC` ident.
//! - `intrinsic = MyIntrinsic,` — override the default `Intrinsic`
//!   ident.
//!
//! # Generated symbols
//!
//! - `pub static <NAME>_SPEC: ::otter_vm::__macro_support::ConstructorSpec` — the
//!   raw constructor spec (metadata + inline static methods +
//!   inline prototype methods).
//! - `pub struct <INTRINSIC>;` + `impl BuiltinIntrinsic for
//!   <INTRINSIC>` whose installer passes a static `BuiltinSpec` to the VM.
//!
//! # Invariants
//! - Engine types resolve through the one hidden macro-support contract.
//! - Rooting, allocation, descriptor order and publication belong to the VM.
//! - Parent resolvers, nested bindings and post-install hooks are typed
//!   function pointers. No generated code holds an address across allocation.
//!
//! # See also
//! - [`crate::holt`](super::holt) — namespace intrinsic generator
//!   sharing the [`super::holt::MethodEntry`] grammar.

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{format_ident, quote};
use std::collections::BTreeSet;
use syn::parse::{Parse, ParseStream};
use syn::{
    Ident, LitBool, LitInt, LitStr, Path, Result, Token, braced, bracketed, parenthesized,
    parse_macro_input,
};

use crate::holt::{AccessorEntry, ConstantEntry, MethodEntry};

/// Parsed `constructor = (length = N, call = path
/// [, is_abstract = true] [, callable_only = true] [, ordinary_receiver = true])`
/// tuple.
pub(crate) struct ConstructorSpecArgs {
    pub(crate) length: u8,
    pub(crate) call: Path,
    pub(crate) is_abstract: bool,
    /// A callable-only builtin has no `[[Construct]]` slot.
    pub(crate) callable_only: bool,
    /// `[[Construct]]` creates the receiver before entering the native body.
    pub(crate) ordinary_receiver: bool,
}

impl Parse for ConstructorSpecArgs {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let body;
        parenthesized!(body in input);
        let mut length: Option<u8> = None;
        let mut call: Option<Path> = None;
        let mut is_abstract = false;
        let mut callable_only = false;
        let mut ordinary_receiver = false;
        while !body.is_empty() {
            let key: Ident = body.parse()?;
            body.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "length" => {
                    let lit: LitInt = body.parse()?;
                    length = Some(lit.base10_parse()?);
                }
                "call" => {
                    call = Some(body.parse()?);
                }
                "is_abstract" => {
                    let lit: LitBool = body.parse()?;
                    is_abstract = lit.value;
                }
                "callable_only" => {
                    let lit: LitBool = body.parse()?;
                    callable_only = lit.value;
                }
                "ordinary_receiver" => {
                    let lit: LitBool = body.parse()?;
                    ordinary_receiver = lit.value;
                }
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "couch!: unknown constructor field `{other}` — expected \
                             `length`, `call`, `is_abstract`, `callable_only`, or \
                             `ordinary_receiver` \
                             (Rust reserves the bare `abstract` keyword)"
                        ),
                    ));
                }
            }
            if body.peek(Token![,]) {
                body.parse::<Token![,]>()?;
            }
        }
        Ok(Self {
            length: length.ok_or_else(|| {
                syn::Error::new(
                    Span::call_site(),
                    "couch!: constructor block missing `length = N`",
                )
            })?,
            call: call.ok_or_else(|| {
                syn::Error::new(
                    Span::call_site(),
                    "couch!: constructor block missing `call = path::to::fn`",
                )
            })?,
            is_abstract,
            callable_only,
            ordinary_receiver,
        })
    }
}

/// Parsed `prototype = { methods = { ... }, accessors = [...],
/// method_specs = [path, ...] }` block.
///
/// `methods` and `accessors` parse inline rows; `method_specs`
/// references pre-built `&[MethodSpec]` slices (used when a
/// `BuiltinIntrinsic` has many prototype methods declared through a
/// generator macro that emits one `pub static FOO: &[MethodSpec] =
/// &[...]` slice). The install body iterates each slice in order.
#[derive(Default)]
pub(crate) struct PrototypeBlock {
    pub(crate) methods: Vec<MethodEntry>,
    pub(crate) accessors: Vec<AccessorEntry>,
    pub(crate) method_specs: Vec<Path>,
    /// Optional `parent = path` override. When set, the install body
    /// resolves the prototype's `[[Prototype]]` via
    /// `path(global, heap)` instead of linking to `%Object.prototype%`.
    /// Used by TypedArray per-kind prototypes that chain to
    /// `%TypedArray%.prototype` per §23.2.6.
    pub(crate) parent: Option<Path>,
}

impl Parse for PrototypeBlock {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let body;
        braced!(body in input);
        let mut methods: Vec<MethodEntry> = Vec::new();
        let mut accessors: Vec<AccessorEntry> = Vec::new();
        let mut method_specs: Vec<Path> = Vec::new();
        let mut parent: Option<Path> = None;
        while !body.is_empty() {
            let key: Ident = body.parse()?;
            body.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "parent" => {
                    parent = Some(body.parse()?);
                }
                "methods" => {
                    let methods_body;
                    braced!(methods_body in body);
                    while !methods_body.is_empty() {
                        methods.push(methods_body.parse()?);
                        if methods_body.peek(Token![,]) {
                            methods_body.parse::<Token![,]>()?;
                        }
                    }
                }
                "accessors" => {
                    let accessors_body;
                    bracketed!(accessors_body in body);
                    while !accessors_body.is_empty() {
                        accessors.push(accessors_body.parse()?);
                        if accessors_body.peek(Token![,]) {
                            accessors_body.parse::<Token![,]>()?;
                        }
                    }
                }
                "method_specs" => {
                    let specs_body;
                    bracketed!(specs_body in body);
                    while !specs_body.is_empty() {
                        method_specs.push(specs_body.parse()?);
                        if specs_body.peek(Token![,]) {
                            specs_body.parse::<Token![,]>()?;
                        }
                    }
                }
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "couch! prototype: unknown field `{other}` — expected \
                             `methods`, `accessors`, `method_specs`, or `parent`"
                        ),
                    ));
                }
            }
            if body.peek(Token![,]) {
                body.parse::<Token![,]>()?;
            }
        }
        Ok(Self {
            methods,
            accessors,
            method_specs,
            parent,
        })
    }
}

/// Parsed body of a `couch!` invocation.
pub(crate) struct CouchInput {
    pub(crate) name: LitStr,
    pub(crate) feature: Ident,
    pub(crate) spec_ident: Ident,
    pub(crate) intrinsic_ident: Ident,
    pub(crate) constructor: ConstructorSpecArgs,
    pub(crate) statics: Vec<MethodEntry>,
    /// References to pre-built `&[MethodSpec]` slices pinned as own data
    /// properties on the constructor. Mirrors `prototype.method_specs`
    /// for cases where the static surface is declared via a separate
    /// generator macro (e.g. `STRING_STATIC_METHODS`).
    pub(crate) static_method_specs: Vec<Path>,
    /// Numeric / boolean / nullish constants pinned as own data
    /// properties on the constructor itself (e.g. `Number.MAX_VALUE`,
    /// `Math.PI` — though Math is a namespace, not a class). Shares
    /// the `holt!` constant grammar.
    pub(crate) static_constants: Vec<ConstantEntry>,
    pub(crate) prototype: PrototypeBlock,
    /// Mirrors [`Self::static_constants`] but pins the constants on
    /// the **prototype** instead of the constructor. Used for
    /// `TypedArray.prototype.BYTES_PER_ELEMENT` per §23.2.6.1.
    pub(crate) prototype_constants: Vec<ConstantEntry>,
    /// Suppress the constructor's own `.prototype` property. Most
    /// constructors have one; `%Proxy%` is the spec outlier.
    pub(crate) no_prototype: bool,
    /// Optional `ctor_parent = path` override. When set, the install
    /// body resolves the constructor's `[[Prototype]]` override via
    /// `path(global, heap) -> Value`. Used for concrete TypedArray
    /// constructors that inherit from `%TypedArray%` per §23.2.6.1.
    pub(crate) ctor_parent: Option<Path>,
    /// Optional `install_on = path` parent override. When set, the
    /// generated install body looks up the parent host object via
    /// `path(global, heap)` and binds the constructor there instead
    /// of on `globalThis`. Used for nested class ctors that live
    /// under a namespace object (e.g. `Temporal.Instant`,
    /// `Temporal.Duration`).
    pub(crate) install_on: Option<Path>,
    /// Optional `post_install = path` escape hatch. When set, the
    /// generated install body calls
    /// `path(heap, global, ctor)?` after pinning the constructor on
    /// `globalThis`. Used for things that don't fit the declarative
    /// rows (e.g. legacy `RegExp` static accessors that need captures
    /// to bind the constructor identity).
    pub(crate) post_install: Option<Path>,
    /// Optional `string_tag = "Intl.Locale"` — installs
    /// `prototype[@@toStringTag]` (non-enumerable, configurable) at
    /// construction time through
    /// [`BuiltinIntrinsic::install_well_knowns`], avoiding a
    /// post-bootstrap fixup pass.
    pub(crate) string_tag: Option<LitStr>,
    /// Optional `js_glue = <expr>` — a `&'static str` of JS source
    /// attached to the class declaration, surfaced as
    /// [`BuiltinIntrinsic::JS_GLUE`] for host installers to evaluate
    /// right after the native install (the `js_class` `js = "…"`
    /// co-located glue channel).
    pub(crate) js_glue: Option<syn::Expr>,
}

impl Parse for CouchInput {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let mut name: Option<LitStr> = None;
        let mut feature: Option<Ident> = None;
        let mut spec_override: Option<Ident> = None;
        let mut intrinsic_override: Option<Ident> = None;
        let mut constructor: Option<ConstructorSpecArgs> = None;
        let mut statics: Vec<MethodEntry> = Vec::new();
        let mut static_method_specs: Vec<Path> = Vec::new();
        let mut static_constants: Vec<ConstantEntry> = Vec::new();
        let mut prototype_constants: Vec<ConstantEntry> = Vec::new();
        let mut prototype: PrototypeBlock = PrototypeBlock::default();
        let mut no_prototype = false;
        let mut ctor_parent: Option<Path> = None;
        let mut install_on: Option<Path> = None;
        let mut post_install: Option<Path> = None;
        let mut string_tag: Option<LitStr> = None;
        let mut js_glue: Option<syn::Expr> = None;

        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "name" => name = Some(input.parse()?),
                "feature" => feature = Some(input.parse()?),
                "spec" => spec_override = Some(input.parse()?),
                "intrinsic" => intrinsic_override = Some(input.parse()?),
                "constructor" => constructor = Some(input.parse()?),
                "statics" => {
                    let body;
                    braced!(body in input);
                    while !body.is_empty() {
                        statics.push(body.parse()?);
                        if body.peek(Token![,]) {
                            body.parse::<Token![,]>()?;
                        }
                    }
                }
                "static_method_specs" => {
                    let body;
                    bracketed!(body in input);
                    while !body.is_empty() {
                        static_method_specs.push(body.parse()?);
                        if body.peek(Token![,]) {
                            body.parse::<Token![,]>()?;
                        }
                    }
                }
                "static_constants" => {
                    let body;
                    bracketed!(body in input);
                    while !body.is_empty() {
                        static_constants.push(body.parse()?);
                        if body.peek(Token![,]) {
                            body.parse::<Token![,]>()?;
                        }
                    }
                }
                "prototype_constants" => {
                    let body;
                    bracketed!(body in input);
                    while !body.is_empty() {
                        prototype_constants.push(body.parse()?);
                        if body.peek(Token![,]) {
                            body.parse::<Token![,]>()?;
                        }
                    }
                }
                "prototype" => {
                    prototype = input.parse()?;
                }
                "no_prototype" => {
                    let lit: LitBool = input.parse()?;
                    no_prototype = lit.value;
                }
                "ctor_parent" => {
                    ctor_parent = Some(input.parse()?);
                }
                "install_on" => {
                    install_on = Some(input.parse()?);
                }
                "post_install" => {
                    post_install = Some(input.parse()?);
                }
                "string_tag" => {
                    string_tag = Some(input.parse()?);
                }
                "js_glue" => {
                    js_glue = Some(input.parse()?);
                }
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unknown `couch!` field `{other}` — expected `name`, `feature`, \
                             `spec`, `intrinsic`, `constructor`, `statics`, `static_method_specs`, \
                             `static_constants`, `prototype`, `no_prototype`, `ctor_parent`, \
                             `install_on`, `post_install`, `string_tag`, or `js_glue`"
                        ),
                    ));
                }
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }

        let name = name.ok_or_else(|| {
            syn::Error::new(Span::call_site(), "couch!: missing `name = \"...\"`")
        })?;
        let feature = feature.ok_or_else(|| {
            syn::Error::new(
                Span::call_site(),
                "couch!: missing `feature = <BootstrapFeatures variant>` (e.g. `feature = CORE`)",
            )
        })?;
        let constructor = constructor.ok_or_else(|| {
            syn::Error::new(
                Span::call_site(),
                "couch!: missing `constructor = (length = N, call = path::to::fn)`",
            )
        })?;

        let spec_ident = spec_override.unwrap_or_else(|| {
            let upper = name.value().to_ascii_uppercase();
            let sanitized: String = upper
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            format_ident!("{}_SPEC", sanitized, span = name.span())
        });
        let intrinsic_ident =
            intrinsic_override.unwrap_or_else(|| Ident::new("Intrinsic", Span::call_site()));

        Ok(Self {
            name,
            feature,
            spec_ident,
            intrinsic_ident,
            constructor,
            statics,
            static_method_specs,
            static_constants,
            prototype_constants,
            no_prototype,
            prototype,
            ctor_parent,
            install_on,
            post_install,
            string_tag,
            js_glue,
        })
    }
}

pub(crate) fn expand(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as CouchInput);
    let CouchInput {
        name,
        feature,
        spec_ident,
        intrinsic_ident,
        constructor,
        statics,
        static_method_specs,
        static_constants,
        prototype_constants,
        no_prototype,
        prototype,
        ctor_parent,
        install_on,
        post_install,
        string_tag,
        js_glue,
    } = input;

    let mut seen = BTreeSet::new();
    for m in &statics {
        if !seen.insert(m.js_name.value()) {
            return syn::Error::new_spanned(
                &m.js_name,
                format!("couch!: duplicate static name `{}`", m.js_name.value()),
            )
            .to_compile_error()
            .into();
        }
    }
    let mut seen_proto_m = BTreeSet::new();
    for m in &prototype.methods {
        if !seen_proto_m.insert(m.js_name.value()) {
            return syn::Error::new_spanned(
                &m.js_name,
                format!("couch!: duplicate prototype method `{}`", m.js_name.value()),
            )
            .to_compile_error()
            .into();
        }
    }
    let mut seen_proto_a = BTreeSet::new();
    for a in &prototype.accessors {
        if !seen_proto_a.insert(a.js_name.value()) {
            return syn::Error::new_spanned(
                &a.js_name,
                format!(
                    "couch!: duplicate prototype accessor `{}`",
                    a.js_name.value()
                ),
            )
            .to_compile_error()
            .into();
        }
    }

    let statics_ident = format_ident!("__OTTER_{}_STATICS", spec_ident);
    let static_constants_ident = format_ident!("__OTTER_{}_STATIC_CONSTANTS", spec_ident);
    let prototype_constants_ident = format_ident!("__OTTER_{}_PROTOTYPE_CONSTANTS", spec_ident);
    let prototype_methods_ident = format_ident!("__OTTER_{}_PROTOTYPE_METHODS", spec_ident);
    let prototype_accessors_ident = format_ident!("__OTTER_{}_PROTOTYPE_ACCESSORS", spec_ident);
    let static_entries = statics.iter().map(|m| {
        let js_name = &m.js_name;
        let length = m.length;
        let call = m.native_call();
        let attrs_path = crate::holt::attrs_factory_path(m.attrs.as_ref(), "builtin_function");
        quote! {
            ::otter_vm::__macro_support::MethodSpec {
                name: #js_name,
                length: #length,
                attrs: #attrs_path,
                call: #call,
            }
        }
    });
    let prototype_method_entries = prototype.methods.iter().map(|m| {
        let js_name = &m.js_name;
        let length = m.length;
        let call = m.native_call();
        let attrs_path = crate::holt::attrs_factory_path(m.attrs.as_ref(), "builtin_function");
        quote! {
            ::otter_vm::__macro_support::MethodSpec {
                name: #js_name,
                length: #length,
                attrs: #attrs_path,
                call: #call,
            }
        }
    });
    let prototype_constant_entries = prototype_constants.iter().map(|c| {
        let js_name = &c.js_name;
        let attrs_path = crate::holt::attrs_factory_path(c.attrs.as_ref(), "read_only");
        let value_tokens = match (c.kind.to_string().as_str(), c.value.as_ref()) {
            ("Undefined", None) => quote! { ::otter_vm::__macro_support::ConstValue::Undefined },
            ("Null", None) => quote! { ::otter_vm::__macro_support::ConstValue::Null },
            ("Boolean", Some(expr)) => {
                quote! { ::otter_vm::__macro_support::ConstValue::Boolean(#expr) }
            }
            ("Number", Some(expr)) => {
                quote! { ::otter_vm::__macro_support::ConstValue::Number(#expr) }
            }
            ("Undefined" | "Null", Some(_)) => {
                return syn::Error::new_spanned(
                    &c.kind,
                    format!(
                        "couch!: `{}` prototype constant takes no value — drop the `(expr)` suffix",
                        c.kind
                    ),
                )
                .to_compile_error();
            }
            ("Boolean" | "Number", None) => {
                return syn::Error::new_spanned(
                    &c.kind,
                    format!(
                        "couch!: `{}` prototype constant requires a `(expr)` value",
                        c.kind
                    ),
                )
                .to_compile_error();
            }
            (other, _) => {
                return syn::Error::new_spanned(
                    &c.kind,
                    format!(
                        "couch!: unknown prototype constant kind `{other}` — expected one of \
                         `Undefined`, `Null`, `Boolean`, `Number`"
                    ),
                )
                .to_compile_error();
            }
        };
        quote! {
            ::otter_vm::__macro_support::ConstSpec {
                name: #js_name,
                value: #value_tokens,
                attrs: #attrs_path,
            }
        }
    });

    let static_constant_entries = static_constants.iter().map(|c| {
        let js_name = &c.js_name;
        let attrs_path = crate::holt::attrs_factory_path(c.attrs.as_ref(), "read_only");
        let value_tokens = match (c.kind.to_string().as_str(), c.value.as_ref()) {
            ("Undefined", None) => quote! { ::otter_vm::__macro_support::ConstValue::Undefined },
            ("Null", None) => quote! { ::otter_vm::__macro_support::ConstValue::Null },
            ("Boolean", Some(expr)) => {
                quote! { ::otter_vm::__macro_support::ConstValue::Boolean(#expr) }
            }
            ("Number", Some(expr)) => {
                quote! { ::otter_vm::__macro_support::ConstValue::Number(#expr) }
            }
            ("Undefined" | "Null", Some(_)) => {
                return syn::Error::new_spanned(
                    &c.kind,
                    format!(
                        "couch!: `{}` static constant takes no value — drop the `(expr)` suffix",
                        c.kind
                    ),
                )
                .to_compile_error();
            }
            ("Boolean" | "Number", None) => {
                return syn::Error::new_spanned(
                    &c.kind,
                    format!(
                        "couch!: `{}` static constant requires a `(expr)` value",
                        c.kind
                    ),
                )
                .to_compile_error();
            }
            (other, _) => {
                return syn::Error::new_spanned(
                    &c.kind,
                    format!(
                        "couch!: unknown static constant kind `{other}` — expected one of \
                         `Undefined`, `Null`, `Boolean`, `Number`"
                    ),
                )
                .to_compile_error();
            }
        };
        quote! {
            ::otter_vm::__macro_support::ConstSpec {
                name: #js_name,
                value: #value_tokens,
                attrs: #attrs_path,
            }
        }
    });

    let prototype_accessor_entries = prototype.accessors.iter().map(|a| {
        let js_name = &a.js_name;
        let get_tokens = match &a.get {
            Some(path) => quote! {
                ::core::option::Option::Some(::otter_vm::__macro_support::NativeCall::Static(#path))
            },
            None => quote! { ::core::option::Option::None },
        };
        let set_tokens = match &a.set {
            Some(path) => quote! {
                ::core::option::Option::Some(::otter_vm::__macro_support::NativeCall::Static(#path))
            },
            None => quote! { ::core::option::Option::None },
        };
        let attrs_path = crate::holt::attrs_factory_path(a.attrs.as_ref(), "builtin_function");
        quote! {
            ::otter_vm::__macro_support::AccessorSpec {
                name: #js_name,
                get_name: ::core::concat!("get ", #js_name),
                set_name: ::core::concat!("set ", #js_name),
                get: #get_tokens,
                set: #set_tokens,
                attrs: #attrs_path,
            }
        }
    });

    let ctor_length = constructor.length;
    let ctor_call = &constructor.call;
    let feature_path =
        quote! { ::otter_vm::__macro_support::bootstrap::BootstrapFeatures::#feature };
    let js_glue_const = match &js_glue {
        Some(expr) => quote! {
            const JS_GLUE: ::core::option::Option<&'static str> =
                ::core::option::Option::Some(#expr);
        },
        None => quote!(),
    };
    // Abstract ctors still wire their `call` field (for diagnostics
    // + name resolution), but the macro emits the same install
    // path; the user's call body is expected to throw a TypeError.
    // The flag mostly documents intent today; future expansions may
    // synthesise a default throw stub when `abstract = true` and no
    // `call` is supplied.
    let _ = constructor.is_abstract;
    // Callable-only ctors lose their [[Construct]] slot, so `new
    // BigInt(x)` throws via §10.1.10 instead of via the body.
    let kind = if constructor.callable_only {
        quote! { Callable }
    } else if constructor.ordinary_receiver {
        quote! { OrdinaryReceiver }
    } else {
        quote! { Constructor }
    };
    let optional = |path: &Option<Path>| match path {
        Some(path) => quote! { ::core::option::Option::Some(#path) },
        None => quote! { ::core::option::Option::None },
    };
    let prototype_parent = optional(&prototype.parent);
    let constructor_parent = optional(&ctor_parent);
    let host = optional(&install_on);
    let post = optional(&post_install);
    let prototype_method_specs = &prototype.method_specs;
    let has_prototype = !no_prototype;

    // `string_tag = "..."` — install `prototype[@@toStringTag]` at
    // construction time (no post-bootstrap fixup). Resolves the
    // constructor off the same host as `install`, reads its prototype,
    // and pins the tag as a non-enumerable, configurable data property.
    let install_well_knowns_fn = match &string_tag {
        Some(tag) => {
            let host_expr = match &install_on {
                Some(path) => quote! { #path(global, heap) },
                None => quote! { global },
            };
            quote! {
                fn install_well_knowns(
                    heap: &mut ::otter_vm::__macro_support::GcHeap,
                    global: ::otter_vm::__macro_support::JsObject,
                    well_known: &::otter_vm::__macro_support::symbol::WellKnownSymbols,
                ) -> ::core::result::Result<(), ::otter_vm::__macro_support::JsSurfaceError> {
                    let host = #host_expr;
                    ::otter_vm::__macro_support::ObjectBuilder::tag_prototype(
                        heap, host, #name, well_known, #tag,
                    )
                }
            }
        }
        None => quote! {},
    };

    quote! {
        #[allow(non_upper_case_globals)]
        static #statics_ident: &[::otter_vm::__macro_support::MethodSpec] = &[
            #(#static_entries),*
        ];

        #[allow(non_upper_case_globals)]
        static #static_constants_ident: &[::otter_vm::__macro_support::ConstSpec] = &[
            #(#static_constant_entries),*
        ];

        #[allow(non_upper_case_globals)]
        static #prototype_constants_ident: &[::otter_vm::__macro_support::ConstSpec] = &[
            #(#prototype_constant_entries),*
        ];

        #[allow(non_upper_case_globals)]
        static #prototype_methods_ident: &[::otter_vm::__macro_support::MethodSpec] = &[
            #(#prototype_method_entries),*
        ];

        #[allow(non_upper_case_globals)]
        static #prototype_accessors_ident: &[::otter_vm::__macro_support::AccessorSpec] = &[
            #(#prototype_accessor_entries),*
        ];

        #[doc = "Generated constructor spec (see `couch!`)."]
        #[allow(non_upper_case_globals)]
        pub static #spec_ident: ::otter_vm::__macro_support::ConstructorSpec = ::otter_vm::__macro_support::ConstructorSpec {
            name: #name,
            length: #ctor_length,
            call: ::otter_vm::__macro_support::NativeCall::Static(#ctor_call),
            static_methods: #statics_ident,
            prototype_methods: #prototype_methods_ident,
            attrs: ::otter_vm::__macro_support::Attr::global_binding(),
        };

        #[doc = "Generated `BuiltinIntrinsic` adapter (see `couch!`)."]
        pub struct #intrinsic_ident;

        impl ::otter_vm::__macro_support::intrinsic_install::BuiltinIntrinsic for #intrinsic_ident {
            const NAME: &'static str = #name;
            const FEATURE: ::otter_vm::__macro_support::bootstrap::BootstrapFeatures = #feature_path;
            #js_glue_const

            fn install(
                heap: &mut ::otter_vm::__macro_support::GcHeap,
                global: ::otter_vm::__macro_support::JsObject,
            ) -> ::core::result::Result<(), ::otter_vm::__macro_support::JsSurfaceError> {
                static BUILTIN: ::otter_vm::__macro_support::BuiltinSpec = ::otter_vm::__macro_support::BuiltinSpec {
                    constructor: &#spec_ident,
                    kind: ::otter_vm::__macro_support::ConstructorKind::#kind,
                    static_methods: &[#(#static_method_specs),*],
                    static_constants: #static_constants_ident,
                    prototype_methods: &[#(#prototype_method_specs),*],
                    prototype_accessors: #prototype_accessors_ident,
                    prototype_constants: #prototype_constants_ident,
                    has_prototype: #has_prototype,
                    prototype_parent: #prototype_parent,
                    constructor_parent: #constructor_parent,
                    install_on: #host,
                    post_install: #post,
                };
                BUILTIN.install(heap, global)
            }

            #install_well_knowns_fn
        }
    }
    .into()
}
