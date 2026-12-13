//! The UDF front end: parsed syntax, semantic analysis, and lowering.
//!
//! This module intentionally contains no generated TokenStream. Raw attribute
//! values are accepted by the parser, normalized into semantic enums by the
//! analyzer, and only then lowered into names needed by the emitter.

use crate::function::UdfFunction;
use crate::options::{
    ParsedArgumentOptions, ParsedFunctionOptions, parse_argument_options, parse_function_options,
};
use crate::support::{
    contains_conditional_xlfn_param_attr, doc_comment, extract_gating_attributes,
    resolve_crate_path,
};
use crate::validation::{
    validate_export_id, validate_registration_category, validate_registration_string,
};
use proc_macro2::TokenStream;
use quote::{ToTokens, format_ident};
use syn::ext::IdentExt;
use syn::visit_mut::VisitMut;
use syn::{Attribute, Expr, FnArg, GenericArgument, Ident, Pat, Path, PathArguments, Type};

/// Syntax extracted from one excel_function item.
pub(super) struct ParsedUdf {
    pub(super) function: UdfFunction,
    pub(super) options: ParsedFunctionOptions,
    pub(super) context: Option<ParsedContext>,
    pub(super) arguments: Vec<ParsedArgument>,
    pub(super) gating: Vec<Attribute>,
}

pub(super) struct ParsedContext {
    kind: ContextKind,
    context: ValidatedContext,
}

/// The parser has checked both the context syntax and its add-in argument.
/// Code generation observes the pair without parsing the type a second time.
#[derive(Clone)]
pub(super) struct ValidatedContext {
    ty: Type,
    addin: Type,
}

impl ValidatedContext {
    pub(super) fn ty(&self) -> &Type {
        &self.ty
    }
    pub(super) fn addin(&self) -> &Type {
        &self.addin
    }
}

#[derive(Clone, Copy)]
enum ContextKind {
    MainThread,
    ThreadSafe,
    MacroSheet,
    Async,
}

/// Context injection is syntax: Rust name resolution and aliases are outside
/// the proc macro's view. Inspect wrapped paths too, so recognizable borrowed
/// or associated context types receive a deterministic error below.
fn context_type_path(ty: &Type) -> Option<&syn::TypePath> {
    match ty {
        Type::Path(path) => Some(path),
        Type::Reference(reference) => context_type_path(&reference.elem),
        Type::Ptr(pointer) => context_type_path(&pointer.elem),
        Type::Paren(paren) => context_type_path(&paren.elem),
        Type::Group(group) => context_type_path(&group.elem),
        _ => None,
    }
}

fn recognize_context_type(ty: &Type) -> Option<ContextKind> {
    let ident = &context_type_path(ty)?.path.segments.last()?.ident;
    match ident.unraw().to_string().as_str() {
        "MainThreadContext" => Some(ContextKind::MainThread),
        "ThreadSafeContext" => Some(ContextKind::ThreadSafe),
        "MacroSheetContext" => Some(ContextKind::MacroSheet),
        "AsyncContext" => Some(ContextKind::Async),
        _ => None,
    }
}

fn is_context_value_path(ty: &Type) -> bool {
    match ty {
        Type::Path(_) => true,
        Type::Paren(paren) => is_context_value_path(&paren.elem),
        Type::Group(group) => is_context_value_path(&group.elem),
        _ => false,
    }
}

fn context_addin_type(ty: &Type) -> syn::Result<&Type> {
    let arguments = context_type_path(ty)
        .and_then(|path| path.path.segments.last())
        .and_then(|segment| match &segment.arguments {
            PathArguments::AngleBracketed(arguments) => Some(&arguments.args),
            _ => None,
        });
    if let Some(arguments) = arguments {
        let mut entries = arguments.iter();
        match (entries.next(), entries.next(), entries.next()) {
            (Some(GenericArgument::Type(addin)), None, None) => {
                return Ok(addin);
            }
            (
                Some(GenericArgument::Lifetime(lifetime)),
                Some(GenericArgument::Type(addin)),
                None,
            ) => {
                if lifetime.ident == "static" {
                    return Err(syn::Error::new_spanned(
                        lifetime,
                        "injected contexts cannot use the 'static lifetime",
                    ));
                }
                return Ok(addin);
            }
            _ => {}
        }
    }
    Err(syn::Error::new_spanned(
        ty,
        "injected context types must specify an add-in type, optionally preceded by a lifetime",
    ))
}

