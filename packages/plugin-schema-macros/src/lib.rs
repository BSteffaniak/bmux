//! Compile-time BPDL bindings, dependency-owned schema exports, and plugin
//! manifests generated from BPDL worlds.
//!
//! File sources are relative to the invoking crate's manifest directory.
//! Cross-crate imports should use a dependency's exported schema macro:
//!
//! ```ignore
//! bmux_plugin_schema_macros::schema! {
//!     source: "bpdl/my-plugin.bpdl",
//!     export: export_schema,
//!     imports: {
//!         windows: {
//!             schema: ::bmux_tabs_plugin_api::export_schema,
//!             crate_path: ::bmux_tabs_plugin_api,
//!         },
//!     },
//! }
//! ```
//!
//! A plugin whose package (its `world` and `component`) lives in its own
//! crate adds `manifest: true` to `schema!`. A plugin whose package lives in
//! a contract crate generates its manifest with [`plugin_manifest!`]. Both
//! emit `PLUGIN_ID`, `PLUGIN_MANIFEST` (the complete manifest TOML the host
//! reads without running plugin code, generated from BPDL and the invoking
//! crate's Cargo version) and a `provides` module re-exporting exactly the
//! provided interfaces, so typed route tables can only name declared routes.
//! There is no hand-written manifest input: every key comes from BPDL.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]

extern crate proc_macro;

use std::collections::BTreeMap;
use std::path::PathBuf;

use bmux_plugin_schema::codegen_rust::{ImportInfo, ImportMap};
use switchy_macro_toolkit::{
    Cursor, Delimiter, Error, Ident, Literal, Result, Span, TokenStream, TokenTree, lex, tokens,
};

/// An expansion, or why it failed (reported as `compile_error!` at the invocation).
type Expansion = std::result::Result<TokenStream, String>;

/// Parse the macro input with `parse` (a syntax error is reported at the offending input),
/// then expand it.
fn expand_with<T>(
    input: proc_macro::TokenStream,
    parse: impl FnOnce(&TokenStream) -> Result<T>,
    expand: impl FnOnce(T) -> Expansion,
) -> proc_macro::TokenStream {
    let input = TokenStream::from(input);
    match parse(&input) {
        Ok(parsed) => result_tokens(expand(parsed)),
        Err(error) => error.to_compile_error(),
    }
    .into()
}

fn result_tokens(result: Expansion) -> TokenStream {
    result.unwrap_or_else(|message| tokens!("compile_error!(#message);", message))
}

/// A failure to expand.
fn failed(message: impl std::fmt::Display) -> String {
    message.to_string()
}

/// Embed a BPDL file, optionally exporting its source for dependency consumers.
#[proc_macro]
pub fn schema(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand_with(
        input,
        |input| SchemaArgs::parse(&mut Cursor::new(input.trees())),
        expand,
    )
}

/// Generate a plugin manifest from a package that lives in a dependency (a
/// plugin API crate); the version is the invoking crate's Cargo version:
///
/// ```ignore
/// pub mod declaration {
///     bmux_plugin_schema_macros::plugin_manifest! {
///         package: {
///             schema: ::bmux_tabs_plugin_api::export_schema,
///             crate_path: ::bmux_tabs_plugin_api,
///         },
///     }
/// }
/// ```
#[proc_macro]
pub fn plugin_manifest(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand_with(
        input,
        |input| ManifestArgs::parse(input.trees()),
        |args| expand(args.0),
    )
}

/// Continue expansion after a dependency supplies its literal schema text.
/// This is an implementation detail of `schema!`, not a stable entry point.
#[doc(hidden)]
#[proc_macro]
pub fn __schema_import(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand_with(
        input,
        |input| Continuation::parse(input.trees()),
        schema_import,
    )
}

fn schema_import(continuation: Continuation) -> Expansion {
    let mut args = continuation.args;
    let Some(entry) = args.imports.get_mut(continuation.index) else {
        return Err(failed("invalid schema import continuation index"));
    };
    entry.source = ImportSource::Inline(continuation.source);
    expand_resolved(&args)
}

