//! Attribute and derive macros for the public `xlfn` API.
//!
//! The macros generate the Excel ABI entry points, registration metadata, and
//! add-in lifecycle exports consumed by `xlfn`. They intentionally keep raw
//! pointer handling at the generated FFI boundary; user functions receive the
//! safe values and contexts exposed by `xlfn`.
//!
//! # Stability and Supported API Policy
//!
//! `xlfn-macros` is an implementation crate for the `xlfn` framework. The only
//! supported public API for add-in authors is the `xlfn` facade crate.
//! Direct use of `xlfn-macros` does not carry semantic versioning stability
//! guarantees.

#![forbid(unsafe_code)]

use proc_macro::TokenStream;
use quote::{quote, quote_spanned};
#[cfg(test)]
use syn::ItemFn;
use syn::ext::IdentExt;
use syn::{DeriveInput, parse_macro_input};
mod codegen;
mod function;
mod input_derive;

use function::UdfFunction;
mod model;
mod options;
mod support;
mod validation;

use options::{ParsedAddinOptions, parse_addin_options};
use support::{extract_gating_attributes, resolve_crate_path};
use validation::validate_addin_metadata;

/// Registers a Rust function as an Excel UDF.
///
/// # Arguments
///
/// Ordinary arguments use XLOPER12 and their strict conversion traits, including
/// type aliases. `#[excel_arg(native)]` explicitly selects Excel coercion for
/// a standard scalar spelling. For aliases, specify `native = f64`, `i32`,
/// `bool`, `XlString`, or `XlStr`; the compiler checks the resolved Rust type.
/// `NumericMatrixRef` and `#[excel_arg(reference)]` retain specialized ABIs.
///
/// | Argument option | Meaning |
/// | --- | --- |
/// | `name = "..."`, `description = "..."` | Registration metadata |
/// | `strict` | Explicit ordinary conversion (the default) |
/// | `native` / `native = f64` | Opt into native scalar coercion |
/// | `default = expression` | Default an omitted argument |
/// | `blank = error/convert/default` | Blank-cell policy |
/// | `missing = error/convert/default` | Omitted-argument policy |
/// | `reference` | Worksheet-reference input in macro-sheet mode |
///
/// Explicit presence policies require XLOPER12 and cannot combine with native
/// coercion. Blank cells keep ordinary conversion unless `blank = default`.
/// Explicit `missing` overrides the policy inferred from `default`.
///
/// # Execution mode and contexts
///
/// An `async fn` selects async execution. `thread_safe` and `macro_sheet`
/// select synchronous execution for functions without injected contexts.
/// Standard context names as the first by-value parameter select injection.
/// Renamed imports and generic aliases can opt in with
/// `#[excel_context(main_thread)]`, `thread_safe`, `macro_sheet`, or `async`;
/// an unmarked alias is reported as a context declared as a worksheet argument.
/// A context spelling must carry its add-in type, optionally after a lifetime.
/// Execution flags cannot combine with injected contexts or async functions.
/// Unbounded lifetime parameters are supported, for example to return a
/// `HandleAlias<'call, T>` tied to one of several borrowed inputs. The original
/// Rust signature retains these relationships; the generated ABI wrapper
/// infers the lifetimes of its call-scoped conversions. Type/const parameters,
/// lifetime bounds, and where clauses are not supported.
///
/// # Return values
///
/// Ordinary matrices use XLOPER12 and preserve individual Excel errors.
/// `NumericArrayOutput` opts into FP12; `return_abi = fp12` also supports
/// aliases. FP12 failures yield `#NUM!`; details remain in diagnostics.
/// `return_abi = xloper12` explicitly selects ordinary returns.
/// Automatic FP12 detection recognizes unqualified names and paths through
/// the configured `xlfn` crate. When another spelling, such as a type alias,
/// resolves to `NumericArrayOutput`, compilation fails until `return_abi`
/// selects `fp12` or `xloper12`, so an alias never silently takes the slower
/// XLOPER12 copy.
/// Async results always use Excel's asynchronous completion API.
///
/// # Function policies
///
/// | Option | Meaning |
/// | --- | --- |
/// | `name`, `id`, `category`, `description`, `help_topic` | String metadata |
/// | `return_abi = fp12/xloper12` | Explicit synchronous return ABI |
/// | `input_semantics = strict` | Require strict ordinary inputs |
/// | `handle_reuse = inputs/never` | Reuse converted inputs or create a revision |
/// | `thread_safe`, `macro_sheet` | Execution without an injected context |
/// | `volatile`, `hidden` | Registration flags |
/// | `crate = path` | Facade path override |
///
/// Policy values accept identifiers or equivalent string literals. Handle
/// producers default to `inputs`; `never` creates a fresh revision per call.
/// Handle policies require synchronous handle returns and forbid volatility.
/// Excel disconnects old bindings through RTD while active leases remain live.
#[proc_macro_attribute]
pub fn excel_function(attributes: TokenStream, item: TokenStream) -> TokenStream {
    let function = parse_macro_input!(item as UdfFunction);
    match expand_excel_function(attributes.into(), function) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.into_compile_error().into(),
    }
}

/// Defines the one Add-in for an XLL crate and emits its lifecycle exports.
///
/// Place this attribute on `impl Addin for MyAddin` at the crate root. The
/// macro supplies `LifecycleState = ()`, `Error = XllError`, `Layers = ()`,
/// and `AsyncExecutor = NoAsyncExecutor` when omitted. RTD defaults to an empty
/// dynamic catalog with unit subscriptions. Declaring `RtdSubscription` alone
/// selects a dynamic catalog for that owner; static catalogs also declare
/// `RtdSources`. Feature selection happens in xlfn, so configured RTD and async
/// associated types must not carry consumer-side `cfg` attributes.
///
/// This impl attribute is the supported implementation contract. Bare hand-written
/// implementations and attributes on structs are not supported: the macro must
/// supply associated types using the facade's unified Cargo features.
#[proc_macro_attribute]
pub fn excel_addin(attributes: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as syn::Item);
    let result = match item {
        syn::Item::Struct(item) => Err(syn::Error::new_spanned(
            item,
            "apply #[excel_addin] to impl Addin, not the struct; the macro supplies feature-dependent associated types",
        )),
        syn::Item::Impl(item) => expand_excel_addin_impl(attributes.into(), item),
        item => Err(syn::Error::new_spanned(
            item,
            "expected an `impl Addin for MyAddin` block",
        )),
    };
    match result {
        Ok(tokens) => tokens.into(),
        Err(error) => error.into_compile_error().into(),
    }
}

/// Implements the handle marker and return conversion together.
///
/// Always derive this contract; implementing the marker alone does not provide
/// the generated `ExcelReturn` conversion needed by handle-producing UDFs.
#[proc_macro_derive(ExcelHandleObject, attributes(excel_handle))]
pub fn derive_excel_handle_object(item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as DeriveInput);
    match expand_excel_handle_object(input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.into_compile_error().into(),
    }
}

/// Derives string input and output conversion for a fieldless enum.
///
/// Use `#[excel_enum(ascii_case_insensitive)]` on the enum to accept ASCII
/// spelling variations, and `#[excel_enum(name = "...")]` on a variant to
/// override its worksheet text. Unknown inputs preserve the argument name,
/// received text, and accepted choices in bounded diagnostic detail.
#[proc_macro_derive(ExcelEnum, attributes(excel_enum))]
pub fn derive_excel_enum(item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as DeriveInput);
    match expand_excel_enum(input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.into_compile_error().into(),
    }
}

/// Derives canonical semantic identity by delegating to each field's
/// `ExcelInputIdentity` implementation in declaration order. Enum variants
/// include a declaration-order tag. Container fields retain their standard
/// shape/presence framing and floating-point fields retain their Rust bits.
/// Use `#[excel_input(crate = "path::to::xlfn")]` when accessed through a facade.
#[proc_macro_derive(ExcelInputIdentity, attributes(excel_input))]
pub fn derive_excel_input_identity(item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as DeriveInput);
    input_derive::identity(input)
        .unwrap_or_else(|error| error.into_compile_error())
        .into()
}

/// Derives eager handle-input preparation through `FromExcel` and
/// `ExcelInputIdentity`. Conversion and validation happen before lookup;
/// materialization simply returns the retained converted value.
/// Accepts the same `#[excel_input(crate = "...")]` override as `ExcelInputIdentity`.
#[proc_macro_derive(ExcelPrepare, attributes(excel_input))]
pub fn derive_excel_prepare(item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as DeriveInput);
    input_derive::prepare(input)
        .unwrap_or_else(|error| error.into_compile_error())
        .into()
}

fn expand_excel_enum(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    codegen::expand_excel_enum(input)
}

fn expand_excel_handle_object(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    codegen::expand_excel_handle_object(input)
}

fn expand_excel_function(
    attributes: proc_macro2::TokenStream,
    function: UdfFunction,
) -> syn::Result<proc_macro2::TokenStream> {
    let parsed = model::parse_udf(attributes, function)?;
    let spec = model::analyze(parsed)?;
    let plan = model::lower(spec);
    Ok(codegen::emit_excel_function(&plan))
}