// Unlike synchronous signatures, Rust async signatures cannot implicitly
// elide a lifetime in a type path (E0726). The recognized context syntax
// permits omission, so make the call lifetime explicit before emitting it.
fn normalize_async_context_lifetime(ty: &mut Type) {
    match ty {
        Type::Paren(paren) => normalize_async_context_lifetime(&mut paren.elem),
        Type::Group(group) => normalize_async_context_lifetime(&mut group.elem),
        Type::Path(path) => {
            let Some(segment) = path.path.segments.last_mut() else {
                return;
            };
            if let PathArguments::AngleBracketed(arguments) = &mut segment.arguments
                && arguments.args.len() == 1
                && matches!(arguments.args.first(), Some(GenericArgument::Type(_)))
            {
                arguments.args.insert(0, syn::parse_quote!('_));
            }
        }
        _ => {}
    }
}

pub(super) struct ParsedArgument {
    pub(super) rust_name: Ident,
    pub(super) is_wild: bool,
    pub(super) ty: Type,
    pub(super) options: ParsedArgumentOptions,
}

/// A single normalized execution capability. Its variants make incompatible
/// mode/context combinations unrepresentable after semantic analysis.
pub(super) enum ExecutionSpec {
    MainThread {
        context_ty: Option<ValidatedContext>,
    },
    ThreadSafe {
        context_ty: Option<ValidatedContext>,
    },
    MacroSheet {
        context_ty: Option<ValidatedContext>,
    },
    Async {
        context_ty: Option<ValidatedContext>,
    },
}

impl ExecutionSpec {
    pub(super) const fn kind(&self) -> xlfn_common::ExecutionKind {
        match self {
            Self::MainThread { .. } => xlfn_common::ExecutionKind::MainThread,
            Self::ThreadSafe { .. } => xlfn_common::ExecutionKind::ThreadSafe,
            Self::MacroSheet { .. } => xlfn_common::ExecutionKind::MacroSheet,
            Self::Async { .. } => xlfn_common::ExecutionKind::Async,
        }
    }

    pub(super) const fn is_async(&self) -> bool {
        matches!(self, Self::Async { .. })
    }

    pub(super) const fn is_macro_sheet(&self) -> bool {
        matches!(self, Self::MacroSheet { .. })
    }

    pub(super) fn context_type(&self) -> Option<&Type> {
        self.context().map(ValidatedContext::ty)
    }

    pub(super) fn context(&self) -> Option<&ValidatedContext> {
        match self {
            Self::MainThread { context_ty }
            | Self::ThreadSafe { context_ty }
            | Self::MacroSheet { context_ty }
            | Self::Async { context_ty } => context_ty.as_ref(),
        }
    }
}

/// The semantic action for blank or missing input.
#[derive(Clone)]
pub(super) enum PresenceAction {
    Convert,
    Error,
    Default(Expr),
}

impl PresenceAction {
    pub(super) const fn requires_presence_check(&self) -> bool {
        !matches!(self, Self::Convert)
    }
}

/// A conversion is either an ordinary Excel value conversion with normalized
/// presence actions, a raw reference conversion, or an async-scoped handle
/// lease conversion.
pub(super) enum ArgumentConversion {
    Value(Box<ValueConversion>),
    Native(NativeValueAbi),
    Reference,
    NumericMatrix,
    HandleLease { object: Box<Type> },
}

/// Only native value representations supported by the generated conversion API.
#[derive(Clone, Copy)]
pub(super) enum NativeValueAbi {
    Float64,
    Boolean16,
    Integer32,
    BorrowedUtf16,
    OwnedUtf16,
}

impl NativeValueAbi {
    pub(super) const fn abi(self) -> xlfn_common::ArgumentAbi {
        use xlfn_common::ArgumentAbi;
        match self {
            Self::Float64 => ArgumentAbi::Float64,
            Self::Boolean16 => ArgumentAbi::Boolean16,
            Self::Integer32 => ArgumentAbi::Integer32,
            Self::BorrowedUtf16 | Self::OwnedUtf16 => ArgumentAbi::CountedUtf16,
        }
    }
    pub(super) const fn method_suffix(self) -> &'static str {
        match self {
            Self::Float64 => "f64",
            Self::Boolean16 => "bool",
            Self::Integer32 => "i32",
            Self::BorrowedUtf16 => "xl_str",
            Self::OwnedUtf16 => "xl_string",
        }
    }
}

pub(super) struct ValueConversion {
    pub(super) blank: PresenceAction,
    pub(super) missing: PresenceAction,
}

impl ArgumentConversion {
    pub(super) const fn abi(&self) -> xlfn_common::ArgumentAbi {
        use xlfn_common::ArgumentAbi;
        match self {
            Self::Value(_) | Self::HandleLease { .. } => ArgumentAbi::Value12,
            Self::Native(native) => native.abi(),
            Self::Reference => ArgumentAbi::Reference12,
            Self::NumericMatrix => ArgumentAbi::NumericArray12,
        }
    }
    pub(super) const fn is_reference(&self) -> bool {
        matches!(self, Self::Reference)
    }

    pub(super) const fn is_handle_lease(&self) -> bool {
        matches!(self, Self::HandleLease { .. })
    }

    pub(super) fn checked_presence(&self) -> Option<&ValueConversion> {
        match self {
            Self::Value(value)
                if value.blank.requires_presence_check()
                    || value.missing.requires_presence_check() =>
            {
                Some(value)
            }
            _ => None,
        }
    }
}

/// A validated UDF argument. No raw policy strings remain here.
pub(super) struct ArgumentSpec {
    pub(super) ty: Type,
    pub(super) excel_name: String,
    pub(super) description: String,
    pub(super) conversion: ArgumentConversion,
}

#[cfg(test)]
impl ArgumentSpec {
    pub(super) const fn abi(&self) -> xlfn_common::ArgumentAbi {
        self.conversion.abi()
    }
}

pub(super) struct UdfId(String);

impl UdfId {
    fn parse(value: String, span: &impl ToTokens) -> syn::Result<Self> {
        validate_export_id(&value, span)?;
        Ok(Self(value))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

pub(super) struct UdfMetadata {
    pub(super) id: UdfId,
    pub(super) excel_name: String,
    pub(super) category: String,
    pub(super) description: String,
    pub(super) help_topic: String,
}

/// The semantic meaning of one UDF, before generated identifiers are chosen.
pub(super) struct UdfSpec {
    data: UdfSpecData,
}
impl std::ops::Deref for UdfSpec {
    type Target = UdfSpecData;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}
/// Read-only view; it cannot itself authorize code generation.
pub(super) struct UdfSpecData {
    pub(super) function: UdfFunction,
    pub(super) metadata: UdfMetadata,
    pub(super) execution: ExecutionSpec,
    pub(super) arguments: Vec<ArgumentSpec>,
    pub(super) return_type: Type,
    pub(super) return_abi: xlfn_common::ReturnAbi,
    /// No `return_abi` option chose XLOPER12, so the resolved type is checked.
    pub(super) implicit_xloper12_return: bool,
    pub(super) handle_reuse: Option<bool>,
    pub(super) volatile: bool,
    pub(super) hidden: bool,
    pub(super) gating: Vec<Attribute>,
    pub(super) crate_path: Path,
}

pub(super) struct UdfSymbols {
    pub(super) export_ident: Ident,
    pub(super) descriptor_ident: Ident,
    pub(super) manifest_ident: Ident,
    pub(super) export_name_bytes: Vec<u8>,
}

pub(super) struct ArgumentPlan {
    pub(super) index: usize,
    pub(super) ty: Type,
    pub(super) excel_name: String,
    pub(super) description: String,
    pub(super) raw_ident: Ident,
    pub(super) local_ident: Ident,
    pub(super) conversion: ArgumentConversion,
}

impl ArgumentPlan {
    pub(super) const fn abi(&self) -> xlfn_common::ArgumentAbi {
        self.conversion.abi()
    }
}

/// Code-generation-oriented IR. It contains generated symbols, but still no
/// emitted tokens or semantic policy interpretation.
pub(super) struct UdfPlan {
    data: UdfPlanData,
}
impl std::ops::Deref for UdfPlan {
    type Target = UdfPlanData;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}
/// Read-only view; it cannot itself authorize code generation.
pub(super) struct UdfPlanData {
    pub(super) function: UdfFunction,
    pub(super) metadata: UdfMetadata,
    pub(super) execution: ExecutionSpec,
    pub(super) arguments: Vec<ArgumentPlan>,
    pub(super) return_type: Type,
    pub(super) return_abi: xlfn_common::ReturnAbi,
    /// No `return_abi` option chose XLOPER12, so the resolved type is checked.
    pub(super) implicit_xloper12_return: bool,
    pub(super) handle_reuse: Option<bool>,
    pub(super) volatile: bool,
    pub(super) hidden: bool,
    pub(super) gating: Vec<Attribute>,
    pub(super) crate_path: Path,
    pub(super) symbols: UdfSymbols,
}

/// Parse only syntax and remove macro-owned argument attributes from the item.
pub(super) fn parse_udf(
    attributes: TokenStream,
    mut function: UdfFunction,
) -> syn::Result<ParsedUdf> {
    let options = parse_function_options(attributes)?;
    let gating = extract_gating_attributes(&function.attrs)?;
    let mut context = None;
    let mut arguments = Vec::new();

    for (index, input) in function.sig.inputs.iter_mut().enumerate() {
        let FnArg::Typed(argument) = input else {
            continue;
        };

        let mut retained = Vec::new();
        let mut has_excel_arg = false;
        let mut explicit_context = None;
        let mut excel_arg_attribute = None;
        let mut argument_options = ParsedArgumentOptions::default();
        for attribute in std::mem::take(&mut argument.attrs) {
            if attribute.path().is_ident("cfg")
                || !extract_gating_attributes(std::slice::from_ref(&attribute))?.is_empty()
            {
                return Err(syn::Error::new_spanned(
                    attribute,
                    "Excel function parameters cannot be conditionally compiled; gate the entire function instead",
                ));
            }
            if contains_conditional_xlfn_param_attr(&attribute.meta)? {
                return Err(syn::Error::new_spanned(
                    attribute,
                    "Excel function parameters cannot conditionally apply excel_arg or excel_context; gate the entire function instead",
                ));
            }
            if attribute.path().is_ident("excel_context") {
                if explicit_context.is_some() {
                    return Err(syn::Error::new_spanned(
                        attribute,
                        "duplicate excel_context",
                    ));
                }
                let mode: syn::Ident = attribute.parse_args_with(syn::Ident::parse_any)?;
                explicit_context = Some(match mode.unraw().to_string().as_str() {
                    "main_thread" => ContextKind::MainThread,
                    "thread_safe" => ContextKind::ThreadSafe,
                    "macro_sheet" => ContextKind::MacroSheet,
                    "async" => ContextKind::Async,
                    _ => {
                        return Err(syn::Error::new_spanned(
                            mode,
                            "expected main_thread, thread_safe, macro_sheet, or async",
                        ));
                    }
                });
            } else if attribute.path().is_ident("excel_arg") {
                has_excel_arg = true;
                parse_argument_options(&attribute, &mut argument_options)?;
                excel_arg_attribute = Some(attribute);
            } else {
                retained.push(attribute);
            }
        }
        argument.attrs = retained;

        if let Some(kind) = explicit_context.or_else(|| recognize_context_type(&argument.ty)) {
            if !is_context_value_path(&argument.ty) {
                return Err(syn::Error::new_spanned(
                    &argument.ty,
                    "injected contexts must be passed by value",
                ));
            }
            if context_type_path(&argument.ty).is_some_and(|path| path.qself.is_some()) {
                return Err(syn::Error::new_spanned(
                    &argument.ty,
                    "injected contexts cannot use qualified associated type paths",
                ));
            }
            let addin = context_addin_type(&argument.ty)?.clone();
            if matches!(kind, ContextKind::Async) {
                normalize_async_context_lifetime(&mut argument.ty);
            }
            if context.is_some() {
                return Err(syn::Error::new_spanned(
                    argument,
                    "only one injected context parameter is allowed",
                ));
            }
            if index != 0 {
                return Err(syn::Error::new_spanned(
                    argument,
                    "an injected context must be the first argument",
                ));
            }
            if has_excel_arg {
                if let Some(attribute) = excel_arg_attribute {
                    argument.attrs.push(attribute);
                }
                return Err(syn::Error::new_spanned(
                    argument,
                    "injected contexts cannot use #[excel_arg(...)]",
                ));
            }
            context = Some(ParsedContext {
                kind,
                context: ValidatedContext {
                    ty: argument.ty.as_ref().clone(),
                    addin,
                },
            });
        } else {
            let (rust_name, is_wild) = match argument.pat.as_ref() {
                Pat::Ident(pattern) if pattern.by_ref.is_none() && pattern.subpat.is_none() => {
                    (pattern.ident.clone(), false)
                }
                Pat::Wild(wild) => (
                    syn::Ident::new(
                        &format!("__xlfn_arg_{}", arguments.len()),
                        wild.underscore_token.span,
                    ),
                    true,
                ),
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "Excel function arguments must use simple identifier patterns",
                    ));
                }
            };
            arguments.push(ParsedArgument {
                rust_name,
                is_wild,
                ty: argument.ty.as_ref().clone(),
                options: argument_options,
            });
        }
    }

    Ok(ParsedUdf {
        function,
        options,
        context,
        arguments,
        gating,
    })
}