/// Continue expansion after a dependency supplies the root package text.
/// This is an implementation detail of `plugin_manifest!`.
#[doc(hidden)]
#[proc_macro]
pub fn __schema_package(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand_with(
        input,
        |input| Continuation::parse(input.trees()),
        schema_package,
    )
}

fn schema_package(continuation: Continuation) -> Expansion {
    let mut args = continuation.args;
    let Some(package) = args.package.as_mut() else {
        return Err(failed("package continuation without a package"));
    };
    package.provider = None;
    args.source = continuation.source;
    expand_resolved(&args)
}

/// Generate bindings from an inline BPDL literal without reading files.
#[proc_macro]
pub fn schema_inline(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand_with(input, inline_source, |source| schema_inline_tokens(&source))
}

/// `schema_inline!`'s one string literal.
fn inline_source(input: &TokenStream) -> Result<String> {
    let mut cursor = Cursor::new(input.trees());
    let (source, _) = cursor.expect_lit_str()?;
    cursor.expect_end()?;
    Ok(source)
}

fn schema_inline_tokens(source: &str) -> Expansion {
    let schema = bmux_plugin_schema::compile(source).map_err(failed)?;
    generated(
        &bmux_plugin_schema::codegen_rust::emit(&schema),
        "bmux_plugin_schema codegen",
    )
}

/// Generated source text as tokens.
fn generated(text: &str, what: &str) -> Expansion {
    lex(text).map_err(|err| failed(format!("{what} produced invalid Rust: {err}")))
}

fn literal(value: &str) -> Literal {
    Literal::string(value)
}

fn expand(mut args: SchemaArgs) -> Expansion {
    let root = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR")
            .map_err(|err| failed(format!("CARGO_MANIFEST_DIR not set: {err}")))?,
    );
    let mut tracking = TokenStream::new();
    let mut read = |source: &str| {
        let path = root.join(source);
        let text = std::fs::read_to_string(&path)
            .map_err(|err| failed(format!("failed to read `{}`: {err}", path.display())))?;
        let path = literal(&path.to_string_lossy());
        // File reads performed by a proc macro alone are not tracked by rustc.
        tracking.extend(tokens!("const _: &[u8] = include_bytes!(#path);", path));
        Ok::<_, String>(text)
    };
    if args.package.is_none() {
        args.source = read(&args.source)?;
    }
    for import in &mut args.imports {
        if let ImportSource::File(path) = &import.source {
            import.source = ImportSource::Inline(read(path)?);
        }
    }
    let generated = expand_resolved(&args)?;
    Ok(tokens!("#tracking #generated", tracking, generated))
}

fn expand_resolved(args: &SchemaArgs) -> Expansion {
    // Rust expands the provider macro before invoking our continuation, giving
    // us literal data without locating the dependency's source directory.
    if let Some(PackageRoot {
        provider: Some(provider),
        ..
    }) = &args.package
    {
        let args = args.to_tokens();
        return Ok(tokens!(
            "#provider! { ::bmux_plugin_schema_macros::__schema_package, { #args }, 0 }",
            provider,
            args,
        ));
    }
    for (index, import) in args.imports.iter().enumerate() {
        if let ImportSource::Dependency(provider) = &import.source {
            let args = args.to_tokens();
            return Ok(tokens!(
                "#provider! { ::bmux_plugin_schema_macros::__schema_import, { #args }, #index }",
                provider,
                args,
                index,
            ));
        }
    }

    let mut imports = ImportMap::new();
    let mut schemas = BTreeMap::new();
    for import in &args.imports {
        let ImportSource::Inline(source) = &import.source else {
            return Err(failed("unresolved file import in schema continuation"));
        };
        let schema = bmux_plugin_schema::compile(source)
            .map_err(|err| failed(format!("imported schema `{}` failed: {err}", import.alias)))?;
        let alias = import.alias.name.clone();
        schemas.insert(alias.clone(), schema.clone());
        imports.insert(
            alias,
            ImportInfo {
                crate_path: import.crate_path.compact_string(),
                schema,
            },
        );
    }
    let schema = if args.package.is_some() {
        // A dependency's package was validated by its own crate; its own
        // imports are not needed to read the world's interface surface.
        bmux_plugin_schema::compile(&args.source)
    } else {
        bmux_plugin_schema::compile_with_imports(&args.source, &schemas)
    }
    .map_err(failed)?;
    let generated = if args.package.is_some() {
        TokenStream::new()
    } else {
        self::generated(
            &bmux_plugin_schema::codegen_rust::emit_with_imports(&schema, &imports),
            "bmux_plugin_schema codegen",
        )?
    };
    let manifest = if args.manifest {
        manifest_tokens(args, &schema, &imports)?
    } else {
        TokenStream::new()
    };
    let export: TokenStream = args
        .export
        .iter()
        .map(|name| export_macro(name, &args.source))
        .collect();
    Ok(tokens!(
        "#export #generated #manifest",
        export,
        generated,
        manifest
    ))
}