fn expand_excel_addin_impl(
    attributes: proc_macro2::TokenStream,
    mut implementation: syn::ItemImpl,
) -> syn::Result<proc_macro2::TokenStream> {
    implementation.modifiers.require_empty()?;
    let Some((path, _)) = &implementation.trait_ else {
        return Err(syn::Error::new_spanned(
            &implementation,
            "expected an `impl Addin for MyAddin` block",
        ));
    };
    if path
        .segments
        .last()
        .is_none_or(|segment| segment.ident.unraw() != "Addin")
    {
        return Err(syn::Error::new_spanned(
            path,
            "expected an `Addin` implementation",
        ));
    }
    if !implementation.generics.params.is_empty() || implementation.generics.where_clause.is_some()
    {
        return Err(syn::Error::new_spanned(
            &implementation.generics,
            "Add-in implementations cannot be generic",
        ));
    }
    let syn::Type::Path(self_type) = implementation.self_ty.as_ref() else {
        return Err(syn::Error::new_spanned(
            &implementation.self_ty,
            "the add-in type must be a simple type name declared at the crate root",
        ));
    };
    let Some(ident) = self_type
        .path
        .get_ident()
        .filter(|_| self_type.qself.is_none())
    else {
        return Err(syn::Error::new_spanned(
            self_type,
            "the add-in type must be a simple type name declared at the crate root",
        ));
    };
    let ident = ident.clone();
    let mut subscription = None;
    let mut sources = None;
    let mut executor = None;
    let mut ordinary_items = Vec::with_capacity(implementation.items.len());
    for item in implementation.items {
        if let syn::ImplItem::Type(associated) = &item {
            let assoc_name = associated.ident.unraw().to_string();
            if matches!(assoc_name.as_str(), "LifecycleState" | "Error" | "Layers")
                && associated.attrs.iter().any(|attribute| {
                    attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr")
                })
            {
                return Err(syn::Error::new_spanned(
                    associated,
                    "add-in associated types cannot be conditionally compiled",
                ));
            }
            let slot = match assoc_name.as_str() {
                "RtdSubscription" => Some(&mut subscription),
                "RtdSources" => Some(&mut sources),
                "AsyncExecutor" => Some(&mut executor),
                _ => None,
            };
            if let Some(slot) = slot {
                associated.modifiers.require_empty()?;
                if !associated.generics.params.is_empty()
                    || associated.generics.where_clause.is_some()
                {
                    return Err(syn::Error::new_spanned(
                        associated,
                        "framework associated types cannot be generic",
                    ));
                }
                if slot.is_some() {
                    return Err(syn::Error::new_spanned(
                        associated,
                        "duplicate framework associated type",
                    ));
                }
                if associated.attrs.iter().any(|attribute| {
                    attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr")
                }) {
                    return Err(syn::Error::new_spanned(
                        associated,
                        "RTD and async associated types are gated by the framework; remove their cfg attributes",
                    ));
                }
                *slot = Some(associated.ty.clone());
                continue;
            }
        }
        ordinary_items.push(item);
    }
    let options = parse_addin_options(attributes)?;
    let krate = resolve_crate_path(options.krate.as_ref());
    let rtd_types: syn::ImplItem = match (subscription, sources) {
        (None, None) => syn::parse_quote! {
            #krate::__private::v1::__xlfn_addin_rtd_types!(@default);
        },
        (Some(subscription), None) => syn::parse_quote! {
            #krate::__private::v1::__xlfn_addin_rtd_types!(
                @configured subscription: #subscription,
                sources: #krate::rtd::DynamicRtdSources<Self::RtdSubscription>
            );
        },
        (Some(subscription), Some(sources)) => syn::parse_quote! {
            #krate::__private::v1::__xlfn_addin_rtd_types!(
                @configured subscription: #subscription, sources: #sources
            );
        },
        _ => {
            return Err(syn::Error::new_spanned(
                &implementation.self_ty,
                "`RtdSources` requires an explicit `RtdSubscription`",
            ));
        }
    };
    ordinary_items.push(rtd_types);
    let executor_type: syn::ImplItem = match executor {
        None => syn::parse_quote! {
            #krate::__private::v1::__xlfn_addin_async_type!(@default);
        },
        Some(executor) => syn::parse_quote! {
            #krate::__private::v1::__xlfn_addin_async_type!(@configured #executor);
        },
    };
    ordinary_items.push(executor_type);
    for (name, default) in [
        ("LifecycleState", quote!(())),
        ("Error", quote!(#krate::XllError)),
        ("Layers", quote!(())),
    ] {
        if !ordinary_items
            .iter()
            .any(|item| matches!(item, syn::ImplItem::Type(associated) if associated.ident.unraw() == name))
        {
            let name = syn::Ident::new(name, proc_macro2::Span::call_site());
            ordinary_items.push(syn::parse_quote!(type #name = #default;));
        }
    }
    implementation.items = ordinary_items;

    emit_addin_exports(&implementation, &ident, options, &krate)
}

fn emit_addin_exports(
    implementation: &syn::ItemImpl,
    ident: &syn::Ident,
    options: ParsedAddinOptions,
    krate: &syn::Path,
) -> syn::Result<proc_macro2::TokenStream> {
    let gating = extract_gating_attributes(&implementation.attrs)?;
    let display_name = options.name.unwrap_or_else(|| ident.unraw().to_string());
    let id = options
        .id
        .unwrap_or_else(|| ident.unraw().to_string().to_ascii_lowercase());
    let category = options.category.unwrap_or_else(|| display_name.clone());
    let runtime_constructor = if options.physical_unload {
        quote!(#krate::__private::v1::MacroRuntime::new_with_physical_unload())
    } else {
        quote!(#krate::__private::v1::MacroRuntime::new())
    };
    let unload_policy = if options.physical_unload {
        quote!(#krate::__private::v1::PhysicalUnload)
    } else {
        quote!(#krate::__private::v1::LogicalUnload)
    };
    // The metadata options are on the attribute invocation.
    let metadata = validate_addin_metadata(&display_name, &id, &category, &quote!(excel_addin))?;
    let (name_length, name_units) = metadata.name();
    let generated = proc_macro2::Span::mixed_site();
    let open_body = quote_spanned! {generated=>
        #krate::__private::v1::export_status_boundary(0, || {
            // SAFETY: Excel invokes this lifecycle entrypoint with callback authority.
            unsafe {
                #krate::__private::v1::open_generated_addin::<#ident>(
                    &crate::__XLFN_RUNTIME,
                    #id,
                    #category,
                    ::core::env!("CARGO_PKG_VERSION"),
                    #krate::__private::v1::BUILD_TARGET,
                    xlAutoOpen as *const (),
                )
            }
        })
    };
    let close_body = quote_spanned! {generated=>
        #krate::__private::v1::export_status_boundary(0, || {
            // SAFETY: Excel invokes this lifecycle entrypoint with callback authority.
            unsafe {
                #krate::__private::v1::auto_close_generated_addin::<#ident>(&crate::__XLFN_RUNTIME)
            }
        })
    };
    let remove_body = quote_spanned! {generated=>
        #krate::__private::v1::export_status_boundary(0, || {
            // SAFETY: Excel invokes this lifecycle entrypoint with callback authority.
            unsafe {
                #krate::__private::v1::auto_remove_generated_addin::<#ident>(&crate::__XLFN_RUNTIME)
            }
        })
    };
    let free_param = syn::Ident::new("__pointer", generated);
    let free_body = quote_spanned! {generated=>
        #krate::__private::v1::export_void_boundary(|| {
            // SAFETY: Excel passes the live return pointer produced by this XLL.
            unsafe { #krate::__private::v1::free_generated_return(#free_param) };
        });
    };
    let info_param = syn::Ident::new("__action", generated);
    let info_body = quote_spanned! {generated=>
        #krate::__private::v1::export_metadata_boundary(|| {
            // SAFETY: Excel supplies `__action` as a live XLOPER12 for this ABI call.
            unsafe {
                #krate::__private::v1::addin_manager_info(
                    &crate::__XLFN_METADATA,
                    #info_param,
                )
            }
        })
    };
    Ok(quote! {
        #implementation

        #(#gating)*
        impl #krate::__private::v1::ExcelAddinDefinition for #ident {}

        #(#gating)*
        #[doc(hidden)]
        static __XLFN_RUNTIME: #krate::__private::v1::MacroRuntime<
            #ident,
            #unload_policy,
        > = #runtime_constructor;

        #(#gating)*
        #[doc(hidden)]
        static __XLFN_METADATA: #krate::__private::v1::AddinMetadata =
            #krate::__private::v1::AddinMetadata::new(&[#name_length, #(#name_units),*]);

        #(#gating)*
        #[used]
        #[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,.xllexp"))]
        #[cfg_attr(not(target_os = "macos"), unsafe(link_section = ".xllexp"))]
        static __XLFN_FRAMEWORK_EXPORTS: [::core::primitive::u8; b"xlAutoOpen\0xlAutoClose\0xlAutoRemove\0xlAutoFree12\0xlAddInManagerInfo12\0".len()] =
            *b"xlAutoOpen\0xlAutoClose\0xlAutoRemove\0xlAutoFree12\0xlAddInManagerInfo12\0";

        #(#gating)*
        #krate::__private::v1::__xlfn_async_exports!(&crate::__XLFN_RUNTIME);

        #(#gating)*
        #krate::__private::v1::__xlfn_calculation_exports!(&crate::__XLFN_RUNTIME);

        #(#gating)*
        #krate::__private::v1::__xlfn_excel_rtd_exports!(&crate::__XLFN_RUNTIME);

        /// Initializes the add-in from Excel's lifecycle entrypoint.
        ///
        /// # Safety
        /// Excel must invoke this on its lifecycle thread while lifecycle
        /// callbacks are permitted; do not call it to renew UDF callback authority.
        #(#gating)*
        #[doc(hidden)]
        #[deny(unsafe_op_in_unsafe_fn)]
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn xlAutoOpen() -> ::core::primitive::i32 {
            #open_body
        }

        /// Deactivates the add-in from Excel's lifecycle entrypoint.
        ///
        /// # Safety
        /// Excel must invoke this on its lifecycle thread while lifecycle
        /// callbacks are permitted; do not call it to renew UDF callback authority.
        #(#gating)*
        #[doc(hidden)]
        #[deny(unsafe_op_in_unsafe_fn)]
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn xlAutoClose() -> ::core::primitive::i32 {
            #close_body
        }

        /// Removes the add-in from Excel's lifecycle entrypoint.
        ///
        /// # Safety
        /// Excel must invoke this on its lifecycle thread while lifecycle
        /// callbacks are permitted; do not call it to renew UDF callback authority.
        #(#gating)*
        #[doc(hidden)]
        #[deny(unsafe_op_in_unsafe_fn)]
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn xlAutoRemove() -> ::core::primitive::i32 {
            #remove_body
        }

        /// Releases one return pointer supplied back by Excel.
        ///
        /// # Safety
        /// The pointer must be the live value returned by this XLL and used once.
        #(#gating)*
        #[doc(hidden)]
        #[deny(unsafe_op_in_unsafe_fn)]
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn xlAutoFree12(
            #free_param: *mut #krate::__private::v1::XLOPER12,
        ) {
            #free_body
        }

        /// Supplies Add-in metadata to Excel's Add-in Manager.
        ///
        /// # Safety
        /// `action` must be a live XLOPER12 supplied by Excel.
        #(#gating)*
        #[doc(hidden)]
        #[deny(unsafe_op_in_unsafe_fn)]
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn xlAddInManagerInfo12(
            #info_param: *mut #krate::__private::v1::XLOPER12,
        ) -> *mut #krate::__private::v1::XLOPER12 {
            #info_body
        }

    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use quote::{ToTokens, quote};

    fn function(source: proc_macro2::TokenStream) -> UdfFunction {
        syn::parse2(source).unwrap()
    }

    #[test]
    fn raw_identifiers_use_unescaped_excel_metadata() {
        let parsed = model::parse_udf(
            quote!(),
            function(quote!(
                fn r#type(r#match: f64) -> f64 {
                    r#match
                }
            )),
        )
        .unwrap();
        let spec = model::analyze(parsed).unwrap();
        assert_eq!(spec.metadata.id.as_str(), "type");
        assert_eq!(spec.metadata.excel_name, "type");
        assert_eq!(spec.arguments[0].excel_name, "match");

        let parsed = model::parse_udf(
            quote!(name = "TYPE.VALUE"),
            function(quote!(
                fn r#type(#[excel_arg(name = "r#match")] r#match: f64) -> f64 {
                    r#match
                }
            )),
        )
        .unwrap();
        let spec = model::analyze(parsed).unwrap();
        assert_eq!(spec.metadata.excel_name, "TYPE.VALUE");
        assert_eq!(spec.arguments[0].excel_name, "r#match");
    }

    fn assert_outer_abi_boundary(item: &ItemFn, expected: &str) {
        assert!(
            item.sig.abi.is_some(),
            "fixture must inspect an actual extern function"
        );
        let [syn::Stmt::Expr(syn::Expr::Call(call), _)] = item.block.stmts.as_slice() else {
            panic!("an exported body must consist only of its outer panic boundary");
        };
        let syn::Expr::Path(path) = call.func.as_ref() else {
            panic!("exported boundary must be called directly");
        };
        assert_eq!(path.path.segments.last().unwrap().ident, expected);
        assert!(matches!(call.args.last(), Some(syn::Expr::Closure(_))));
    }

    fn assert_sync_udf_single_boundary(item: &ItemFn, expected_sync_fn: &str) {
        assert!(
            item.sig.abi.is_some(),
            "fixture must inspect an actual extern function"
        );
        let [
            syn::Stmt::Local(_),
            syn::Stmt::Expr(syn::Expr::Unsafe(unsafe_block), None),
        ] = item.block.stmts.as_slice()
        else {
            panic!(
                "sync UDF export must prepare its callback and call the single sync boundary directly"
            );
        };
        let [syn::Stmt::Expr(syn::Expr::Call(call), None)] = unsafe_block.block.stmts.as_slice()
        else {
            panic!("sync UDF unsafe block must call the single sync boundary directly");
        };
        let syn::Expr::Path(path) = call.func.as_ref() else {
            panic!("sync boundary must be called directly");
        };
        assert_eq!(path.path.segments.last().unwrap().ident, expected_sync_fn);
    }

    #[test]
    fn generated_udf_and_lifecycle_exports_wrap_the_complete_body() {
        for (source, expected) in [
            (
                quote!(
                    fn value() -> f64 {
                        1.0
                    }
                ),
                "sync_udf_with_mode",
            ),
            (
                quote!(
                    fn value() -> NumericArrayOutput {
                        unreachable!()
                    }
                ),
                "sync_udf_fp12_with_mode",
            ),
        ] {
            let expanded = expand_excel_function(quote!(), function(source)).unwrap();
            let file: syn::File = syn::parse2(expanded).unwrap();
            let exported: Vec<_> = file
                .items
                .iter()
                .filter_map(|item| {
                    if let syn::Item::Fn(function) = item
                        && function.sig.abi.is_some()
                    {
                        Some(function)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(exported.len(), 1);
            assert_sync_udf_single_boundary(exported[0], expected);
        }

        let expanded = expand_excel_function(
            quote!(),
            function(quote!(
                async fn value() -> f64 {
                    1.0
                }
            )),
        )
        .unwrap();
        let file: syn::File = syn::parse2(expanded).unwrap();
        let exported: Vec<_> = file
            .items
            .iter()
            .filter_map(|item| {
                if let syn::Item::Fn(function) = item
                    && function.sig.abi.is_some()
                {
                    Some(function)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(exported.len(), 1);
        assert_outer_abi_boundary(exported[0], "export_void_boundary");

        let expanded = expand_excel_addin_impl(
            quote!(),
            syn::parse_quote!(
                impl Addin for TestAddin {}
            ),
        )
        .unwrap();
        let file: syn::File = syn::parse2(expanded).unwrap();
        let mut exports = 0;
        for item in &file.items {
            if let syn::Item::Fn(function) = item
                && function.sig.abi.is_some()
            {
                let expected = match function.sig.ident.to_string().as_str() {
                    "xlAutoOpen" | "xlAutoClose" | "xlAutoRemove" => "export_status_boundary",
                    "xlAutoFree12" => "export_void_boundary",
                    "xlAddInManagerInfo12" => "export_metadata_boundary",
                    name => panic!("unexpected generated lifecycle export {name}"),
                };
                assert!(
                    matches!(function.sig.safety, syn::Safety::Unsafe(_)),
                    "Excel exports must require the host entrypoint contract"
                );
                assert_outer_abi_boundary(function, expected);
                exports += 1;
            }
        }
        assert_eq!(exports, 5);
    }

    #[test]
    fn plain_return_and_volatile_option_expand() {
        let expanded = expand_excel_function(
            quote!(name = "TEST.ONE", thread_safe, volatile),
            function(quote!(
                fn one(value: f64) -> f64 {
                    value
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("FunctionRegistration :: new"));
        assert!(expanded.contains("sync_udf"));
        assert!(expanded.contains("prepare_argument"));
        assert!(expanded.contains("assert_thread_safe_return"));
        assert!(expanded.contains("assert_volatile_return"));
    }

    #[test]
    fn numeric_return_abi_is_selected_only_from_recognizable_numeric_array_types() {
        use xlfn_common::ReturnAbi;
        for (ty, abi) in [
            (quote!(Matrix<f64>), ReturnAbi::Value12),
            (quote!(Matrix<(f64)>), ReturnAbi::Value12),
            (quote!(Row<f64>), ReturnAbi::Value12),
            (quote!(Column<f64>), ReturnAbi::Value12),
            (
                quote!(xlfn::value::Matrix<::core::primitive::f64>),
                ReturnAbi::Value12,
            ),
            (quote!(xlfn::prelude::Row<f64>), ReturnAbi::Value12),
            (quote!(NumericArrayOutput), ReturnAbi::NumericArray12),
            (
                quote!(xlfn::output::NumericArrayOutput),
                ReturnAbi::NumericArray12,
            ),
            // A proc macro cannot tell whether an imported module is xlfn's
            // output module or an unrelated user module with this spelling.
            (quote!(output::NumericArrayOutput), ReturnAbi::Value12),
            (
                quote!(error::XllResult<NumericArrayOutput>),
                ReturnAbi::Value12,
            ),
            (quote!(XllResult<Matrix<f64>>), ReturnAbi::Value12),
            (
                quote!(UdfResult<NumericArrayOutput>),
                ReturnAbi::NumericArray12,
            ),
            (
                quote!(xlfn::prelude::UdfResult<xlfn::output::NumericArrayOutput>),
                ReturnAbi::NumericArray12,
            ),
            (quote!(UdfResult<Matrix<f64>>), ReturnAbi::Value12),
            (quote!(xlfn::error::XllResult<Row<f64>>), ReturnAbi::Value12),
            (quote!(Result<Column<f64>, CustomError>), ReturnAbi::Value12),
            (
                quote!(std::result::Result<Matrix<f64>, CustomError>),
                ReturnAbi::Value12,
            ),
            (quote!(f64), ReturnAbi::Value12),
            (quote!(bool), ReturnAbi::Value12),
            (quote!(i32), ReturnAbi::Value12),
            (quote!(String), ReturnAbi::Value12),
            (quote!(&str), ReturnAbi::Value12),
            (quote!(Matrix<i32>), ReturnAbi::Value12),
            (quote!(Matrix<FloatAlias>), ReturnAbi::Value12),
            (quote!(Matrix<custom::f64>), ReturnAbi::Value12),
            (quote!(ExcelArrayOutput), ReturnAbi::Value12),
            (quote!(NumericAlias), ReturnAbi::Value12),
            (quote!(custom::Matrix<f64>), ReturnAbi::Value12),
            (quote!(<Owner as Trait>::Matrix<f64>), ReturnAbi::Value12),
        ] {
            let parsed = model::parse_udf(
                quote!(),
                function(quote!(fn typed() -> #ty { unreachable!() })),
            )
            .unwrap();
            let analyzed = model::analyze(parsed).unwrap();
            assert_eq!(analyzed.return_abi, abi, "{ty}");
            assert_eq!(model::lower(analyzed).return_abi, abi, "{ty}");
        }
    }

    #[test]
    fn numeric_wrapper_and_registration_choose_the_same_return_abi() {
        let expanded = expand_excel_function(
            quote!(thread_safe, return_abi = "fp12"),
            function(quote!(
                fn prices(spot: f64, strikes: NumericMatrixRef<'_>) -> XllResult<Matrix<f64>> {
                    unreachable!()
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("sync_udf_fp12"));
        assert!(expanded.contains("NumericReturn :: invoke"));
        assert!(!expanded.contains("export_numeric_boundary"));
        assert!(expanded.contains("-> * mut :: xlfn :: __private :: v1 :: FP12"));
        assert!(expanded.contains("ReturnAbi :: NumericArray12"));

        let explicit_value = expand_excel_function(
            quote!(thread_safe, return_abi = "xloper12"),
            function(quote!(
                fn prices() -> Matrix<f64> {
                    unreachable!()
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(explicit_value.contains("ReturnAbi :: Value12"));
        assert!(explicit_value.contains("ExcelReturn :: invoke"));
        assert!(explicit_value.contains("sync_udf_with_mode"));
        assert!(!explicit_value.contains("export_value_boundary"));
        assert!(!explicit_value.contains("sync_udf_fp12"));

        let explicit_alias = expand_excel_function(
            quote!(return_abi = "fp12"),
            function(quote!(
                fn prices() -> NumericAlias {
                    unreachable!()
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(explicit_alias.contains("NumericReturn :: invoke"));
    }

    #[test]
    fn renamed_framework_paths_keep_numeric_result_selection() {
        let expanded = expand_excel_function(
            quote!(crate = "framework", thread_safe),
            function(quote!(
                fn prices() -> framework::XllResult<framework::value::Matrix<f64>> {
                    unreachable!()
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("framework :: __private :: v1 :: sync_udf"));
        assert!(expanded.contains("ReturnAbi :: Value12"));
    }

    #[test]
    fn async_numeric_result_uses_async_completion_and_rejects_fp12_override() {
        let expanded = expand_excel_function(
            quote!(),
            function(quote!(
                async fn prices() -> Matrix<f64> {
                    unreachable!()
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("ReturnAbi :: Value12"));
        assert!(expanded.contains("async_udf"));
        assert!(!expanded.contains("sync_udf_fp12"));
        for (options, expected) in [
            (
                quote!(return_abi = "fp12"),
                "only supported for synchronous",
            ),
            (
                quote!(return_abi = "native"),
                "must be \"xloper12\" or \"fp12\"",
            ),
            (
                quote!(return_abi = "fp12", return_abi = "xloper12"),
                "duplicate `return_abi`",
            ),
        ] {
            let error = expand_excel_function(
                options,
                function(quote!(
                    async fn prices() -> Matrix<f64> {
                        unreachable!()
                    }
                )),
            )
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn native_argument_abi_is_selected_from_standard_type_spellings() {
        use xlfn_common::ArgumentAbi;
        for (ty, abi) in [
            (quote!(f64), ArgumentAbi::Float64),
            (quote!(::core::primitive::f64), ArgumentAbi::Float64),
            (quote!(bool), ArgumentAbi::Boolean16),
            (quote!(std::primitive::bool), ArgumentAbi::Boolean16),
            (quote!(i32), ArgumentAbi::Integer32),
            (quote!(XlString), ArgumentAbi::CountedUtf16),
            (quote!(::xlfn::text::XlString), ArgumentAbi::CountedUtf16),
            (quote!(xlfn::prelude::XlString), ArgumentAbi::CountedUtf16),
            (quote!(&XlStr), ArgumentAbi::CountedUtf16),
            (quote!(&xlfn::text::XlStr), ArgumentAbi::CountedUtf16),
            (quote!(i64), ArgumentAbi::Value12),
            (quote!(NumericAlias), ArgumentAbi::Value12),
            (quote!(custom::XlString), ArgumentAbi::Value12),
            (quote!(custom::f64), ArgumentAbi::Value12),
            (quote!(Option<f64>), ArgumentAbi::Value12),
            (quote!(OptionalExcelValue<f64>), ArgumentAbi::Value12),
            (quote!(Matrix<f64>), ArgumentAbi::Value12),
            (quote!(MatrixRef<'_, f64>), ArgumentAbi::Value12),
            (quote!(ExcelError), ArgumentAbi::Value12),
            (quote!(ExcelSerialDate), ArgumentAbi::Value12),
        ] {
            let ordinary = model::analyze(
                model::parse_udf(
                    quote!(),
                    function(quote!(fn typed(value: #ty) -> f64 { 0.0 })),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(ordinary.arguments[0].abi(), ArgumentAbi::Value12);
            let opt_in = (abi != ArgumentAbi::Value12).then(|| quote!(#[excel_arg(native)]));
            let parsed = model::parse_udf(
                quote!(),
                function(quote!(fn typed(#opt_in value: #ty) -> f64 { 0.0 })),
            )
            .unwrap();
            let analyzed = model::analyze(parsed).unwrap();
            assert_eq!(analyzed.arguments[0].abi(), abi, "{ty}");
            let lowered = model::lower(analyzed);
            assert_eq!(lowered.arguments[0].abi(), abi, "{ty}");
        }
    }

    #[test]
    fn async_native_borrowed_strings_are_rejected_for_inference_and_aliases() {
        for (argument, expected) in [
            (
                quote!(#[excel_arg(native)] value: &XlStr),
                "&XlStr borrows the current Excel call and is only supported by synchronous functions; use XlString for async arguments",
            ),
            (
                quote!(#[excel_arg(native)] value: &xlfn::text::XlStr),
                "&XlStr borrows the current Excel call and is only supported by synchronous functions; use XlString for async arguments",
            ),
            (
                quote!(#[excel_arg(native = XlStr)] value: TextAlias),
                "native XlStr requires a synchronous function",
            ),
            (
                quote!(#[excel_arg(native = xl_str)] value: TextAlias),
                "native XlStr requires a synchronous function",
            ),
        ] {
            let error = expand_excel_function(
                quote!(),
                function(quote!(async fn text_length(#argument) -> usize { 0 })),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn function_lifetimes_are_retained_in_rust_and_inferred_in_the_wrapper() {
        let expanded = expand_excel_function(
            quote!(),
            function(quote!(
                fn select<'call, 'other>(
                    context: MainThreadContext<'call, State>,
                    selected: Handle<'call, Dataset>,
                    other: Handle<'other, Dataset>,
                ) -> XllResult<HandleAlias<'call, Dataset>> {
                    Ok(selected.alias())
                }
            )),
        )
        .unwrap();
        let mut file: syn::File = syn::parse2(expanded).unwrap();
        let original = file.items.remove(0).to_token_stream().to_string();
        assert!(original.contains("fn select < 'call , 'other >"));
        assert!(original.contains("Handle < 'call , Dataset >"));
        assert!(original.contains("Handle < 'other , Dataset >"));
        let generated = file.to_token_stream().to_string();
        assert!(!generated.contains("'call"), "{generated}");
        assert!(!generated.contains("'other"), "{generated}");
        assert!(generated.contains("MainThreadContext < '_ , State >"));
        assert!(generated.contains("HandleAlias < '_ , Dataset >"));
    }

    #[test]
    fn functions_still_reject_type_const_and_bounded_lifetime_parameters() {
        for item in [
            quote!(
                fn generic<T>(value: T) -> f64 {
                    0.0
                }
            ),
            quote!(
                fn generic<const N: usize>(value: f64) -> f64 {
                    value
                }
            ),
        ] {
            let error = expand_excel_function(quote!(), function(item)).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Excel functions cannot have type or const parameters"
            );
        }
        for item in [
            quote!(
                fn bounded<'call: 'static>(value: &'call str) -> f64 {
                    0.0
                }
            ),
            quote!(
                fn bounded<'call, 'other: 'call>(value: &'call str) -> f64 {
                    0.0
                }
            ),
            quote!(
                fn bounded<'call>(value: &'call str) -> f64
                where
                    'call: 'static,
                {
                    0.0
                }
            ),
        ] {
            let error = expand_excel_function(quote!(), function(item)).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Excel function lifetime parameters cannot have bounds or a where clause"
            );
        }
    }

    #[test]
    fn strict_and_all_explicit_presence_policies_select_value12() {
        for options in [
            quote!(strict),
            quote!(default = 1.0),
            quote!(blank = error),
            quote!(missing = error),
            quote!(blank = convert),
            quote!(missing = "convert"),
            quote!(strict, blank = error),
        ] {
            let parsed = model::parse_udf(
                quote!(),
                function(quote!(
                    fn typed(#[excel_arg(#options)] value: f64) -> f64 {
                        value
                    }
                )),
            )
            .unwrap();
            let analyzed = model::analyze(parsed).unwrap();
            assert_eq!(
                analyzed.arguments[0].abi(),
                xlfn_common::ArgumentAbi::Value12
            );
        }
    }

    #[test]
    fn registration_metadata_does_not_disable_native_abi() {
        let parsed = model::parse_udf(
            quote!(),
            function(quote!(
                fn typed(
                    #[excel_arg(native, name = "input", description = "value")] value: f64,
                ) -> f64 {
                    value
                }
            )),
        )
        .unwrap();
        let analyzed = model::analyze(parsed).unwrap();
        assert_eq!(
            analyzed.arguments[0].abi(),
            xlfn_common::ArgumentAbi::Float64
        );
    }

    #[test]
    fn native_abi_drives_ffi_types_and_both_execution_conversions() {
        for asynchronous in [false, true] {
            let qualifier = asynchronous.then(|| quote!(async));
            let borrowed = (!asynchronous).then(|| quote!(#[excel_arg(native)] borrowed: &XlStr,));
            let expanded = expand_excel_function(
                quote!(),
                function(quote!(
                    #qualifier fn typed(
                        #[excel_arg(native)] number: f64,
                        #[excel_arg(native)] enabled: bool,
                        #[excel_arg(native)] count: i32,
                        #[excel_arg(native)] text: XlString,
                        #[excel_arg(strict)] strict_number: f64,
                        #borrowed
                    ) -> f64 { number }
                )),
            )
            .unwrap();
            let file: syn::File = syn::parse2(expanded.clone()).unwrap();
            let wrapper = file
                .items
                .iter()
                .find_map(|item| match item {
                    syn::Item::Fn(function) if function.sig.abi.is_some() => Some(function),
                    _ => None,
                })
                .unwrap();
            let types = wrapper
                .sig
                .inputs
                .iter()
                .map(|argument| match argument {
                    syn::FnArg::Typed(argument) => quote!(#argument).to_string(),
                    _ => panic!("generated free function"),
                })
                .collect::<Vec<_>>();
            assert_eq!(types[0], "__raw_0 : :: core :: primitive :: f64");
            assert_eq!(types[1], "__raw_1 : :: core :: primitive :: i16");
            assert_eq!(types[2], "__raw_2 : :: core :: primitive :: i32");
            assert_eq!(types[3], "__raw_3 : * const :: core :: primitive :: u16");
            assert_eq!(
                types[4],
                "__raw_4 : * mut :: xlfn :: __private :: v1 :: XLOPER12"
            );
            assert_eq!(types.len(), 6);
            if asynchronous {
                assert_eq!(
                    types[5],
                    "__async_handle : * mut :: xlfn :: __private :: v1 :: XLOPER12"
                );
            } else {
                assert_eq!(types[5], "__raw_5 : * const :: core :: primitive :: u16");
            }
            let expanded = expanded.to_string();
            for variant in [
                "Float64",
                "Boolean16",
                "Integer32",
                "CountedUtf16",
                "Value12",
            ] {
                assert!(expanded.contains(&format!("ArgumentAbi :: {variant}")));
            }
            assert_eq!(
                expanded.matches("ArgumentAbi :: CountedUtf16").count(),
                if asynchronous { 1 } else { 2 },
            );
            if !asynchronous {
                assert!(expanded.contains("prepare_native_xl_str ("));
            }
            for suffix in ["f64", "bool", "i32", "xl_string"] {
                let prefix = if asynchronous { "" } else { "prepare_" };
                assert!(expanded.contains(&format!("{prefix}native_{suffix}")));
            }
        }
    }

    #[test]
    fn strict_rejects_special_abis_and_duplicates() {
        for (options, ty) in [
            (quote!(strict), quote!(NumericMatrixRef<'_>)),
            (quote!(strict, reference), quote!(ExcelReference<'_>)),
            (quote!(strict, strict), quote!(f64)),
            (quote!(coerce), quote!(f64)),
            (quote!(abi = "B"), quote!(f64)),
        ] {
            assert!(
                expand_excel_function(
                    quote!(macro_sheet),
                    function(quote!(
                        fn typed(#[excel_arg(#options)] value: #ty) -> f64 { 0.0 }
                    ))
                )
                .is_err()
            );
        }
        let error = expand_excel_function(
            quote!(),
            function(quote!(
                async fn typed(value: &XlStr) -> f64 {
                    0.0
                }
            )),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("only supported by synchronous functions")
        );
    }

    #[test]
    fn numeric_matrix_registers_and_receives_fp12() {
        let expanded = expand_excel_function(
            quote!(name = "TEST.NUMERIC.MATRIX", thread_safe),
            function(quote!(
                fn numeric_matrix(values: xlfn::value::NumericMatrixRef<'_>, factor: f64) -> f64 {
                    values.iter().copied().sum::<f64>() * factor
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("ArgumentAbi :: NumericArray12"));
        assert!(expanded.contains("* const :: xlfn :: __private :: v1 :: FP12"));
        assert!(expanded.contains("prepare_numeric_matrix"));
        assert!(expanded.contains("prepare_argument"));
    }

    #[test]
    fn numeric_matrix_rejects_async_and_presence_policies() {
        for source in [
            quote!(
                async fn numeric_matrix(values: NumericMatrixRef<'_>) -> f64 {
                    0.0
                }
            ),
            quote!(
                fn numeric_matrix(#[excel_arg(blank = error)] values: NumericMatrixRef<'_>) -> f64 {
                    0.0
                }
            ),
            quote!(
                fn numeric_matrix(values: &NumericMatrixRef<'_>) -> f64 {
                    0.0
                }
            ),
        ] {
            assert!(expand_excel_function(quote!(), function(source)).is_err());
        }
    }

    #[test]
    fn scoped_argument_types_reject_invalid_shapes_and_static_lifetimes() {
        for (ty, asynchronous, expected) in [
            (
                quote!(NumericMatrixRef<'static>),
                false,
                "NumericMatrixRef cannot use the 'static lifetime",
            ),
            (
                quote!(NumericMatrixRef<f64>),
                false,
                "NumericMatrixRef accepts only its call lifetime",
            ),
            (
                quote!(NumericMatrixRef<'_, f64>),
                false,
                "NumericMatrixRef accepts only its call lifetime",
            ),
            (
                quote!(<Owner as Trait>::NumericMatrixRef<'_>),
                false,
                "NumericMatrixRef cannot use qualified associated type paths",
            ),
            (
                quote!(&HandleLease<'_, Dataset>),
                true,
                "HandleLease must be passed by value",
            ),
            (
                quote!(*const HandleLease<'_, Dataset>),
                true,
                "HandleLease must be passed by value",
            ),
            (
                quote!(HandleLease<'static, Dataset>),
                true,
                "HandleLease cannot use the 'static lifetime",
            ),
            (
                quote!(<Owner as Trait>::HandleLease<'_, Dataset>),
                true,
                "HandleLease cannot use qualified associated type paths",
            ),
            (
                quote!(MainThreadContext<'static, State>),
                false,
                "injected contexts cannot use the 'static lifetime",
            ),
            (
                quote!(AsyncContext<'static, State>),
                true,
                "injected contexts cannot use the 'static lifetime",
            ),
        ] {
            let asynchronous = asynchronous.then(|| quote!(async));
            let error = expand_excel_function(
                quote!(),
                function(quote!(#asynchronous fn value(input: #ty) -> f64 { 1.0 })),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn grouped_scoped_arguments_keep_their_special_conversion() {
        for (ty, asynchronous, expected) in [
            (
                quote!(NumericMatrixRef<'_>),
                false,
                "ArgumentAbi :: NumericArray12",
            ),
            (
                quote!(NumericMatrixRef),
                false,
                "ArgumentAbi :: NumericArray12",
            ),
            (
                quote!(HandleLease<'_, Dataset>),
                true,
                "PendingHandleLease < Dataset >",
            ),
        ] {
            let ty = proc_macro2::Group::new(proc_macro2::Delimiter::None, ty);
            let asynchronous = asynchronous.then(|| quote!(async));
            let expanded = expand_excel_function(
                quote!(),
                function(quote!(#asynchronous fn value(input: #ty) -> f64 { 1.0 })),
            )
            .unwrap()
            .to_string();
            assert!(expanded.contains(expected), "{expanded}");
        }
    }

    #[test]
    fn registration_and_argument_policies_expand_into_the_existing_descriptor() {
        let expanded = expand_excel_function(
            quote!(
                name = "TEST.METADATA",
                help_topic = "https://example.test/help",
                hidden
            ),
            function(quote!(
                fn metadata(
                    #[excel_arg(
                        name = "Factor",
                        description = "Parameter size",
                        default = 1_000_000.0,
                        blank = "default",
                        missing = "default"
                    )]
                    factor: f64,
                ) -> f64 {
                    factor
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("https://example.test/help"));
        assert!(expanded.contains("FunctionRegistration :: new"));
        assert!(expanded.contains("CellPresence :: Blank"));
        assert!(expanded.contains("CellPresence :: Missing"));
        assert!(expanded.contains("\"Factor\""));
    }

    #[test]
    fn registration_metadata_is_validated_before_codegen() {
        let too_long = "😀".repeat(xlfn_common::EXCEL_STRING_LIMIT / 2 + 1);
        for value in ["embedded\0nul", too_long.as_str()] {
            for key in ["name", "category", "description", "help_topic"] {
                let key = syn::Ident::new(key, proc_macro2::Span::call_site());
                let error = expand_excel_function(
                    quote!(#key = #value),
                    function(quote!(
                        fn metadata() -> f64 {
                            0.0
                        }
                    )),
                )
                .unwrap_err();
                assert!(error.to_string().starts_with("invalid Excel function"));
            }
        }

        let maximum = "x".repeat(xlfn_common::EXCEL_STRING_LIMIT);
        assert!(
            expand_excel_function(
                quote!(description = #maximum),
                function(quote!(
                    fn metadata() -> f64 {
                        0.0
                    }
                )),
            )
            .is_ok()
        );

        let category_too_long = "c".repeat(256);
        let category_error = expand_excel_function(
            quote!(category = #category_too_long),
            function(quote!(
                fn metadata() -> f64 {
                    0.0
                }
            )),
        )
        .unwrap_err();
        assert!(
            category_error
                .to_string()
                .starts_with("invalid Excel function")
        );

        let category_max = "c".repeat(255);
        assert!(
            expand_excel_function(
                quote!(category = #category_max),
                function(quote!(
                    fn metadata() -> f64 {
                        0.0
                    }
                )),
            )
            .is_ok()
        );
    }

    #[test]
    fn doc_comment_extracts_only_first_summary_paragraph() {
        let parsed = model::parse_udf(
            quote!(),
            function(quote!(
                ///
                /// First line of summary
                /// second line of summary.
                ///
                /// # Examples
                /// ```
                /// example()
                /// ```
                fn summarized() -> f64 {
                    1.0
                }
            )),
        )
        .unwrap();
        let spec = model::analyze(parsed).unwrap();
        assert_eq!(
            spec.metadata.description,
            "First line of summary second line of summary."
        );
    }

    #[test]
    fn udf_parameter_patterns_and_cfg_attr_are_validated() {
        assert!(
            expand_excel_function(
                quote!(),
                function(quote!(
                    fn wild(_: f64) -> f64 {
                        1.0
                    }
                )),
            )
            .is_ok()
        );
        for bad in [
            quote!(
                fn by_ref(ref x: f64) -> f64 {
                    *x
                }
            ),
            quote!(
                fn subpat(x @ _: f64) -> f64 {
                    x
                }
            ),
            quote!(
                fn gated(#[cfg_attr(all(), excel_arg(strict))] x: f64) -> f64 {
                    x
                }
            ),
        ] {
            assert!(expand_excel_function(quote!(), function(bad)).is_err());
        }
    }

    #[test]
    fn excel_addin_rejects_cfg_on_associated_types() {
        for ty in ["LifecycleState", "Error", "Layers"] {
            let ident = syn::Ident::new(ty, proc_macro2::Span::call_site());
            for attr in [
                quote!(#[cfg(all())]),
                quote!(#[cfg_attr(all(), allow(dead_code))]),
            ] {
                let item = syn::parse2(quote! {
                    impl Addin for GatedAssoc {
                        #attr
                        type #ident = ();
                    }
                })
                .unwrap();
                assert!(expand_excel_addin_impl(quote!(), item).is_err());
            }
        }
    }

    #[test]
    fn argument_descriptions_use_the_runtime_counted_string_rules() {
        let too_long = "x".repeat(xlfn_common::EXCEL_STRING_LIMIT + 1);
        for description in ["embedded\0nul", too_long.as_str()] {
            let error = expand_excel_function(
                quote!(),
                function(quote!(
                    fn metadata(#[excel_arg(description = #description)] value: f64) -> f64 {
                        value
                    }
                )),
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with("invalid Excel argument description")
            );
        }
    }

    #[test]
    fn addin_metadata_rejects_nul_and_shared_windows_device_names() {
        for attributes in [
            quote!(name = "embedded\0nul"),
            quote!(category = "embedded\0nul"),
            quote!(id = "con"),
            quote!(id = "lPt9"),
        ] {
            let item = syn::parse_quote!(
                impl Addin for TestAddin {}
            );
            assert!(expand_excel_addin_impl(attributes, item).is_err());
        }
    }

    #[test]
    fn default_implies_missing_policy_without_changing_blank_conversion() {
        let parsed = model::parse_udf(
            quote!(),
            function(quote!(
                fn func(#[excel_arg(default = 1.0)] arg: f64) -> f64 {
                    arg
                }
            )),
        )
        .unwrap();
        let analyzed = model::analyze(parsed).unwrap();
        let model::ArgumentConversion::Value(value) = &analyzed.arguments[0].conversion else {
            panic!("scalar value conversion expected");
        };
        assert!(matches!(value.blank, model::PresenceAction::Convert));
        assert!(matches!(value.missing, model::PresenceAction::Default(_)));
    }

    #[test]
    fn default_respects_explicit_presence_overrides_and_rejects_unused_defaults() {
        let parsed = model::parse_udf(
            quote!(),
            function(quote!(
                fn func(
                    #[excel_arg(default = 1.0, blank = default, missing = error)] arg: f64,
                ) -> f64 {
                    arg
                }
            )),
        )
        .unwrap();
        let analyzed = model::analyze(parsed).unwrap();
        let model::ArgumentConversion::Value(value) = &analyzed.arguments[0].conversion else {
            panic!("scalar value conversion expected");
        };
        assert!(matches!(value.blank, model::PresenceAction::Default(_)));
        assert!(matches!(value.missing, model::PresenceAction::Error));

        let error = expand_excel_function(
            quote!(),
            function(quote!(
                fn func(
                    #[excel_arg(default = 1.0, blank = "error", missing = "error")] arg: f64,
                ) -> f64 {
                    arg
                }
            )),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains(
                "`default = ...` requires `blank = \"default\"` or `missing = \"default\"`"
            ),
            "got error: {error}"
        );
    }

    #[test]
    fn explicit_convert_preserves_typed_presence_conversion_with_a_blank_default() {
        for policy in [quote!(convert), quote!("convert"), quote!(r#convert)] {
            let parsed = model::parse_udf(
                quote!(),
                function(quote!(
                    fn func(
                        #[excel_arg(default = Some(1.0), blank = default, missing = #policy)]
                        arg: Option<f64>,
                    ) -> f64 {
                        arg.unwrap_or(0.0)
                    }
                )),
            )
            .unwrap();
            let analyzed = model::analyze(parsed).unwrap();
            let model::ArgumentConversion::Value(value) = &analyzed.arguments[0].conversion else {
                panic!("scalar value conversion expected");
            };
            assert!(matches!(value.blank, model::PresenceAction::Default(_)));
            assert!(matches!(value.missing, model::PresenceAction::Convert));
        }
    }

    #[test]
    fn removed_stringly_typed_function_options_are_rejected() {
        for attributes in [
            quote!(visibility = "hidden"),
            quote!(overwrite = "deny"),
            quote!(handle),
        ] {
            let error = expand_excel_function(
                attributes,
                function(quote!(
                    fn replacement() -> f64 {
                        0.0
                    }
                )),
            )
            .unwrap_err();
            assert!(error.to_string().contains("expected `name`"));
        }
    }

    #[test]
    fn removed_handle_argument_role_is_rejected() {
        let error = expand_excel_function(
            quote!(),
            function(quote!(
                fn consume(#[excel_arg(handle)] value: Handle<'_, Dataset>) -> f64 {
                    value.size
                }
            )),
        )
        .unwrap_err();
        assert!(error.to_string().contains("expected `name`"));
    }

    #[test]
    fn excel_argument_name_delimiters_are_rejected_during_expansion() {
        for name in ["", "start,end", "nul\0name", "line\rbreak", "line\nbreak"] {
            let error = expand_excel_function(
                quote!(),
                function(quote!(
                    fn invalid_name(#[excel_arg(name = #name)] value: f64) -> f64 {
                        value
                    }
                )),
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Excel argument names must be non-empty counted strings")
            );
        }
    }

    #[test]
    fn excel_enum_generates_static_bidirectional_conversion() {
        let input: DeriveInput = syn::parse2(quote! {
            #[excel_enum(ascii_case_insensitive)]
            enum Mode {
                Ascending,
                #[excel_enum(name = "P")]
                Descending,
            }
        })
        .unwrap();
        let expanded = expand_excel_enum(input).unwrap().to_string();
        assert!(expanded.contains("eq_ignore_ascii_case"));
        assert!(expanded.contains("FromExcel"));
        assert!(!expanded.contains("ExcelParameter"));
        assert!(expanded.contains("ExcelInputIdentity"));
        assert!(expanded.contains("encode_input_identity"));
        assert!(expanded.contains("__encoder . u32"));
        assert!(!expanded.contains("__encoder . domain"));
        assert!(expanded.contains("ExcelCellOutput"));
        assert!(expanded.contains("IntoExcel"));
        assert!(!expanded.contains("ExcelReturn"));
        assert!(!expanded.contains("MainThreadReturn"));
        assert!(!expanded.contains("ThreadSafeReturn"));
        assert!(!expanded.contains("MacroSheetReturn"));
        assert!(!expanded.contains("AsyncReturn"));
        assert!(!expanded.contains("VolatileReturn"));
        assert!(!expanded.contains("HandleKey"));
    }

    #[test]
    fn excel_handle_object_generates_the_complete_return_contract() {
        let input: DeriveInput = syn::parse2(quote! {
            struct Dataset<T> {
                value: T,
            }
        })
        .unwrap();
        let expanded = expand_excel_handle_object(input).unwrap().to_string();
        assert!(expanded.contains("ExcelHandleObject for Dataset"));
        assert!(expanded.contains("ExcelReturn for Dataset"));
        assert!(expanded.contains("publish_new_handle"));
        assert!(expanded.contains("MainThreadReturn for Dataset"));
        assert!(!expanded.contains("VolatileReturn"));
        assert!(!expanded.contains("ExcelHandleType"));
        assert!(!expanded.contains("NAME"));
        assert!(
            expanded
                .contains("Self : :: core :: marker :: Send + :: core :: marker :: Sync + 'static")
        );
    }

    #[test]
    fn excel_enum_rejects_empty_enums_before_codegen() {
        let input: DeriveInput = syn::parse2(quote!(
            enum Empty {}
        ))
        .unwrap();
        let error = expand_excel_enum(input).unwrap_err();
        assert_eq!(error.to_string(), "ExcelEnum requires at least one variant");
    }

    #[test]
    fn context_and_return_type_drive_registration_and_boundary() {
        let expanded = expand_excel_function(
            quote!(name = "TEST.VALUE"),
            function(quote!(
                /// Function Wizard help.
                fn value(context: ThreadSafeContext<'_, State>) -> i32 {
                    1
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("FunctionRegistration :: new"));
        assert!(expanded.contains("Function Wizard help."));
        assert!(expanded.contains("sync_udf"));
        assert!(expanded.contains("thread_safe_context"));
        assert!(expanded.contains("let __context : ThreadSafeContext"));
        assert!(!expanded.contains("& __generated_context"));
    }

    #[test]
    fn standard_context_types_select_execution_and_are_not_excel_arguments() {
        use xlfn_common::ExecutionKind;
        for (is_async, context, kind) in [
            (
                false,
                quote!(MainThreadContext<'_, State>),
                ExecutionKind::MainThread,
            ),
            (
                false,
                quote!(ThreadSafeContext<'_, State>),
                ExecutionKind::ThreadSafe,
            ),
            (
                false,
                quote!(MacroSheetContext<'_, State>),
                ExecutionKind::MacroSheet,
            ),
            (true, quote!(AsyncContext<'_, State>), ExecutionKind::Async),
            (
                false,
                quote!(xlfn::addin::MainThreadContext<'_, State>),
                ExecutionKind::MainThread,
            ),
            (
                false,
                quote!(::xlfn::ThreadSafeContext<'_, State>),
                ExecutionKind::ThreadSafe,
            ),
            (
                false,
                quote!(crate::contexts::MacroSheetContext<'_, State>),
                ExecutionKind::MacroSheet,
            ),
            (
                true,
                quote!(::xlfn::task::AsyncContext<'_, State>),
                ExecutionKind::Async,
            ),
            (
                false,
                quote!(MainThreadContext<State>),
                ExecutionKind::MainThread,
            ),
            (
                false,
                quote!(ThreadSafeContext<State>),
                ExecutionKind::ThreadSafe,
            ),
            (
                false,
                quote!(MacroSheetContext<State>),
                ExecutionKind::MacroSheet,
            ),
            (true, quote!(AsyncContext<State>), ExecutionKind::Async),
        ] {
            let asyncness = is_async.then(|| quote!(async));
            let parsed = model::parse_udf(
                quote!(),
                function(quote!(
                    #asyncness fn value(context: #context, input: f64) -> f64 { input }
                )),
            )
            .unwrap();
            let spec = model::analyze(parsed).unwrap();
            assert_eq!(spec.execution.kind(), kind);
            let context = spec.execution.context().unwrap();
            let addin = context.addin();
            assert_eq!(quote!(#addin).to_string(), "State");
            assert_eq!(
                context.ty().to_token_stream().to_string(),
                spec.execution
                    .context_type()
                    .unwrap()
                    .to_token_stream()
                    .to_string()
            );
            assert_eq!(spec.arguments.len(), 1);
            assert_eq!(spec.arguments[0].excel_name, "input");
        }
    }

    #[test]
    fn validated_addin_metadata_keeps_the_exact_utf16_count_with_its_payload() {
        let span: syn::ItemStruct = syn::parse_quote!(
            struct State;
        );
        for name in ["école", "価格", "😀", &"a".repeat(255)] {
            let metadata = validate_addin_metadata(name, "state", "category", &span).unwrap();
            let (length, units) = metadata.name();
            assert_eq!(usize::from(length), units.len());
            assert_eq!(String::from_utf16(units).unwrap(), name);
        }
        for name in [String::new(), "a".repeat(256), "😀".repeat(128)] {
            let error = match validate_addin_metadata(&name, "state", "category", &span) {
                Ok(_) => panic!("invalid metadata unexpectedly produced a count owner"),
                Err(error) => error,
            };
            assert_eq!(
                error.to_string(),
                "add-in `name` must contain 1..=255 UTF-16 code units"
            );
        }
    }

    #[test]
    fn aliases_renamed_imports_and_custom_types_are_excel_arguments() {
        for context in [
            quote!(MainContext<'_>),
            quote!(Context<'_, State>),
            quote!(CustomContext),
            quote!(RenamedAsyncContext<'_, State>),
        ] {
            let parsed = model::parse_udf(
                quote!(),
                function(quote!(fn value(context: #context) -> f64 { 1.0 })),
            )
            .unwrap();
            let spec = model::analyze(parsed).unwrap();
            assert!(spec.execution.context_type().is_none());
            assert_eq!(spec.arguments.len(), 1);
            assert_eq!(spec.arguments[0].excel_name, "context");
        }
    }

    #[test]
    fn execution_mode_flags_reject_every_injected_context() {
        for (asyncness, context) in [
            (quote!(), quote!(MainThreadContext<'_, State>)),
            (quote!(), quote!(ThreadSafeContext<'_, State>)),
            (quote!(), quote!(MacroSheetContext<'_, State>)),
            (quote!(async), quote!(AsyncContext<'_, State>)),
        ] {
            for flag in [
                quote!(thread_safe),
                quote!(macro_sheet),
                quote!(thread_safe, macro_sheet),
            ] {
                let error = expand_excel_function(
                    flag,
                    function(quote!(#asyncness fn value(context: #context) -> f64 { 1.0 })),
                )
                .unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "thread_safe and macro_sheet cannot be combined with an injected context"
                );
            }
        }
    }

    #[test]
    fn async_function_uses_native_async_boundary_and_borrowed_context() {
        let expanded = expand_excel_function(
            quote!(name = "TEST.ASYNC"),
            function(quote!(
                async fn value(context: AsyncContext<'_, State>, input: f64) -> XllResult<f64> {
                    Ok(input)
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("async_udf"));
        assert!(expanded.contains("async_context"));
        assert!(!expanded.contains("ffi_boundary_void"));
        assert!(expanded.contains("__async_handle"));
        assert!(expanded.contains("FunctionRegistration :: new"));
        assert!(expanded.contains("__xlfn_async_only !"));
        assert!(!expanded.contains("AsyncFeature"));
        assert!(expanded.contains("assert_async_return"));
    }

    #[test]
    fn async_function_selects_async_mode_without_a_mode_attribute() {
        let expanded = expand_excel_function(
            quote!(name = "TEST.ASYNC.NO_CONTEXT"),
            function(quote!(
                async fn value(input: f64) -> XllResult<f64> {
                    Ok(input)
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("async_udf"));
        assert!(expanded.contains("assert_async_return"));
    }

    #[test]
    fn udf_wrapper_expansion_selects_only_its_execution_path() {
        let sync = expand_excel_function(
            quote!(),
            function(quote!(
                fn value(input: f64) -> f64 {
                    input
                }
            )),
        )
        .unwrap()
        .to_string();
        let plain = expand_excel_function(
            quote!(),
            function(quote!(
                async fn value(input: f64) -> f64 {
                    input
                }
            )),
        )
        .unwrap()
        .to_string();
        let scoped = expand_excel_function(
            quote!(),
            function(quote!(
                async fn value(input: f64, object: HandleLease<'_, Dataset>) -> f64 {
                    input
                }
            )),
        )
        .unwrap()
        .to_string();

        for (expansion, expected) in [
            (&sync, "prepare_sync_udf_with_mode"),
            (&plain, "prepare_async_udf"),
            (&scoped, "prepare_async_udf_handle"),
        ] {
            for boundary in [
                "prepare_sync_udf_with_mode",
                "prepare_async_udf",
                "prepare_async_udf_handle",
            ] {
                assert_eq!(
                    expansion.contains(&format!("{boundary} :: <")),
                    boundary == expected,
                    "{expansion}"
                );
            }
        }
        assert!(sync.contains(". materialize () ?"));
        assert!(!plain.contains(". materialize () ?"));
        assert!(!scoped.contains(". materialize () ?"));
        assert!(scoped.contains("HandleScopedBuilder"));
        assert!(!sync.contains("HandleScopedBuilder"));
        assert!(!plain.contains("HandleScopedBuilder"));
    }

    #[test]
    fn asyncness_requires_the_matching_context_type() {
        for context in [
            quote!(MainThreadContext<'_, State>),
            quote!(ThreadSafeContext<'_, State>),
            quote!(MacroSheetContext<'_, State>),
        ] {
            let error = expand_excel_function(
                quote!(),
                function(quote!(async fn value(context: #context) -> f64 { 1.0 })),
            )
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "an async Excel function can only inject AsyncContext"
            );
        }
        let error = expand_excel_function(
            quote!(),
            function(quote!(
                fn value(context: AsyncContext<'_, State>) -> f64 {
                    1.0
                }
            )),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "AsyncContext can only be injected by an async Excel function"
        );
    }

    #[test]
    fn async_functions_reject_synchronous_execution_flags_without_context() {
        for (flag, expected) in [
            (
                quote!(thread_safe),
                "an async Excel function cannot be marked thread_safe",
            ),
            (
                quote!(macro_sheet),
                "an async Excel function cannot be a macro-sheet function",
            ),
        ] {
            let error = expand_excel_function(
                flag,
                function(quote!(
                    async fn value(input: f64) -> f64 {
                        input
                    }
                )),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn contexts_require_one_first_parameter_by_value_with_standard_generics() {
        for (parameters, expected) in [
            (
                quote!(input: f64, context: MainThreadContext<'_, State>),
                "an injected context must be the first argument",
            ),
            (
                quote!(context: MainThreadContext<'_, State>, another: ThreadSafeContext<'_, State>),
                "only one injected context parameter is allowed",
            ),
            (
                quote!(context: &MainThreadContext<'_, State>),
                "injected contexts must be passed by value",
            ),
            (
                quote!(context: &mut MacroSheetContext<'_, State>),
                "injected contexts must be passed by value",
            ),
            (
                quote!(context: *const ThreadSafeContext<'_, State>),
                "injected contexts must be passed by value",
            ),
            (
                quote!(context: <Owner as Trait>::MainThreadContext<'_, State>),
                "injected contexts cannot use qualified associated type paths",
            ),
            (
                quote!(#[excel_arg(name = "context")] context: MainThreadContext<'_, State>),
                "injected contexts cannot use #[excel_arg(...)]",
            ),
        ] {
            let error = expand_excel_function(
                quote!(),
                function(quote!(fn value(#parameters) -> f64 { 1.0 })),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
        for context in [
            quote!(MainThreadContext),
            quote!(ThreadSafeContext<'_, State, Extra>),
            quote!(MacroSheetContext<'_>),
            quote!(AsyncContext<State, '_, Extra>),
        ] {
            let error = expand_excel_function(
                quote!(),
                function(quote!(fn value(context: #context) -> f64 { 1.0 })),
            )
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "injected context types must specify an add-in type, optionally preceded by a lifetime"
            );
        }
    }

    #[test]
    fn explicit_context_supports_renamed_types_and_checks_modes() {
        for mode in [
            quote!(main_thread),
            quote!(thread_safe),
            quote!(macro_sheet),
        ] {
            let parsed = model::parse_udf(
                quote!(),
                function(quote!(
                    fn value(#[excel_context(#mode)] context: RenamedContext<'_, State>) -> f64 {
                        1.0
                    }
                )),
            )
            .unwrap();
            let analyzed = model::analyze(parsed).unwrap();
            assert!(analyzed.arguments.is_empty());
        }
        for attribute in [
            quote!(#[excel_context(asynchronous)]),
            quote!(#[excel_context]),
            quote!(#[excel_context(unknown, extra)]),
        ] {
            assert!(
                model::parse_udf(
                    quote!(),
                    function(quote!(
                        fn value(#attribute context: MainThreadContext<'_, State>) -> f64 { 1.0 }
                    ))
                )
                .is_err()
            );
        }
    }

    #[test]
    fn scoped_handle_async_builder_constructs_the_standard_context() {
        let expanded = expand_excel_function(
            quote!(),
            function(quote!(
                async fn value(
                    context: xlfn::task::AsyncContext<'_, State>,
                    object: HandleLease<'_, Dataset>,
                ) -> f64 {
                    1.0
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("ExecutionLease < State >"));
        assert!(expanded.contains("async_context :: < State >"));
        assert!(expanded.contains("let __context : xlfn :: task :: AsyncContext"));
        assert!(!expanded.contains("AsyncContextFactory"));
        assert!(!expanded.contains("async_context_for"));
    }

    #[test]
    fn raw_reference_requires_macro_sheet_execution() {
        let error = expand_excel_function(
            quote!(name = "TEST.REF"),
            function(quote!(
                fn bad(#[excel_arg(reference)] value: ExcelReference<'_>) -> XllResult<i32> {
                    Ok(1)
                }
            )),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("requires `macro_sheet` or MacroSheetContext")
        );
    }

    #[test]
    fn macro_sheet_flag_supports_reference_arguments_without_context_injection() {
        let expanded = expand_excel_function(
            quote!(name = "TEST.REF", macro_sheet),
            function(quote!(
                fn reference(#[excel_arg(reference)] value: ExcelReference<'_>) -> i32 {
                    1
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("FunctionRegistration :: new"));
        assert!(expanded.contains("assert_macro_sheet_return"));
        assert!(expanded.contains("convert_reference"));
    }

    #[test]
    fn macro_sheet_cannot_be_thread_safe() {
        let error = expand_excel_function(
            quote!(name = "TEST.REF", thread_safe),
            function(quote!(
                fn bad(context: MacroSheetContext<'_, State>) -> XllResult<i32> {
                    Ok(1)
                }
            )),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "thread_safe and macro_sheet cannot be combined with an injected context"
        );

        let error = expand_excel_function(
            quote!(name = "TEST.REF", macro_sheet, thread_safe),
            function(quote!(
                fn bad() -> f64 {
                    0.0
                }
            )),
        )
        .unwrap_err();
        assert!(error.to_string().contains("cannot be marked `thread_safe`"));
    }

    #[test]
    fn parameter_gates_are_rejected_before_abi_planning() {
        for attribute in [
            quote!(#[cfg(any())]),
            quote!(#[cfg_attr(feature = "optional", cfg(any()))]),
            quote!(#[cfg_attr(true, cfg(any()))]),
            quote!(#[cfg_attr(false, cfg(any()))]),
            quote!(#[cfg_attr(all(), cfg_attr(any(), cfg(all())))]),
        ] {
            for ty in [quote!(f64), quote!(MainThreadContext<'_, State>)] {
                let error = expand_excel_function(
                    quote!(),
                    function(quote!(fn gated(#attribute value: #ty) -> f64 { 1.0 })),
                )
                .unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "Excel function parameters cannot be conditionally compiled; gate the entire function instead",
                );
            }
        }
        for attribute in [
            quote!(#[cfg_attr(feature = "optional", excel_arg(strict))]),
            quote!(#[cfg_attr(feature = "optional", excel_context(main_thread))]),
            quote!(#[cfg_attr(all(), cfg_attr(true, excel_arg(strict)))]),
        ] {
            let error = expand_excel_function(
                quote!(),
                function(quote!(fn conditional_xlfn(#attribute value: f64) -> f64 { 1.0 })),
            )
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "Excel function parameters cannot conditionally apply excel_arg or excel_context; gate the entire function instead",
            );
        }
        // Attributes which do not change the signature remain valid.
        expand_excel_function(
            quote!(),
            function(quote!(
                fn allowed(#[cfg_attr(all(), allow(unused_variables))] value: f64) -> f64 {
                    1.0
                }
            )),
        )
        .unwrap();
    }

    #[test]
    fn gating_attributes_filter_non_gating_cfg_attr_payloads() {
        let item = function(quote! {
            #[cfg_attr(feature = "gated", cfg(any()), allow(dead_code))]
            fn gated() -> f64 { 1.0 }
        });
        let gating_attributes = extract_gating_attributes(&item.attrs).unwrap();
        let gating = quote!(#(#gating_attributes)*).to_string();
        assert!(gating.contains("cfg_attr"));
        assert!(gating.contains("cfg (any ())"));
        assert!(!gating.contains("allow"));
    }

    #[test]
    fn excel_function_propagates_cfg_to_generated_items() {
        for signature in [
            quote!(
                fn gated() -> f64 {
                    1.0
                }
            ),
            quote!(
                async fn gated() -> f64 {
                    1.0
                }
            ),
        ] {
            let expanded = expand_excel_function(
                quote!(name = "TEST.GATED"),
                function(quote! {
                    #[cfg(feature = "gated")]
                    #signature
                }),
            )
            .unwrap();
            assert_generated_items_are_gated(
                expanded,
                &[
                    "gated",
                    "__XLFN_DESCRIPTOR_gated",
                    "submit_registration",
                    "__XLFN_EXP_gated",
                    "xll_gated",
                ],
            );
        }
    }

    fn assert_generated_items_are_gated(
        expanded: proc_macro2::TokenStream,
        expected_names: &[&str],
    ) {
        let file: syn::File = syn::parse2(expanded).unwrap();
        let expected: syn::Attribute = syn::parse_quote!(#[cfg(feature = "gated")]);
        let expected = quote!(#expected).to_string();
        let mut names = Vec::new();
        for item in file.items {
            let (name, attributes) = match item {
                syn::Item::Fn(item) => (item.sig.ident.to_string(), item.attrs),
                syn::Item::Impl(item) => {
                    let self_type = item.self_ty;
                    (quote!(#self_type).to_string(), item.attrs)
                }
                syn::Item::Static(item) => (item.ident.to_string(), item.attrs),
                syn::Item::Macro(item) => (
                    item.mac.path.segments.last().unwrap().ident.to_string(),
                    item.attrs,
                ),
                item => panic!("uninspected generated item: {}", quote!(#item)),
            };
            assert!(
                attributes
                    .iter()
                    .any(|attribute| quote!(#attribute).to_string() == expected),
                "generated item {name} is missing its cfg gate"
            );
            names.push(name);
        }
        names.sort_unstable();
        let mut expected_names = expected_names.to_vec();
        expected_names.sort_unstable();
        assert_eq!(names, expected_names);
    }

    #[test]
    fn excel_addin_propagates_cfg_to_lifecycle_exports() {
        let item = syn::parse2(quote! {
            #[cfg(feature = "gated")]
            impl Addin for GatedAddin {}
        })
        .unwrap();
        let expanded = expand_excel_addin_impl(quote!(), item).unwrap();
        assert_generated_items_are_gated(
            expanded,
            &[
                "GatedAddin",
                // `impl ExcelAddinDefinition for GatedAddin` seals `Addin`.
                "GatedAddin",
                "__XLFN_RUNTIME",
                "__XLFN_METADATA",
                "__XLFN_FRAMEWORK_EXPORTS",
                "__xlfn_async_exports",
                "__xlfn_calculation_exports",
                "__xlfn_excel_rtd_exports",
                "xlAutoOpen",
                "xlAutoClose",
                "xlAutoRemove",
                "xlAutoFree12",
                "xlAddInManagerInfo12",
            ],
        );
    }

    #[test]
    fn excel_addin_preserves_inner_impl_attributes() {
        let implementation = syn::parse_quote! {
            #[cfg(target_pointer_width = "64")]
            impl Addin for MyAddin {
                #![allow(dead_code)]
            }
        };
        let expanded = expand_excel_addin_impl(quote!(), implementation).unwrap();
        let syntax: syn::File = syn::parse2(expanded).unwrap();
        let syn::Item::Impl(implementation) = &syntax.items[0] else {
            panic!("expected the original add-in impl");
        };
        assert!(implementation.attrs.iter().any(|attribute| {
            matches!(attribute.style, syn::AttrStyle::Inner(_))
                && attribute.path().is_ident("allow")
        }));
        let Some(runtime) = syntax.items.iter().find_map(|item| match item {
            syn::Item::Static(runtime) => Some(runtime),
            _ => None,
        }) else {
            panic!("expected the add-in runtime");
        };
        assert!(runtime.attrs.iter().any(|attr| attr.path().is_ident("cfg")));
        assert!(
            !runtime
                .attrs
                .iter()
                .any(|attr| attr.path().is_ident("allow"))
        );
    }

    #[test]
    fn object_return_uses_the_common_lazy_return_pipeline() {
        let expanded = expand_excel_function(
            quote!(name = "TEST.DATASET"),
            function(quote! {
                fn dataset(
                    #[excel_arg(default = 0.0, missing = "default")] rate: f64,
                ) -> Dataset {
                    todo!()
                }
            }),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("sync_udf"));
        assert!(expanded.contains("assert_main_thread_return"));
        assert!(expanded.contains("prepare_present_argument"));
        assert!(
            expanded.find("prepare_present_argument").unwrap()
                < expanded.find("ExcelReturn :: invoke").unwrap()
        );
        assert!(
            expanded.find("ExcelReturn :: invoke").unwrap() < expanded.find("materialize").unwrap()
        );
        assert!(!expanded.contains("ExcelHandleReturn"));
        assert!(!expanded.contains("HandleKey"));
    }

    #[test]
    fn generated_wrapper_applies_default_presence_policies() {
        let expanded = expand_excel_function(
            quote!(name = "TEST.DEFAULT.IDENTITY"),
            function(quote! {
                fn defaulted(
                    #[excel_arg(default = 1.0, blank = "default", missing = "default")]
                    value: f64,
                ) -> f64 {
                    value
                }
            }),
        )
        .unwrap()
        .to_string();

        let blank = expanded
            .find("CellPresence :: Blank =>")
            .expect("blank default branch must be generated");
        let missing = expanded
            .find("CellPresence :: Missing =>")
            .expect("missing default branch must be generated");
        assert!(blank < missing);
        assert!(expanded.contains("sync_udf"));
        assert!(expanded.contains("prepare_default"));
    }

    #[test]
    fn return_mode_bounds_follow_execution_mode_without_type_classification() {
        let thread_safe = expand_excel_function(
            quote!(name = "TEST.THREAD", thread_safe),
            function(quote! {
                fn value() -> ReturnAlias { todo!() }
            }),
        )
        .unwrap()
        .to_string();
        assert!(thread_safe.contains("assert_thread_safe_return"));
        assert!(thread_safe.contains("ReturnAlias"));

        let asynchronous = expand_excel_function(
            quote!(name = "TEST.ASYNC"),
            function(quote! {
                async fn value() -> ReturnAlias { todo!() }
            }),
        )
        .unwrap()
        .to_string();
        assert!(asynchronous.contains("assert_async_return"));

        let macro_sheet = expand_excel_function(
            quote!(name = "TEST.MACRO", macro_sheet),
            function(quote! {
                fn value() -> ReturnAlias { todo!() }
            }),
        )
        .unwrap()
        .to_string();
        assert!(macro_sheet.contains("assert_macro_sheet_return"));
    }

    #[test]
    fn addin_attribute_owns_runtime_and_lifecycle_exports() {
        let item = syn::parse2(quote! {
            impl Addin for TestAddin {}
        })
        .unwrap();
        let expanded = expand_excel_addin_impl(
            quote!(name = "Test Add-in", id = "test-addin", category = "Test"),
            item,
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("static __XLFN_RUNTIME"));
        assert!(expanded.contains("fn xlAutoOpen"));
        assert!(expanded.contains("open_generated_addin"));
        assert!(expanded.contains("fn xlAutoClose"));
        assert!(expanded.contains("auto_close_generated_addin"));
        assert!(expanded.contains("fn xlAutoRemove"));
        assert!(expanded.contains("auto_remove_generated_addin"));
        assert!(expanded.contains("fn xlAutoFree12"));
        assert!(expanded.contains("free_generated_return"));
        assert!(expanded.contains("fn xlAddInManagerInfo12"));
        assert!(expanded.contains("addin_manager_info"));
        assert!(expanded.contains("__XLFN_FRAMEWORK_EXPORTS"));
        assert!(expanded.contains("__xlfn_async_exports"));
        assert!(expanded.contains("__xlfn_excel_rtd_exports"));
        assert!(!expanded.contains("fn __xlfn_calculation_canceled"));
        assert!(expanded.contains("LogicalUnload"));
        assert!(!expanded.contains("PhysicalUnload"));
    }

    #[test]
    fn addin_implementation_defaults_rtd_without_consumer_feature_cfg() {
        let implementation = syn::parse2(quote! {
            #[cfg(target_os = "windows")]
            impl xlfn::Addin for BasicAddin {
                type SharedState = ();
                fn open(context: &OpenContext<Self>) -> OpenResult<Self> { todo!() }
            }
        })
        .unwrap();
        let expanded = expand_excel_addin_impl(quote!(name = "Basic"), implementation).unwrap();
        let file: syn::File = syn::parse2(expanded.clone()).unwrap();
        let syn::Item::Impl(implementation) = &file.items[0] else {
            panic!("the declaration must remain an impl, not the temporary metadata struct");
        };
        assert!(
            implementation.items.iter().any(
                |item| matches!(item, syn::ImplItem::Fn(method) if method.sig.ident == "open")
            )
        );
        let text = expanded.to_string();
        assert!(text.contains("__xlfn_addin_rtd_types ! (@ default)"));
        assert!(text.contains("fn xlAutoOpen"));
        assert!(!text.contains("feature = \"rtd\""));
        assert!(!text.contains("struct BasicAddin"));
        assert!(text.contains("cfg (target_os = \"windows\")"));
    }

    #[test]
    fn addin_defaults_and_explicit_async_are_framework_gated() {
        let implementation = syn::parse_quote! {
            impl Addin for BasicAddin {
                type SharedState = ();
                type r#AsyncExecutor = MyExecutor;
            }
        };
        let text = expand_excel_addin_impl(quote!(), implementation)
            .unwrap()
            .to_string();
        for expected in [
            "type LifecycleState = ()",
            "type Error = :: xlfn :: XllError",
            "type Layers = ()",
            "__xlfn_addin_async_type ! (@ configured MyExecutor)",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(!text.contains("feature ="));
        let error = expand_excel_addin_impl(
            quote!(),
            syn::parse_quote! {
                impl Addin for BasicAddin {
                    #[cfg(feature = "async")]
                    type AsyncExecutor = MyExecutor;
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("remove their cfg attributes"));
        let text = expand_excel_addin_impl(
            quote!(),
            syn::parse_quote! {
                impl Addin for BasicAddin { type RtdSubscription = Owner; }
            },
        )
        .unwrap()
        .to_string();
        assert!(text.contains("DynamicRtdSources < Self :: RtdSubscription >"));
    }

    #[test]
    fn strict_function_semantics_preserve_special_abis() {
        let text = expand_excel_function(quote!(input_semantics = strict, macro_sheet), function(quote! {
            fn strict(a: f64, b: i32, c: bool, d: XlString, e: Spot,
                values: NumericMatrixRef<'_>, #[excel_arg(reference)] r: ExcelReference<'_>) -> f64 { a }
        })).unwrap().to_string();
        assert!(!text.contains("prepare_native_f64"));
        assert!(!text.contains("prepare_native_i32"));
        assert!(!text.contains("prepare_native_bool"));
        assert!(!text.contains("prepare_native_xl_string"));
        assert!(text.contains("NumericMatrixRef"));
        assert!(text.contains("FP12"));
        assert!(text.contains("ArgumentAbi :: Reference12"));
        for options in [
            quote!(input_semantics = native),
            quote!(input_semantics = strict, input_semantics = strict),
        ] {
            assert!(
                expand_excel_function(
                    options,
                    function(quote!(
                        fn value(a: f64) -> f64 {
                            a
                        }
                    ))
                )
                .is_err()
            );
        }
    }

    #[test]
    fn handle_reuse_policies_are_explicit_and_validated() {
        for (policy, expected) in [
            (quote!(inputs), "set_handle_reuse (true)"),
            (quote!(never), "set_handle_reuse (false)"),
        ] {
            let text = expand_excel_function(
                quote!(handle_reuse = #policy),
                function(quote!(
                    fn object() -> Model {
                        unreachable!()
                    }
                )),
            )
            .unwrap()
            .to_string();
            assert!(text.contains(expected));
        }
        for options in [
            quote!(handle_reuse = global),
            quote!(handle_reuse = inputs, handle_reuse = never),
            quote!(handle_reuse = never, return_abi = "fp12"),
        ] {
            assert!(
                expand_excel_function(
                    options,
                    function(quote!(
                        fn object() -> Model {
                            unreachable!()
                        }
                    ))
                )
                .is_err()
            );
        }
        assert!(
            expand_excel_function(
                quote!(handle_reuse = never),
                function(quote!(
                    async fn object() -> Model {
                        unreachable!()
                    }
                ))
            )
            .is_err()
        );
    }

    #[test]
    fn addin_implementation_forwards_explicit_rtd_types_through_framework_helper() {
        let implementation = syn::parse2(quote! {
            impl Addin for FeedAddin {
                type RtdSubscription = FeedSubscription;
                type RtdSources = (FeedSource,);
                type SharedState = State;
            }
        })
        .unwrap();
        let expanded =
            expand_excel_addin_impl(quote!(crate = custom_xlfn), implementation).unwrap();
        let file: syn::File = syn::parse2(expanded.clone()).unwrap();
        let syn::Item::Impl(implementation) = &file.items[0] else {
            unreachable!()
        };
        assert_eq!(implementation.items.len(), 6);
        assert!(
            matches!(&implementation.items[0], syn::ImplItem::Type(ty) if ty.ident == "SharedState")
        );
        let text = expanded.to_string();
        assert!(text.contains("custom_xlfn :: __private :: v1 :: __xlfn_addin_rtd_types"));
        assert!(
            text.contains(
                "@ configured subscription : FeedSubscription , sources : (FeedSource ,)"
            )
        );
        assert!(!text.contains("type RtdSubscription"));
        assert!(!text.contains("type RtdSources"));
    }

    #[test]
    fn addin_implementation_rejects_partial_or_conditional_rtd_configuration() {
        let implementation = quote! { impl Addin for Feed { type RtdSources = (Source,); } };
        let error =
            expand_excel_addin_impl(quote!(), syn::parse2(implementation).unwrap()).unwrap_err();
        assert!(error.to_string().contains("requires an explicit"));
        let conditional = quote! {
            impl Addin for Feed {
                #[cfg(feature = "rtd")]
                type RtdSubscription = Subscription;
                type RtdSources = (Source,);
            }
        };
        let error =
            expand_excel_addin_impl(quote!(), syn::parse2(conditional).unwrap()).unwrap_err();
        assert!(error.to_string().contains("remove their cfg attributes"));
    }

    #[test]
    fn addin_implementation_rejects_generic_or_qualified_self_types() {
        for implementation in [
            quote! { impl<T> Addin for Feed<T> {} },
            quote! { impl Addin for module::Feed {} },
            quote! { impl Addin for Feed<u32> {} },
            quote! { impl Feed {} },
            quote! { impl AnotherTrait for Feed {} },
        ] {
            assert!(
                expand_excel_addin_impl(quote!(), syn::parse2(implementation).unwrap()).is_err()
            );
        }
    }

    #[test]
    fn physical_unload_requires_the_explicit_runtime_constructor() {
        let item = syn::parse2(quote! {
            impl Addin for UnloadableAddin {}
        })
        .unwrap();
        let expanded = expand_excel_addin_impl(quote!(physical_unload), item)
            .unwrap()
            .to_string();
        assert!(expanded.contains("new_with_physical_unload"));
        assert!(expanded.contains("PhysicalUnload"));
        assert!(!expanded.contains("LogicalUnload"));
        assert!(!expanded.contains("MacroRuntime :: new ()"));
    }

    #[test]
    fn blank_and_missing_error_policies_expand_error_branches() {
        let expanded = expand_excel_function(
            quote!(name = "TEST.STRICT"),
            function(quote!(
                fn strict(
                    #[excel_arg(blank = "error", missing = "error")] value: Option<f64>,
                ) -> f64 {
                    value.unwrap_or(0.0)
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(expanded.contains("blank cell is not allowed"));
        assert!(expanded.contains("missing argument is not allowed"));
    }

    #[test]
    fn explicit_crate_override_replaces_default_crate_path() {
        let func_expanded = expand_excel_function(
            quote!(name = "TEST.CUSTOM", crate = "my_custom_xlfn"),
            function(quote!(
                fn custom(value: f64) -> f64 {
                    value
                }
            )),
        )
        .unwrap()
        .to_string();
        assert!(func_expanded.contains("my_custom_xlfn :: __private :: v1"));
        assert!(!func_expanded.contains("my_custom_xlfn :: convert"));

        let addin_item = syn::parse2(quote!(
            impl Addin for MyAddin {}
        ))
        .unwrap();
        let addin_expanded = expand_excel_addin_impl(quote!(crate = my_custom_xlfn), addin_item)
            .unwrap()
            .to_string();
        assert!(
            addin_expanded.contains("my_custom_xlfn :: __private :: v1 :: open_generated_addin")
        );
        assert!(addin_expanded.contains("my_custom_xlfn :: __private :: v1 :: MacroRuntime"));
    }
}