/// Analyze all cross-field constraints and normalize raw options into semantic
/// enums. A successful result contains no contradictory execution or argument
/// policy state.
pub(super) fn analyze(parsed: ParsedUdf) -> syn::Result<UdfSpec> {
    let ParsedUdf {
        function,
        options,
        context,
        arguments,
        gating,
    } = parsed;

    if function.sig.constness.is_some()
        || matches!(function.sig.safety, syn::Safety::Unsafe(_))
        || function.sig.abi.is_some()
    {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "Excel functions must be ordinary safe Rust functions",
        ));
    }
    if function
        .sig
        .generics
        .params
        .iter()
        .any(|parameter| !matches!(parameter, syn::GenericParam::Lifetime(_)))
    {
        return Err(syn::Error::new_spanned(
            &function.sig.generics,
            "Excel functions cannot have type or const parameters",
        ));
    }
    if function.sig.generics.where_clause.is_some()
        || function
            .sig
            .generics
            .lifetimes()
            .any(|parameter| !parameter.bounds.is_empty())
    {
        return Err(syn::Error::new_spanned(
            &function.sig.generics,
            "Excel function lifetime parameters cannot have bounds or a where clause",
        ));
    }
    if function.sig.variadic.is_some() {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "Excel functions cannot be variadic",
        ));
    }
    if function
        .sig
        .inputs
        .iter()
        .any(|input| matches!(input, FnArg::Receiver(_)))
    {
        return Err(syn::Error::new_spanned(
            &function.sig.inputs,
            "Excel functions must be free functions",
        ));
    }

    let execution = analyze_execution(&function, &options, context.as_ref())?;
    let function_ident = function.sig.ident.clone();
    let id = UdfId::parse(
        options
            .id
            .clone()
            .unwrap_or_else(|| function_ident.unraw().to_string()),
        &function_ident,
    )?;
    let excel_name = options
        .name
        .clone()
        .unwrap_or_else(|| function_ident.unraw().to_string());
    xlfn_common::validate_function_name(&excel_name).map_err(|error| {
        syn::Error::new_spanned(
            &function_ident,
            format!("invalid Excel function name: {error}"),
        )
    })?;

    let return_type = match &function.sig.output {
        syn::ReturnType::Default => syn::parse_quote!(()),
        syn::ReturnType::Type(_, ty) => ty.as_ref().clone(),
    };
    let crate_path = resolve_crate_path(options.krate.as_ref());
    let return_abi = analyze_return_abi(
        &return_type,
        options.return_abi.as_deref(),
        &execution,
        &crate_path,
    )?;
    let implicit_xloper12_return = options.return_abi.is_none()
        && !execution.is_async()
        && return_abi == xlfn_common::ReturnAbi::Value12;
    let strict_inputs = match options.input_semantics.as_deref() {
        None => false,
        Some("strict") => true,
        Some(_) => {
            return Err(syn::Error::new_spanned(
                &function.sig,
                "`input_semantics` must be `strict`",
            ));
        }
    };
    let handle_reuse = match options.handle_reuse.as_deref() {
        None => None,
        Some("inputs") => Some(true),
        Some("never") => Some(false),
        Some(_) => {
            return Err(syn::Error::new_spanned(
                &function.sig,
                "`handle_reuse` must be `inputs` or `never`",
            ));
        }
    };
    if handle_reuse.is_some()
        && (execution.is_async() || return_abi != xlfn_common::ReturnAbi::Value12)
    {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "`handle_reuse` requires a synchronous handle return using XLOPER12",
        ));
    }
    let arguments = analyze_arguments(arguments, &execution, &function, strict_inputs)?;
    let metadata = UdfMetadata {
        id,
        excel_name,
        category: options.category.clone().unwrap_or_default(),
        description: options
            .description
            .clone()
            .unwrap_or_else(|| doc_comment(&function.attrs)),
        help_topic: options.help_topic.clone().unwrap_or_default(),
    };
    validate_registration_category(metadata.category.as_str(), &function_ident)?;
    for (field, value) in [
        ("Excel function description", metadata.description.as_str()),
        ("Excel function help topic", metadata.help_topic.as_str()),
    ] {
        validate_registration_string(field, value, &function_ident)?;
    }

    Ok(UdfSpec {
        data: UdfSpecData {
            function,
            metadata,
            execution,
            arguments,
            return_type,
            return_abi,
            implicit_xloper12_return,
            handle_reuse,
            volatile: options.volatile,
            hidden: options.hidden,
            gating,
            crate_path,
        },
    })
}