/// The `export:` macro supplying `source` (this crate's BPDL text) to a dependent crate's
/// schema expansion.
fn export_macro(name: &Ident, source: &str) -> TokenStream {
    let source = literal(source);
    tokens!(
        "/// Supply this crate's BPDL source to a schema expansion callback.
        #[macro_export]
        macro_rules! #name {
            ($callback:path, { $($context:tt)* }, $index:literal) => {
                $callback! { { $($context)* } $index, #source }
            };
        }",
        name,
        source,
    )
}

/// The `provides` and `requires` re-exports of a package's worlds, and the descriptors of the
/// routable provided interfaces.
fn route_modules(
    package: &bmux_plugin_schema::ir::Package,
    set: &bmux_plugin_schema::ir::PackageSet,
    imports: &ImportMap,
    local_root: &TokenStream,
) -> std::result::Result<(TokenStream, TokenStream, Vec<TokenStream>), String> {
    let mut seen = BTreeMap::new();
    let mut reexports = TokenStream::new();
    let mut required_modules = BTreeMap::new();
    let mut requires = TokenStream::new();
    let mut descriptors = Vec::new();
    for world in &package.worlds {
        for item in &world.items {
            let (interface, seen, reexports) = match item {
                bmux_plugin_schema::ir::WorldItem::Provide { interface, .. } => {
                    (interface, &mut seen, &mut reexports)
                }
                bmux_plugin_schema::ir::WorldItem::Require { interface, .. } => {
                    (interface, &mut required_modules, &mut requires)
                }
                _ => continue,
            };
            let (owner, root) = match &interface.import {
                None => (package, local_root.clone()),
                Some(alias) => {
                    let owner = set
                        .imported(package, alias)
                        .ok_or_else(|| failed(format!("unresolved world import `{alias}`")))?;
                    let crate_path = parse_path(&imports[alias].crate_path)
                        .map_err(|err| format!("invalid crate path for `{alias}`: {err}"))?;
                    (owner, crate_path)
                }
            };
            let iface = owner
                .find_interface(&interface.name, interface.version)
                .ok_or_else(|| {
                    failed(format!(
                        "world names unknown interface `{}`",
                        interface.name
                    ))
                })?;
            let module = bmux_plugin_schema::codegen_rust::interface_module(owner, iface);
            if let Some(previous) = seen.insert(module.clone(), iface.wire_id()) {
                return Err(failed(format!(
                    "world interfaces `{previous}` and `{}` share the Rust module name `{module}`",
                    iface.wire_id()
                )));
            }
            let module = Ident::new(module, Span::call_site());
            reexports.extend(tokens!("pub use #root::#module;", root, module));
            let routable = iface
                .items
                .iter()
                .any(|item| !matches!(item, bmux_plugin_schema::ir::Item::Type(_)));
            if let bmux_plugin_schema::ir::WorldItem::Provide { capability, .. } = item
                && routable
            {
                if iface.capability.is_some() {
                    descriptors.push(tokens!("provides::#module::SERVICE_DESCRIPTOR", module));
                } else if iface.provider_scoped
                    && let Some(capability) = capability
                {
                    // The capability this world names for its provider.
                    let capability = literal(capability);
                    descriptors.push(tokens!(
                        "provides::#module::service_descriptor(::bmux_plugin_sdk::CapabilityId::from_static(#capability))",
                        module,
                        capability
                    ));
                }
            }
        }
    }
    Ok((reexports, requires, descriptors))
}