fn analyze_return_abi(
    ty: &Type,
    requested: Option<&str>,
    execution: &ExecutionSpec,
    crate_path: &Path,
) -> syn::Result<xlfn_common::ReturnAbi> {
    use xlfn_common::ReturnAbi;
    match requested {
        Some("fp12") if execution.is_async() => Err(syn::Error::new_spanned(
            ty,
            "`return_abi = \"fp12\"` is only supported for synchronous Excel functions",
        )),
        // Rust's NumericReturn bound validates the resolved type, including
        // numeric aliases that syntax alone cannot recognize.
        Some("fp12") => Ok(ReturnAbi::NumericArray12),
        Some("xloper12") => Ok(ReturnAbi::Value12),
        Some(_) => Err(syn::Error::new_spanned(
            ty,
            "`return_abi` must be \"xloper12\" or \"fp12\"",
        )),
        None if execution.is_async() => Ok(ReturnAbi::Value12),
        None if is_numeric_array_return(ty, crate_path) => Ok(ReturnAbi::NumericArray12),
        None => Ok(ReturnAbi::Value12),
    }
}

/// Ordinary containers and aliases keep Q semantics. Only the dedicated
/// numeric output type opts into FP12, including when wrapped in Result.
fn is_numeric_array_return(ty: &Type, crate_path: &Path) -> bool {
    match ty {
        Type::Paren(paren) => return is_numeric_array_return(&paren.elem, crate_path),
        Type::Group(group) => return is_numeric_array_return(&group.elem, crate_path),
        _ => {}
    }
    let Type::Path(path) = ty else {
        return false;
    };
    if path.qself.is_some() {
        return false;
    }
    let Some(segment) = path.path.segments.last() else {
        return false;
    };
    let name = segment.ident.to_string();
    let prefix = path
        .path
        .segments
        .iter()
        .take(path.path.segments.len() - 1)
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>()
        .join("::");
    let framework = crate_path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>()
        .join("::");
    let framework_path = |modules: &[&str]| {
        prefix.is_empty()
            || modules.iter().any(|module| {
                prefix
                    == if module.is_empty() {
                        framework.clone()
                    } else {
                        format!("{framework}::{module}")
                    }
            })
    };
    let arguments = match &segment.arguments {
        PathArguments::None => None,
        PathArguments::AngleBracketed(arguments) => Some(&arguments.args),
        _ => return false,
    };
    match name.as_str() {
        "NumericArrayOutput" if framework_path(&["output"]) => arguments.is_none(),
        "XllResult" | "UdfResult" if framework_path(&["", "error", "prelude"]) => {
            let Some(arguments) = arguments else {
                return false;
            };
            arguments.len() == 1
                && matches!(arguments.first(), Some(GenericArgument::Type(inner))
                    if is_numeric_array_return(inner, crate_path))
        }
        "Result" if matches!(prefix.as_str(), "" | "std::result" | "core::result") => {
            let Some(arguments) = arguments else {
                return false;
            };
            arguments.len() == 2
                && matches!(arguments.first(), Some(GenericArgument::Type(inner))
                    if is_numeric_array_return(inner, crate_path))
        }
        _ => false,
    }
}

fn analyze_execution(
    function: &UdfFunction,
    options: &ParsedFunctionOptions,
    context: Option<&ParsedContext>,
) -> syn::Result<ExecutionSpec> {
    let is_async = function.sig.asyncness.is_some();
    let context_kind = context.map(|context| context.kind);
    if context_kind.is_some() && (options.thread_safe || options.macro_sheet) {
        return Err(syn::Error::new_spanned(
            &function.sig.inputs,
            "thread_safe and macro_sheet cannot be combined with an injected context",
        ));
    }
    if is_async && context_kind.is_some() && !matches!(context_kind, Some(ContextKind::Async)) {
        return Err(syn::Error::new_spanned(
            &function.sig.inputs,
            "an async Excel function can only inject AsyncContext",
        ));
    }
    if !is_async && matches!(context_kind, Some(ContextKind::Async)) {
        return Err(syn::Error::new_spanned(
            &function.sig.inputs,
            "AsyncContext can only be injected by an async Excel function",
        ));
    }
    let quote = char::from(96);
    if options.macro_sheet && options.thread_safe {
        return Err(syn::Error::new_spanned(
            &function.sig,
            format!("a macro-sheet function cannot be marked {quote}thread_safe{quote}"),
        ));
    }
    if options.macro_sheet && is_async {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "an async Excel function cannot be a macro-sheet function",
        ));
    }
    if options.thread_safe && is_async {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "an async Excel function cannot be marked thread_safe",
        ));
    }
    let context_ty = context.map(|context| context.context.clone());
    Ok(if is_async {
        ExecutionSpec::Async { context_ty }
    } else if options.macro_sheet || matches!(context_kind, Some(ContextKind::MacroSheet)) {
        ExecutionSpec::MacroSheet { context_ty }
    } else if options.thread_safe || matches!(context_kind, Some(ContextKind::ThreadSafe)) {
        ExecutionSpec::ThreadSafe { context_ty }
    } else {
        ExecutionSpec::MainThread { context_ty }
    })
}