/// `PLUGIN_ID`, `PLUGIN_MANIFEST` and the `provides` route module.
fn manifest_tokens(
    args: &SchemaArgs,
    schema: &bmux_plugin_schema::ast::Schema,
    imports: &ImportMap,
) -> Expansion {
    let (package, set) = bmux_plugin_schema::canonical::package_set(schema, imports);
    // The implementing crate's release version: proc macros see the
    // invoking crate's Cargo environment.
    let release = bmux_plugin_schema::manifest::Release {
        version: std::env::var("CARGO_PKG_VERSION")
            .map_err(|err| failed(format!("CARGO_PKG_VERSION not set: {err}")))?,
    };
    let manifest = bmux_plugin_schema::manifest::generate(&set, &package, &release)
        .map_err(|err| failed(format!("plugin manifest generation failed: {err}")))?;
    let local_root = args
        .package
        .as_ref()
        .map_or_else(|| tokens!("super"), |package| package.crate_path.clone());
    let (reexports, requires, descriptors) = route_modules(&package, &set, imports, &local_root)?;
    let commands_root = args.package.as_ref().map_or_else(
        || "self".to_owned(),
        |package| package.crate_path.compact_string(),
    );
    let handlers = generated(
        &bmux_plugin_schema::codegen_rust::emit_command_handlers(
            &package,
            &manifest,
            &commands_root,
        )
        .map_err(|err| failed(format!("command handler generation failed: {err}")))?,
        "command handler codegen",
    )?;
    let id = literal(&package.id);
    let manifest = literal(&manifest);
    let doc = literal(&format!(
        " Complete manifest of `{}`, generated from its BPDL package.",
        package.id
    ));
    let descriptors = switchy_macro_toolkit::separated(&descriptors, ',');
    Ok(tokens!(
        "/// Plugin id declared by the BPDL package.
        pub const PLUGIN_ID: &str = #id;
        #[doc = #doc]
        pub const PLUGIN_MANIFEST: &str = #manifest;
        /// Generated descriptors (with contract identities) of the provided
        /// interfaces; `bmux_plugin_sdk::author::metadata` embeds them as the
        /// modeled-contract evidence hosts need to route checked frames.
        pub const SERVICE_CONTRACTS: &[::bmux_plugin_sdk::ServiceInterfaceDescriptor] = &[#descriptors];
        /// Interfaces this plugin provides. Typed route tables name endpoints
        /// through this module, so an undeclared route does not compile.
        pub mod provides {
            #reexports
        }
        /// Interfaces this plugin requires. Their generated clients
        /// (`requires::<interface>::v<N>::Client`) are reachable only here, so a
        /// call to an undeclared dependency does not compile.
        pub mod requires {
            #requires
        }
        #handlers",
        id,
        doc,
        manifest,
        descriptors,
        reexports,
        requires,
        handlers,
    ))
}

/// The trees of a path at the cursor: `[::] segment (:: segment)*`.
fn path_at(cursor: &mut Cursor<'_>) -> Result<TokenStream> {
    let start = *cursor;
    cursor.eat_op("::");
    loop {
        cursor.expect_any_ident()?;
        if !cursor.eat_op("::") {
            break;
        }
    }
    Ok(TokenStream::from(cursor.since(&start)))
}

/// A path written as text (`::bmux_tabs_plugin_api`).
fn parse_path(text: &str) -> Result<TokenStream> {
    let tokens = lex(text).map_err(|err| Error::new(Span::call_site(), err))?;
    let mut cursor = Cursor::new(tokens.trees());
    let path = path_at(&mut cursor)?;
    cursor.expect_end()?;
    Ok(path)
}

/// Read `, ` between entries, unless the entries are done.
fn entry_separator(cursor: &mut Cursor<'_>) -> Result<()> {
    if !cursor.is_empty() {
        cursor.expect_op(",")?;
    }
    Ok(())
}

/// Continuation payload: `{ args } index, "source"`.
struct Continuation {
    args: SchemaArgs,
    index: usize,
    source: String,
}

impl Continuation {
    fn parse(input: &[TokenTree]) -> Result<Self> {
        let mut cursor = Cursor::new(input);
        let content = cursor.expect_group(Delimiter::Brace)?;
        let args = SchemaArgs::parse(&mut Cursor::group(content))?;
        let index = cursor.expect_literal()?;
        let value = index
            .int_value::<usize>()
            .ok_or_else(|| Error::new(index.span, "expected integer literal"))?;
        let pending_package = matches!(
            &args.package,
            Some(PackageRoot {
                provider: Some(_),
                ..
            })
        );
        let pending_import = matches!(
            args.imports.get(value).map(|entry| &entry.source),
            Some(ImportSource::Dependency(_))
        );
        let valid = (pending_package && value == 0) || pending_import;
        if !valid {
            return Err(Error::new(
                index.span,
                "invalid schema import continuation index",
            ));
        }
        cursor.expect_op(",")?;
        let (source, _) = cursor.expect_lit_str()?;
        cursor.expect_end()?;
        Ok(Self {
            args,
            index: value,
            source,
        })
    }
}

struct SchemaArgs {
    /// A path before files are read; schema text afterwards. Empty while a
    /// dependency package is pending.
    source: String,
    export: Option<Ident>,
    /// Whether to generate `PLUGIN_MANIFEST` from the package.
    manifest: bool,
    /// Root package supplied by a dependency (`plugin_manifest!`). Present
    /// packages generate no bindings: the dependency already owns them.
    package: Option<PackageRoot>,
    imports: Vec<ImportEntry>,
}

struct PackageRoot {
    /// Export macro still to expand, or `None` once `source` holds the text.
    provider: Option<TokenStream>,
    crate_path: TokenStream,
}

impl SchemaArgs {
    /// The arguments as `schema!` input, for a continuation.
    fn to_tokens(&self) -> TokenStream {
        let source = literal(&self.source);
        let mut tokens = tokens!("source: #source,", source);
        if let Some(export) = &self.export {
            tokens.extend(tokens!("export: #export,", export));
        }
        if self.manifest {
            tokens.extend(tokens!("manifest: true,"));
        }
        if let Some(package) = &self.package {
            let crate_path = &package.crate_path;
            let schema = package
                .provider
                .as_ref()
                .map(|provider| tokens!("schema: #provider,", provider));
            tokens.extend(tokens!(
                "package: { #schema crate_path: #crate_path },",
                schema,
                crate_path
            ));
        }
        let imports: TokenStream = self
            .imports
            .iter()
            .map(|import| {
                let import = import.to_tokens();
                tokens!("#import,", import)
            })
            .collect();
        tokens.extend(tokens!("imports: { #imports }", imports));
        tokens
    }
}

enum ImportSource {
    File(String),
    Dependency(TokenStream),
    Inline(String),
}

struct ImportEntry {
    alias: Ident,
    source: ImportSource,
    crate_path: TokenStream,
}

impl ImportEntry {
    fn to_tokens(&self) -> TokenStream {
        let alias = &self.alias;
        let crate_path = &self.crate_path;
        let source = match &self.source {
            ImportSource::File(path) => {
                let path = literal(path);
                tokens!("source: #path", path)
            }
            ImportSource::Dependency(path) => tokens!("schema: #path", path),
            ImportSource::Inline(text) => {
                let text = literal(text);
                tokens!("inline: #text", text)
            }
        };
        tokens!(
            "#alias: { #source, crate_path: #crate_path }",
            alias,
            source,
            crate_path
        )
    }

    fn parse(cursor: &mut Cursor<'_>) -> Result<Self> {
        let alias = cursor.expect_ident()?.clone();
        cursor.expect_op(":")?;
        let mut body = Cursor::group(cursor.expect_group(Delimiter::Brace)?);
        let mut source = None;
        let mut crate_path = None;
        while !body.is_empty() {
            let field = body.expect_ident()?;
            body.expect_op(":")?;
            match field.name.as_str() {
                "source" | "schema" | "inline" => {
                    if source.is_some() {
                        return Err(Error::new(
                            field.span,
                            "specify exactly one of `source`, `schema`, or `inline`",
                        ));
                    }
                    source = Some(match field.name.as_str() {
                        "source" => ImportSource::File(body.expect_lit_str()?.0),
                        "schema" => ImportSource::Dependency(path_at(&mut body)?),
                        _ => ImportSource::Inline(body.expect_lit_str()?.0),
                    });
                }
                "crate_path" => {
                    if crate_path.is_some() {
                        return Err(Error::new(field.span, "duplicate `crate_path`"));
                    }
                    crate_path = Some(path_at(&mut body)?);
                }
                _ => {
                    return Err(Error::new(
                        field.span,
                        "expected `source`, `schema`, or `crate_path`",
                    ));
                }
            }
            entry_separator(&mut body)?;
        }
        Ok(Self {
            source: source
                .ok_or_else(|| Error::new(alias.span, "import requires `source` or `schema`"))?,
            crate_path: crate_path
                .ok_or_else(|| Error::new(alias.span, "import missing `crate_path` field"))?,
            alias,
        })
    }
}

impl PackageRoot {
    fn parse(cursor: &mut Cursor<'_>) -> Result<Self> {
        let group = cursor.expect_group(Delimiter::Brace)?;
        let mut body = Cursor::group(group);
        let mut provider = None;
        let mut crate_path = None;
        while !body.is_empty() {
            let field = body.expect_ident()?;
            body.expect_op(":")?;
            match field.name.as_str() {
                "schema" if provider.is_none() => provider = Some(path_at(&mut body)?),
                "crate_path" if crate_path.is_none() => crate_path = Some(path_at(&mut body)?),
                _ => {
                    return Err(Error::new(
                        field.span,
                        "expected one `schema` and one `crate_path`",
                    ));
                }
            }
            entry_separator(&mut body)?;
        }
        Ok(Self {
            provider,
            crate_path: crate_path
                .ok_or_else(|| Error::new(group.span, "package missing `crate_path`"))?,
        })
    }
}

fn parse_imports(cursor: &mut Cursor<'_>) -> Result<Vec<ImportEntry>> {
    let mut content = Cursor::group(cursor.expect_group(Delimiter::Brace)?);
    let mut entries: Vec<ImportEntry> = Vec::new();
    while !content.is_empty() {
        let entry = ImportEntry::parse(&mut content)?;
        if entries.iter().any(|previous| previous.alias == entry.alias) {
            return Err(Error::new(entry.alias.span, "duplicate import alias"));
        }
        entries.push(entry);
        entry_separator(&mut content)?;
    }
    Ok(entries)
}

impl SchemaArgs {
    fn parse(cursor: &mut Cursor<'_>) -> Result<Self> {
        let mut source = None;
        let mut export = None;
        let mut manifest = None;
        let mut package = None;
        let mut imports = None;
        while !cursor.is_empty() {
            let key = cursor.expect_ident()?;
            cursor.expect_op(":")?;
            match key.name.as_str() {
                "source" if source.is_none() => source = Some(cursor.expect_lit_str()?.0),
                "export" if export.is_none() => export = Some(cursor.expect_ident()?.clone()),
                "manifest" if manifest.is_none() => {
                    if cursor.peek().and_then(TokenTree::as_literal).is_some() {
                        return Err(Error::new(
                            key.span,
                            "`manifest:` takes `true`: the whole manifest is generated from BPDL (`component`, `cli-command`, world entries), not from a settings file",
                        ));
                    }
                    manifest = Some(if cursor.eat_keyword("true").is_some() {
                        true
                    } else {
                        cursor.expect_keyword("false")?;
                        false
                    });
                }
                // Internal: continuation state of `plugin_manifest!`.
                "package" if package.is_none() => package = Some(PackageRoot::parse(cursor)?),
                "imports" if imports.is_none() => imports = Some(parse_imports(cursor)?),
                _ => {
                    return Err(Error::new(
                        key.span,
                        "unknown or duplicate schema argument; expected `source`, `export`, `manifest`, or `imports`",
                    ));
                }
            }
            entry_separator(cursor)?;
        }
        Ok(Self {
            source: source.ok_or_else(|| cursor.error("schema! requires a `source:` field"))?,
            export,
            manifest: manifest.unwrap_or(false),
            package,
            imports: imports.unwrap_or_default(),
        })
    }
}

/// `plugin_manifest!` arguments, normalized into [`SchemaArgs`].
struct ManifestArgs(SchemaArgs);

impl ManifestArgs {
    fn parse(input: &[TokenTree]) -> Result<Self> {
        let mut cursor = Cursor::new(input);
        let mut package: Option<PackageRoot> = None;
        let mut imports = None;
        while !cursor.is_empty() {
            let key = cursor.expect_ident()?;
            cursor.expect_op(":")?;
            match key.name.as_str() {
                "package" if package.is_none() => {
                    let root = PackageRoot::parse(&mut cursor)?;
                    if root.provider.is_none() {
                        return Err(Error::new(
                            key.span,
                            "`package` requires `schema: <dependency export macro>`",
                        ));
                    }
                    package = Some(root);
                }
                "settings" => {
                    return Err(Error::new(
                        key.span,
                        "`settings:` is gone: declare the manifest in BPDL (`component`, `cli-command`, `keybinding` and world entries)",
                    ));
                }
                "imports" if imports.is_none() => imports = Some(parse_imports(&mut cursor)?),
                _ => {
                    return Err(Error::new(
                        key.span,
                        "unknown or duplicate argument; expected `package` or `imports`",
                    ));
                }
            }
            entry_separator(&mut cursor)?;
        }
        Ok(Self(SchemaArgs {
            source: String::new(),
            export: None,
            manifest: true,
            package: Some(
                package.ok_or_else(|| cursor.error("plugin_manifest! requires `package:`"))?,
            ),
            imports: imports.unwrap_or_default(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use switchy_macro_toolkit::testing::check_cases;

    use super::*;

    fn tokens_of(text: &str) -> TokenStream {
        lex(text).unwrap()
    }

    fn schema_args(text: &str) -> Result<SchemaArgs> {
        let tokens = tokens_of(text);
        SchemaArgs::parse(&mut Cursor::new(tokens.trees()))
    }

    fn manifest_args(text: &str) -> Result<ManifestArgs> {
        ManifestArgs::parse(tokens_of(text).trees())
    }

    #[test]
    fn parses_dependency_exports_and_multiple_imports() {
        let args = schema_args(
            r#"
            source: "schema.bpdl", export: export_schema,
            imports: {
                first: { schema: ::first::export_schema, crate_path: ::first },
                second: { source: "local.bpdl", crate_path: ::second },
            }
        "#,
        )
        .unwrap();
        assert_eq!(args.export.unwrap().name, "export_schema");
        assert_eq!(args.imports.len(), 2);
        assert!(matches!(
            args.imports[0].source,
            ImportSource::Dependency(_)
        ));
        assert!(matches!(args.imports[1].source, ImportSource::File(_)));
    }

    #[test]
    fn rejects_ambiguous_or_missing_sources() {
        for entry in [
            r#"source: "a.bpdl", schema: ::a::export_schema, crate_path: ::a"#,
            r#"schema: ::a::export_schema, source: "a.bpdl", crate_path: ::a"#,
            "crate_path: ::a",
            "schema: ::a::export_schema",
        ] {
            assert!(
                schema_args(&format!(
                    "source: \"s.bpdl\", imports: {{ a: {{ {entry} }} }}"
                ))
                .is_err(),
                "accepted invalid import: {entry}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_aliases_and_invalid_continuations() {
        assert!(
            schema_args(
                r#"
            source: "s.bpdl", imports: {
                a: { schema: ::a::export_schema, crate_path: ::a },
                a: { schema: ::a::export_schema, crate_path: ::a },
            }
        "#
            )
            .is_err()
        );
        assert!(
            Continuation::parse(
                tokens_of(r#"{ source: "plugin p version 1;" } 0, "plugin q version 1;""#).trees()
            )
            .is_err()
        );
    }

    #[test]
    fn plugin_manifest_args_round_trip_through_continuations() {
        let ManifestArgs(args) =
            manifest_args("package: { schema: ::api::export_schema, crate_path: ::api }").unwrap();
        assert!(args.package.as_ref().unwrap().provider.is_some());
        let tokens = args.to_tokens().to_string();
        let reparsed = schema_args(&tokens).unwrap();
        assert!(reparsed.manifest);
        assert!(reparsed.package.unwrap().provider.is_some());
        let continuation = Continuation::parse(
            tokens_of(&format!("{{ {tokens} }} 0, \"plugin p version 1;\"")).trees(),
        )
        .unwrap();
        assert_eq!(continuation.source, "plugin p version 1;");
        assert!(manifest_args("").is_err());
        assert!(manifest_args("package: { crate_path: ::api }").is_err());
    }

    #[test]
    fn continuations_read_the_index_through_its_macro_rules_fragment() {
        // The export macro passes `$index:literal`, which arrives in invisible delimiters.
        let mut input = tokens_of(
            r#"{ source: "", package: { schema: ::api::export_schema, crate_path: ::api }, imports: {} }"#,
        );
        input.push(switchy_macro_toolkit::Group::new(
            Delimiter::None,
            tokens_of("0"),
        ));
        input.extend(tokens_of(r#", "plugin p version 1;""#));
        let continuation = Continuation::parse(input.trees()).unwrap();
        assert_eq!(continuation.index, 0);
        assert_eq!(continuation.source, "plugin p version 1;");
    }

    #[test]
    fn hand_written_manifest_settings_are_rejected() {
        // The manifest is generated from BPDL alone; settings files cannot return.
        assert!(
            manifest_args(
                r#"package: { schema: ::api::export_schema, crate_path: ::api }, settings: "plugin.toml""#
            )
            .is_err()
        );
        assert!(schema_args(r#"source: "s.bpdl", manifest: "plugin.toml""#).is_err());
        assert!(
            schema_args(r#"source: "s.bpdl", manifest: true"#)
                .unwrap()
                .manifest
        );
    }

    /// Every expansion step of the `schema!` and `plugin_manifest!` invocations recorded in
    /// `tests/expansions` (from the `syn`-based implementation this crate had before) must
    /// expand to the same tokens. A case's settings name the invoking crate (relative to the
    /// repository) and its version, which the macros read from Cargo's environment.
    #[test]
    fn expansions_match_the_recorded_ones() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let repository = manifest_dir.parent().and_then(Path::parent).unwrap();
        let root = repository.to_string_lossy().into_owned();
        check_cases(
            &manifest_dir.join("tests/expansions"),
            |text| text.replace("@BMUX@", &root),
            |text| text.replace(&root, "@BMUX@"),
            |case| {
                let crate_dir =
                    repository.join(case.setting("crate").unwrap().trim_start_matches("bmux/"));
                // SAFETY: the expansion reads these from Cargo's environment, as rustc sets
                // it for a procedural macro; no other test in this crate reads them.
                unsafe {
                    std::env::set_var("CARGO_MANIFEST_DIR", &crate_dir);
                    std::env::set_var("CARGO_PKG_VERSION", case.setting("version").unwrap());
                }
                let input = case.input_tokens();
                let parsed = match case.setting("macro").unwrap() {
                    "schema" => schema_args_tokens(&input).map(expand),
                    "plugin_manifest" => {
                        ManifestArgs::parse(input.trees()).map(|args| expand(args.0))
                    }
                    "schema_inline" => {
                        inline_source(&input).map(|source| schema_inline_tokens(&source))
                    }
                    "__schema_import" => Continuation::parse(input.trees()).map(schema_import),
                    "__schema_package" => Continuation::parse(input.trees()).map(schema_package),
                    other => panic!("{}: unknown macro {other}", case.name),
                };
                parsed.map_or_else(|error| error.to_compile_error(), result_tokens)
            },
        );
    }

    fn schema_args_tokens(input: &TokenStream) -> Result<SchemaArgs> {
        SchemaArgs::parse(&mut Cursor::new(input.trees()))
    }
}