fn analyze_arguments(
    arguments: Vec<ParsedArgument>,
    execution: &ExecutionSpec,
    function: &UdfFunction,
    strict_inputs: bool,
) -> syn::Result<Vec<ArgumentSpec>> {
    let maximum_visible = xlfn_common::max_excel_function_arguments(execution.kind());
    if arguments.len() > maximum_visible {
        return Err(syn::Error::new_spanned(
            &function.sig.inputs,
            format!("Excel functions support at most {maximum_visible} arguments"),
        ));
    }

    let mut analyzed = Vec::with_capacity(arguments.len());
    for (argument_position, argument) in arguments.into_iter().enumerate() {
        if execution.is_async() && is_borrowed_string(&argument.ty) {
            return Err(syn::Error::new_spanned(
                &argument.ty,
                "&XlStr borrows the current Excel call and is only supported by synchronous functions; use XlString for async arguments",
            ));
        }
        let excel_name = argument.options.name.clone().unwrap_or_else(|| {
            if argument.is_wild {
                format!("arg{}", argument_position + 1)
            } else {
                argument.rust_name.unraw().to_string()
            }
        });
        if xlfn_common::validate_argument_name(&excel_name).is_err() {
            return Err(syn::Error::new_spanned(
                &function.sig.inputs,
                "Excel argument names must be non-empty counted strings without comma, NUL, CR, or LF",
            ));
        }

        let conversion = if parse_numeric_matrix_type(&argument.ty)? {
            if execution.is_async() {
                return Err(syn::Error::new_spanned(
                    &argument.ty,
                    "NumericMatrixRef borrows Excel's numeric array and is only supported by synchronous functions",
                ));
            }
            if argument.options.reference
                || argument.options.strict
                || argument.options.default.is_some()
                || argument.options.blank.is_some()
                || argument.options.missing.is_some()
            {
                return Err(syn::Error::new_spanned(
                    &function.sig.inputs,
                    "NumericMatrixRef uses Excel's numeric coercion and cannot use reference, strict, blank, missing, or default policies",
                ));
            }
            ArgumentConversion::NumericMatrix
        } else if let Some(object) = parse_handle_lease_type(&argument.ty)? {
            if !execution.is_async() {
                return Err(syn::Error::new_spanned(
                    &argument.ty,
                    "HandleLease arguments are only supported by async Excel functions",
                ));
            }
            if argument.options.reference
                || argument.options.strict
                || argument.options.default.is_some()
                || argument.options.blank.is_some()
                || argument.options.missing.is_some()
            {
                return Err(syn::Error::new_spanned(
                    &function.sig.inputs,
                    "HandleLease arguments cannot use reference, strict, blank, missing, or default policies",
                ));
            }
            ArgumentConversion::HandleLease {
                object: Box::new(object),
            }
        } else if argument.options.reference {
            if argument.options.strict
                || argument.options.default.is_some()
                || argument.options.blank.is_some()
                || argument.options.missing.is_some()
            {
                return Err(syn::Error::new_spanned(
                    &function.sig.inputs,
                    "reference arguments cannot use strict, blank, missing, or default policies",
                ));
            }
            ArgumentConversion::Reference
        } else {
            let blank = analyze_presence(
                "blank",
                argument.options.blank.as_deref(),
                argument.options.default.as_ref(),
                &function.sig.inputs,
            )?;
            let missing = analyze_presence(
                "missing",
                argument
                    .options
                    .missing
                    .as_deref()
                    .or_else(|| argument.options.default.as_ref().map(|_| "default")),
                argument.options.default.as_ref(),
                &function.sig.inputs,
            )?;
            let quote = char::from(96);
            let double_quote = char::from(34);
            if argument.options.default.is_some()
                && !matches!(blank, PresenceAction::Default(_))
                && !matches!(missing, PresenceAction::Default(_))
            {
                return Err(syn::Error::new_spanned(
                    &function.sig.inputs,
                    format!(
                        "{quote}default = ...{quote} requires {quote}blank = {quoted_default}{quote} or {quote}missing = {quoted_default}{quote}",
                        quoted_default = format!("{double_quote}default{double_quote}"),
                    ),
                ));
            }
            ArgumentConversion::Value(Box::new(ValueConversion { blank, missing }))
        };

        let conversion = if let Some(native) = &argument.options.native {
            if !matches!(conversion, ArgumentConversion::Value(_))
                || strict_inputs
                || argument.options.strict
                || argument.options.default.is_some()
                || argument.options.blank.is_some()
                || argument.options.missing.is_some()
            {
                return Err(syn::Error::new_spanned(
                    &argument.ty,
                    "native arguments cannot combine strict, reference, specialized views, or presence policies",
                ));
            }
            let abi = match native.as_str() {
                "infer" => native_argument_abi(&argument.ty),
                "f64" => native_argument_abi(&syn::parse_quote!(f64)),
                "i32" => native_argument_abi(&syn::parse_quote!(i32)),
                "bool" => native_argument_abi(&syn::parse_quote!(bool)),
                "XlString" | "xl_string" => native_argument_abi(&syn::parse_quote!(XlString)),
                "XlStr" | "xl_str" => native_argument_abi(&syn::parse_quote!(&XlStr)),
                _ => None,
            }
            .ok_or_else(|| {
                syn::Error::new_spanned(
                    &argument.ty,
                    "specify native = f64, i32, bool, XlString, or XlStr for an alias",
                )
            })?;
            if execution.is_async() && matches!(native.as_str(), "XlStr" | "xl_str") {
                return Err(syn::Error::new_spanned(
                    &argument.ty,
                    "native XlStr requires a synchronous function",
                ));
            }
            ArgumentConversion::Native(abi)
        } else {
            conversion
        };
        let description = argument.options.description.unwrap_or_default();
        validate_registration_string(
            "Excel argument description",
            &description,
            &function.sig.inputs,
        )?;
        analyzed.push(ArgumentSpec {
            ty: argument.ty,
            excel_name,
            description,
            conversion,
        });
    }

    let has_reference = analyzed
        .iter()
        .any(|argument| argument.conversion.is_reference());
    if has_reference && execution.is_async() {
        return Err(syn::Error::new_spanned(
            &function.sig.inputs,
            "an async Excel function cannot accept reference arguments",
        ));
    }
    if has_reference && !execution.is_macro_sheet() {
        return Err(syn::Error::new_spanned(
            &function.sig.inputs,
            "a reference argument requires `macro_sheet` or MacroSheetContext",
        ));
    }

    let argument_names = analyzed
        .iter()
        .map(|argument| argument.excel_name.as_str())
        .collect::<Vec<_>>();
    if xlfn_common::validate_argument_names(&argument_names).is_err() {
        return Err(syn::Error::new_spanned(
            &function.sig.inputs,
            "combined Excel argument names exceed the 32,767 UTF-16 unit counted-string limit",
        ));
    }

    Ok(analyzed)
}

const XL_TEXT_PREFIXES: &[&str] = &[
    "xlfn",
    "xlfn::prelude",
    "xlfn::text",
    "xlfn::value",
    "xlfn_common",
    "xlfn_common::text",
];

/// Only recognized standard scalar spellings select a native ABI. In particular,
/// aliases and user-defined qualified types keep their FromExcel contract.
fn native_argument_abi(ty: &Type) -> Option<NativeValueAbi> {
    match ty {
        Type::Paren(paren) => native_argument_abi(&paren.elem),
        Type::Group(group) => native_argument_abi(&group.elem),
        Type::Reference(reference) if reference.mutability.is_none() => {
            if is_standard_path(&reference.elem, "XlStr", XL_TEXT_PREFIXES) {
                Some(NativeValueAbi::BorrowedUtf16)
            } else {
                None
            }
        }
        _ if is_standard_path(ty, "f64", &["core::primitive", "std::primitive"]) => {
            Some(NativeValueAbi::Float64)
        }
        _ if is_standard_path(ty, "bool", &["core::primitive", "std::primitive"]) => {
            Some(NativeValueAbi::Boolean16)
        }
        _ if is_standard_path(ty, "i32", &["core::primitive", "std::primitive"]) => {
            Some(NativeValueAbi::Integer32)
        }
        _ if is_standard_path(ty, "XlString", XL_TEXT_PREFIXES) => Some(NativeValueAbi::OwnedUtf16),
        _ => None,
    }
}

fn is_standard_path(ty: &Type, name: &str, prefixes: &[&str]) -> bool {
    let Type::Path(path) = ty else {
        return false;
    };
    if path.qself.is_some()
        || path
            .path
            .segments
            .iter()
            .any(|segment| !matches!(segment.arguments, PathArguments::None))
    {
        return false;
    }
    let spelling = path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>()
        .join("::");
    spelling == name
        || prefixes
            .iter()
            .any(|prefix| spelling == format!("{prefix}::{name}"))
}

pub(super) fn is_borrowed_string(ty: &Type) -> bool {
    match ty {
        Type::Paren(paren) => is_borrowed_string(&paren.elem),
        Type::Group(group) => is_borrowed_string(&group.elem),
        Type::Reference(reference) => {
            reference.mutability.is_none()
                && is_standard_path(&reference.elem, "XlStr", XL_TEXT_PREFIXES)
        }
        _ => false,
    }
}

/// Recognizes the framework's two-parameter generation-scoped handle lease
/// syntax without making the proc macro depend on the user's import path.
fn parse_handle_lease_type(ty: &Type) -> syn::Result<Option<Type>> {
    let Some(path) = context_type_path(ty) else {
        return Ok(None);
    };
    let Some(segment) = path.path.segments.last() else {
        return Ok(None);
    };
    if segment.ident.unraw() != "HandleLease" {
        return Ok(None);
    }
    if !is_context_value_path(ty) {
        return Err(syn::Error::new_spanned(
            ty,
            "HandleLease must be passed by value",
        ));
    }
    if path.qself.is_some() {
        return Err(syn::Error::new_spanned(
            ty,
            "HandleLease cannot use qualified associated type paths",
        ));
    }

    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return Err(syn::Error::new_spanned(
            ty,
            "HandleLease must specify a lifetime and payload type",
        ));
    };
    if arguments.args.len() != 2 {
        return Err(syn::Error::new_spanned(
            ty,
            "HandleLease must have the form HandleLease<'generation, T>",
        ));
    }
    let mut arguments = arguments.args.iter();
    let Some(GenericArgument::Lifetime(lifetime)) = arguments.next() else {
        return Err(syn::Error::new_spanned(
            ty,
            "HandleLease must specify its generation lifetime first",
        ));
    };
    if lifetime.ident == "static" {
        return Err(syn::Error::new_spanned(
            lifetime,
            "HandleLease cannot use the 'static lifetime",
        ));
    }
    let Some(GenericArgument::Type(object)) = arguments.next() else {
        return Err(syn::Error::new_spanned(
            ty,
            "HandleLease must specify an object payload type",
        ));
    };
    Ok(Some(object.clone()))
}

/// Numeric arrays borrow the current Excel call. Rust permits the lifetime
/// to be elided, but no other generic arguments or owning wrappers apply.
fn parse_numeric_matrix_type(ty: &Type) -> syn::Result<bool> {
    let Some(path) = context_type_path(ty) else {
        return Ok(false);
    };
    let Some(segment) = path.path.segments.last() else {
        return Ok(false);
    };
    if segment.ident.unraw() != "NumericMatrixRef" {
        return Ok(false);
    }
    if !is_context_value_path(ty) {
        return Err(syn::Error::new_spanned(
            ty,
            "NumericMatrixRef must be passed by value",
        ));
    }
    if path.qself.is_some() {
        return Err(syn::Error::new_spanned(
            ty,
            "NumericMatrixRef cannot use qualified associated type paths",
        ));
    }
    match &segment.arguments {
        PathArguments::None => Ok(true),
        PathArguments::AngleBracketed(arguments) if arguments.args.len() == 1 => {
            if let Some(GenericArgument::Lifetime(lifetime)) = arguments.args.first() {
                if lifetime.ident == "static" {
                    return Err(syn::Error::new_spanned(
                        lifetime,
                        "NumericMatrixRef cannot use the 'static lifetime",
                    ));
                }
                return Ok(true);
            }
            Err(syn::Error::new_spanned(
                ty,
                "NumericMatrixRef accepts only its call lifetime",
            ))
        }
        _ => Err(syn::Error::new_spanned(
            ty,
            "NumericMatrixRef accepts only its call lifetime",
        )),
    }
}

fn analyze_presence(
    name: &str,
    policy: Option<&str>,
    default: Option<&Expr>,
    span: &impl ToTokens,
) -> syn::Result<PresenceAction> {
    let quote = char::from(96);
    let double_quote = char::from(34);
    let quoted_default = format!("{double_quote}default{double_quote}");
    match policy {
        None | Some("convert") => Ok(PresenceAction::Convert),
        Some("default") => Ok(PresenceAction::Default(default.cloned().ok_or_else(|| {
            syn::Error::new_spanned(
                span,
                format!(
                    "{quote}{name} = {quoted_default}{quote} requires {quote}default = ...{quote}"
                ),
            )
        })?)),
        Some("error") => Ok(PresenceAction::Error),
        Some(_) => Err(syn::Error::new_spanned(
            span,
            format!(
                "{quote}{name}{quote} must be {quoted_default}, {quote}error{quote}, or {quote}convert{quote}"
            ),
        )),
    }
}

/// Lower validated semantics into the names and indexes consumed by the
/// emitter. This pass cannot fail because all user-facing validation is done
/// by analyze.
pub(super) fn lower(spec: UdfSpec) -> UdfPlan {
    let mut spec = spec.data;
    // The original Rust function keeps its named lifetime relationships. Its
    // generated ABI wrapper has no lifetime parameters: infer the call lifetime
    // in every copied type instead, and let the original invocation unify them.
    let mut lifetimes = WrapperLifetimes {
        parameters: spec
            .function
            .sig
            .generics
            .lifetimes()
            .map(|parameter| parameter.lifetime.ident.clone())
            .collect(),
        bound: Vec::new(),
    };
    lifetimes.visit_type_mut(&mut spec.return_type);
    let context = match &mut spec.execution {
        ExecutionSpec::MainThread { context_ty }
        | ExecutionSpec::ThreadSafe { context_ty }
        | ExecutionSpec::MacroSheet { context_ty }
        | ExecutionSpec::Async { context_ty } => context_ty,
    };
    if let Some(context) = context {
        lifetimes.visit_type_mut(&mut context.ty);
        lifetimes.visit_type_mut(&mut context.addin);
    }
    for argument in &mut spec.arguments {
        lifetimes.visit_type_mut(&mut argument.ty);
        match &mut argument.conversion {
            ArgumentConversion::HandleLease { object } => lifetimes.visit_type_mut(object),
            ArgumentConversion::Value(value) => {
                for action in [&mut value.blank, &mut value.missing] {
                    if let PresenceAction::Default(expression) = action {
                        lifetimes.visit_expr_mut(expression);
                    }
                }
            }
            _ => {}
        }
    }
    let udf_id = spec.metadata.id.as_str();
    let symbols = UdfSymbols {
        export_ident: format_ident!("xll_{udf_id}"),
        descriptor_ident: format_ident!("__XLFN_DESCRIPTOR_{udf_id}"),
        manifest_ident: format_ident!("__XLFN_EXP_{udf_id}"),
        export_name_bytes: format!("xll_{udf_id}\0").into_bytes(),
    };
    let arguments = spec
        .arguments
        .into_iter()
        .enumerate()
        .map(|(index, argument)| ArgumentPlan {
            index,
            ty: argument.ty,
            excel_name: argument.excel_name,
            description: argument.description,
            raw_ident: format_ident!("__raw_{index}", span = proc_macro2::Span::mixed_site()),
            local_ident: format_ident!(
                "__argument_{index}",
                span = proc_macro2::Span::mixed_site()
            ),
            conversion: argument.conversion,
        })
        .collect();

    UdfPlan {
        data: UdfPlanData {
            function: spec.function,
            metadata: spec.metadata,
            execution: spec.execution,
            arguments,
            return_type: spec.return_type,
            return_abi: spec.return_abi,
            implicit_xloper12_return: spec.implicit_xloper12_return,
            handle_reuse: spec.handle_reuse,
            volatile: spec.volatile,
            hidden: spec.hidden,
            gating: spec.gating,
            crate_path: spec.crate_path,
            symbols,
        },
    }
}

/// Rewrite only references to the UDF's free lifetime parameters. Higher-ranked
/// binders belong to their own scope, and explicit `'static` stays explicit.
struct WrapperLifetimes {
    parameters: Vec<Ident>,
    bound: Vec<Ident>,
}

impl WrapperLifetimes {
    fn push_bound(&mut self, lifetimes: Option<&syn::BoundLifetimes>) -> usize {
        let previous = self.bound.len();
        if let Some(lifetimes) = lifetimes {
            self.bound.extend(
                lifetimes
                    .lifetimes
                    .iter()
                    .filter_map(|parameter| match parameter {
                        syn::GenericParam::Lifetime(parameter) => {
                            Some(parameter.lifetime.ident.clone())
                        }
                        _ => None,
                    }),
            );
        }
        previous
    }
}

impl VisitMut for WrapperLifetimes {
    fn visit_lifetime_mut(&mut self, lifetime: &mut syn::Lifetime) {
        if self.parameters.contains(&lifetime.ident) && !self.bound.contains(&lifetime.ident) {
            lifetime.ident = Ident::new("_", lifetime.ident.span());
        }
    }

    fn visit_type_fn_ptr_mut(&mut self, ty: &mut syn::TypeFnPtr) {
        let previous = self.push_bound(ty.lifetimes.as_ref());
        syn::visit_mut::visit_type_fn_ptr_mut(self, ty);
        self.bound.truncate(previous);
    }

    fn visit_trait_bound_mut(&mut self, bound: &mut syn::TraitBound) {
        let previous = self.push_bound(bound.lifetimes.as_ref());
        syn::visit_mut::visit_trait_bound_mut(self, bound);
        self.bound.truncate(previous);
    }

    fn visit_expr_closure_mut(&mut self, closure: &mut syn::ExprClosure) {
        let previous = self.push_bound(closure.lifetimes.as_ref());
        syn::visit_mut::visit_expr_closure_mut(self, closure);
        self.bound.truncate(previous);
    }

    fn visit_item_mut(&mut self, _item: &mut syn::Item) {
        // Nested items in a default expression cannot capture the UDF's
        // parameters, and declare any lifetimes in an independent scope.
    }

    fn visit_label_mut(&mut self, _label: &mut syn::Label) {}

    fn visit_expr_break_mut(&mut self, expression: &mut syn::ExprBreak) {
        if let Some(value) = &mut expression.expr {
            self.visit_expr_mut(value);
        }
    }

    fn visit_expr_continue_mut(&mut self, _expression: &mut syn::ExprContinue) {}

    fn visit_bound_lifetimes_mut(&mut self, lifetimes: &mut syn::BoundLifetimes) {
        // A binder declares names; those declarations must never become `'_`.
        for parameter in &mut lifetimes.lifetimes {
            if let syn::GenericParam::Lifetime(parameter) = parameter {
                for bound in &mut parameter.bounds {
                    self.visit_lifetime_mut(bound);
                }
            }
        }
    }
}

#[cfg(test)]
mod lifetime_tests {
    use super::*;

    fn wrapper_lifetimes() -> WrapperLifetimes {
        WrapperLifetimes {
            parameters: vec![syn::parse_quote!(call)],
            bound: Vec::new(),
        }
    }

    #[test]
    fn higher_ranked_binders_and_static_are_not_rewritten() {
        let mut ty: Type = syn::parse_quote!((
            for<'call> fn(&'call str) -> &'call str,
            &'call str,
            &'static str,
            Box<dyn for<'call> Trait<'call> + 'call>,
        ));
        wrapper_lifetimes().visit_type_mut(&mut ty);
        let expected: Type = syn::parse_quote!((
            for<'call> fn(&'call str) -> &'call str,
            &'_ str,
            &'static str,
            Box<dyn for<'call> Trait<'call> + '_>,
        ));
        assert_eq!(
            ty.to_token_stream().to_string(),
            expected.to_token_stream().to_string()
        );
    }

    #[test]
    fn default_types_are_rewritten_without_changing_labels_or_nested_items() {
        let mut expression: Expr = syn::parse_quote!({
            fn nested<'call>(value: &'call str) -> &'call str {
                value
            }
            'call: loop {
                if false {
                    continue 'call;
                }
                break 'call nested(identity::<&'call str>("fallback"));
            }
        });
        wrapper_lifetimes().visit_expr_mut(&mut expression);
        let expected: Expr = syn::parse_quote!({
            fn nested<'call>(value: &'call str) -> &'call str {
                value
            }
            'call: loop {
                if false {
                    continue 'call;
                }
                break 'call nested(identity::<&'_ str>("fallback"));
            }
        });
        assert_eq!(
            expression.to_token_stream().to_string(),
            expected.to_token_stream().to_string(),
        );
    }
}
