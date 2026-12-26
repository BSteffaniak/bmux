//! Recursive-descent parser that produces [`crate::ast`] nodes from tokens.
//!
//! Top-level grammar (`///` documentation may precede every declaration):
//!
//! ```text
//! schema      := header import* capability* top-item*
//! header      := 'plugin' dotted 'version' INT ';'
//! import      := 'import' NAME '=' dotted ';'
//! capability  := 'capability' NAME '=' dotted ';'
//! top-item    := annotation* ( interface | world | command | contribute | extension-point
//!                            | component | cli-command | cli-help | cli-shared-namespace
//!                            | keybinding )
//! interface   := 'interface' NAME '{' (annotation* iface-item)* '}'
//! iface-item  := record | variant | enum | flags | resource | newtype | query | command | events
//! newtype     := 'newtype' NAME '=' type ';'
//! world       := 'world' NAME '{' world-item* '}'
//! world-item  := 'provide' iface-ref ['capability' dotted] ';'
//!              | 'provide' 'opaque' NAME ['@' INT] ':' kind 'capability' dotted ';'
//!              | 'provide' 'capability' dotted ';'
//!              | 'require' ['optional'] (iface-ref | 'capability' dotted) ';'
//!              | 'provide' 'feature' dotted ';'
//!              | 'provide' 'signal' NAME [STRING] ';'
//!              | 'require' ['optional'] 'plugin' dotted [STRING] ';'
//!              | 'publish' STRING ['state' | 'stream'] ['forward'] ';'
//!              | 'subscribe' STRING (',' STRING)* ';'
//! command     := 'command' NAME '(' params ')' ['title' STRING] ';'
//! contribute  := 'contribute' [NAME '.'] NAME '@' INT '{' (NAME ':' literal),* '}'
//! extension-point := 'extension-point' NAME 'version' INT
//!                    '{' 'data' '{' fields '}' ['interface' '{' operation* '}'] '}'
//! component   := 'component' '{' component-item* '}'
//! cli-command := 'cli-command' WORD STRING ( ';' | '{' cli-item* '}' )
//! cli-help    := 'cli-help' STRING '{' ('summary' STRING | 'order' INT | 'before' STRING) ';' ... '}'
//! cli-shared-namespace := 'cli-shared-namespace' WORD ';'
//! keybinding  := 'keybinding' NAME STRING '=' ( STRING | WORD [STRING] ) ';'
//! annotation  := '@' NAME ['(' (NAME | INT | STRING) ')']
//! field       := ( '@secret' | '@boxed' | '@default' ['(' literal ')'] )* NAME ':' type
//! ```
//!
//! `WORD` is an identifier or any keyword spelling; see `docs/bpdl-spec.md`
//! for the component and CLI statements.

use crate::{
    Error, Span,
    ast::{
        Access, CapabilityDecl, Contribution, DeliveryMode, Docs, EnumCase, EnumDef, EventsDecl,
        ExtensionOperation, ExtensionPoint, ExtensionPointRef, Field, FieldDefault, FlagDef,
        FlagsDef, Import, Interface, InterfaceItem, InterfaceRef, Literal, NewtypeDef, Operation,
        PluginCommand, PluginHeader, Primitive, RecordDef, ResourceDef, ResourceMethod,
        ResourceMethodKind, Schema, ServiceKindDecl, Stability, TypeRef, VariantCase, VariantDef,
        VariantTagging, World, WorldItem,
    },
    component::{
        ApiRange, CliArgument, CliArgumentKind, CliCommand, CliExecution, CliHelp, Component,
        ComponentRole, ExecutionClass, KeyAction, KeyScope, Keybinding, PluginSurface,
    },
    lexer::{Token, TokenKind},
};

/// Parse a token stream into a [`Schema`] AST.
///
/// # Errors
///
/// Returns [`Error::Parse`] if the tokens don't form a valid BPDL schema
/// (missing keyword, unexpected token, malformed operation signature,
/// etc.).
pub fn parse(tokens: &[Token]) -> Result<Schema, Error> {
    let mut parser = Parser { tokens, index: 0 };
    parser.parse_schema()
}

struct Parser<'a> {
    tokens: &'a [Token],
    index: usize,
}

/// One parsed `@name` or `@name(arg)` annotation.
#[derive(Debug, Clone)]
struct Annotation {
    name: String,
    arg: Option<AnnotationArg>,
    span: Span,
}

#[derive(Debug, Clone)]
enum AnnotationArg {
    Name(String),
    Int(u64),
    Str(String),
}

/// The annotations before a record or variant case field.
struct FieldAnnotations {
    secret: bool,
    boxed: bool,
    default: Option<FieldDefault>,
}

fn parse_error(span: Span, message: impl Into<String>) -> Error {
    Error::Parse {
        span,
        message: message.into(),
    }
}

impl Annotation {
    /// `@access(observe|input|manage|owner-local)`.
    fn access_arg(&self) -> Result<Access, Error> {
        match &self.arg {
            Some(AnnotationArg::Name(value)) => Access::parse(value).ok_or_else(|| {
                parse_error(
                    self.span,
                    format!(
                        "unknown access class `{value}` in `@access(...)`; expected `observe`, `input`, `manage`, or `owner-local`"
                    ),
                )
            }),
            _ => Err(parse_error(
                self.span,
                "expected access class in `@access(observe|input|manage|owner-local)`",
            )),
        }
    }

    /// The single `@access` among `annotations`, if any.
    fn single_access(annotations: &[Self]) -> Result<Option<Access>, Error> {
        let mut access = None;
        for annotation in annotations.iter().filter(|a| a.name == "access") {
            if access.replace(annotation.access_arg()?).is_some() {
                return Err(parse_error(
                    annotation.span,
                    "duplicate `@access` annotation",
                ));
            }
        }
        Ok(access)
    }

    fn int_arg(&self) -> Result<u32, Error> {
        match &self.arg {
            Some(AnnotationArg::Int(value)) => u32::try_from(*value).map_err(|_| {
                parse_error(self.span, format!("`@{}` value must fit in u32", self.name))
            }),
            _ => Err(parse_error(
                self.span,
                format!("`@{}` requires an integer argument", self.name),
            )),
        }
    }

    fn string_arg(&self) -> Result<String, Error> {
        match &self.arg {
            Some(AnnotationArg::Str(value)) if !value.is_empty() => Ok(value.clone()),
            _ => Err(parse_error(
                self.span,
                format!("`@{}` requires a non-empty string argument", self.name),
            )),
        }
    }

    fn name_arg(&self) -> Result<String, Error> {
        match &self.arg {
            Some(AnnotationArg::Name(value)) => Ok(value.clone()),
            _ => Err(parse_error(
                self.span,
                format!("`@{}` requires a name argument", self.name),
            )),
        }
    }
}

/// Split stability annotations from the rest, rejecting duplicates.
/// The version of `@interface-version(N)`: a positive `u32`.
fn interface_version_arg(annotation: &Annotation) -> Result<u32, Error> {
    let version = match &annotation.arg {
        Some(AnnotationArg::Int(value)) => u32::try_from(*value)
            .map_err(|_| parse_error(annotation.span, "interface version must fit in u32"))?,
        _ => {
            return Err(parse_error(
                annotation.span,
                "expected interface version integer in `@interface-version(N)`",
            ));
        }
    };
    if version == 0 {
        return Err(parse_error(
            annotation.span,
            "interface version must be greater than zero",
        ));
    }
    Ok(version)
}

/// Remove `@provider-scoped` from an interface's annotations; whether it was
/// present.
fn take_provider_scoped(annotations: &mut Vec<Annotation>) -> Result<bool, Error> {
    let mut found = false;
    for annotation in annotations.iter().filter(|a| a.name == "provider-scoped") {
        if annotation.arg.is_some() {
            return Err(parse_error(
                annotation.span,
                "`@provider-scoped` takes no argument",
            ));
        }
        if std::mem::replace(&mut found, true) {
            return Err(parse_error(
                annotation.span,
                "duplicate `@provider-scoped` annotation",
            ));
        }
    }
    annotations.retain(|annotation| annotation.name != "provider-scoped");
    Ok(found)
}

fn take_stability(annotations: &mut Vec<Annotation>) -> Result<Stability, Error> {
    let mut stability = Stability::default();
    let mut rest = Vec::new();
    for annotation in annotations.drain(..) {
        let duplicate = match annotation.name.as_str() {
            "since" => stability.since.replace(annotation.int_arg()?).is_some(),
            "deprecated" => stability
                .deprecated
                .replace(annotation.int_arg()?)
                .is_some(),
            "unstable" => stability.unstable.replace(annotation.name_arg()?).is_some(),
            _ => {
                rest.push(annotation);
                continue;
            }
        };
        if duplicate {
            return Err(parse_error(
                annotation.span,
                format!("duplicate `@{}` annotation", annotation.name),
            ));
        }
    }
    *annotations = rest;
    Ok(stability)
}

/// `@strict`: whether present (at most once, no argument).
fn strict_annotation(annotations: &[Annotation]) -> Result<bool, Error> {
    let mut strict = false;
    for annotation in annotations.iter().filter(|a| a.name == "strict") {
        if annotation.arg.is_some() {
            return Err(parse_error(annotation.span, "`@strict` takes no argument"));
        }
        if std::mem::replace(&mut strict, true) {
            return Err(parse_error(
                annotation.span,
                "duplicate `@strict` annotation",
            ));
        }
    }
    Ok(strict)
}

/// `@tag("name")` with an optional `@content("name")`.
fn variant_tagging(annotations: &[Annotation]) -> Result<Option<VariantTagging>, Error> {
    let single = |name: &str| -> Result<Option<(String, Span)>, Error> {
        let mut found = None;
        for annotation in annotations.iter().filter(|a| a.name == name) {
            if found
                .replace((annotation.string_arg()?, annotation.span))
                .is_some()
            {
                return Err(parse_error(
                    annotation.span,
                    format!("duplicate `@{name}` annotation"),
                ));
            }
        }
        Ok(found)
    };
    match (single("tag")?, single("content")?) {
        (None, None) => Ok(None),
        (None, Some((_, span))) => Err(parse_error(
            span,
            "`@content` names the payload field of an adjacently tagged variant; it needs `@tag`",
        )),
        (Some((tag, _)), None) => Ok(Some(VariantTagging::Internal { tag })),
        (Some((tag, span)), Some((content, _))) => {
            if tag == content {
                return Err(parse_error(
                    span,
                    "`@tag` and `@content` must name different fields",
                ));
            }
            Ok(Some(VariantTagging::Adjacent { tag, content }))
        }
    }
}

fn reject_annotations(annotations: &[Annotation], target: &str) -> Result<(), Error> {
    if let Some(annotation) = annotations.first() {
        return Err(parse_error(
            annotation.span,
            format!(
                "unknown annotation `@{}` on {target}; only `@since`, `@unstable`, and `@deprecated` apply here",
                annotation.name
            ),
        ));
    }
    Ok(())
}

impl Parser<'_> {
    fn parse_schema(&mut self) -> Result<Schema, Error> {
        let plugin = self.parse_plugin_header()?;
        let mut imports = Vec::new();
        while self.check_after_docs(&TokenKind::Import) {
            imports.push(self.parse_import()?);
        }
        let mut capabilities = Vec::new();
        while self.check_identifier_after_docs("capability") {
            capabilities.push(self.parse_capability()?);
        }
        let mut schema = Schema {
            plugin,
            imports,
            capabilities,
            interfaces: Vec::new(),
            worlds: Vec::new(),
            commands: Vec::new(),
            contributions: Vec::new(),
            extension_points: Vec::new(),
            surface: PluginSurface::default(),
        };
        while self.peek().is_some() {
            self.parse_top_item(&mut schema)?;
        }
        Ok(schema)
    }

    fn parse_top_item(&mut self, schema: &mut Schema) -> Result<(), Error> {
        let mut docs = self.take_docs();
        let mut annotations = self.parse_annotations()?;
        docs.extend(self.take_docs());
        let token = self
            .peek()
            .cloned()
            .ok_or_else(|| parse_error(Span::new(0, 0), "unexpected end of input"))?;
        match &token.kind {
            TokenKind::Interface => {
                let interface = self.parse_interface(docs, annotations)?;
                schema.interfaces.push(interface);
            }
            TokenKind::Command => {
                let stability = take_stability(&mut annotations)?;
                reject_annotations(&annotations, "a plugin command")?;
                schema
                    .commands
                    .push(self.parse_plugin_command(docs, stability)?);
            }
            TokenKind::Identifier(name) if name == "world" => {
                let stability = take_stability(&mut annotations)?;
                reject_annotations(&annotations, "a world")?;
                schema.worlds.push(self.parse_world(docs, stability)?);
            }
            TokenKind::Identifier(name) if name == "extension-point" => {
                let stability = take_stability(&mut annotations)?;
                reject_annotations(&annotations, "an extension point")?;
                schema
                    .extension_points
                    .push(self.parse_extension_point(docs, stability)?);
            }
            TokenKind::Identifier(name) if name == "contribute" => {
                reject_annotations(&annotations, "a contribution")?;
                schema.contributions.push(self.parse_contribution(docs)?);
            }
            TokenKind::Identifier(name) if name == "component" => {
                reject_annotations(&annotations, "a component")?;
                if schema.surface.component.is_some() {
                    return Err(parse_error(token.span, "duplicate `component` declaration"));
                }
                schema.surface.component = Some(self.parse_component()?);
            }
            TokenKind::Identifier(name) if name == "cli-command" => {
                let access = Annotation::single_access(&annotations)?;
                annotations.retain(|annotation| annotation.name != "access");
                reject_annotations(&annotations, "a CLI command")?;
                let mut command = self.parse_cli_command(docs)?;
                command.access = access;
                schema.surface.cli_commands.push(command);
            }
            TokenKind::Identifier(name) if name == "cli-help" => {
                reject_annotations(&annotations, "CLI help")?;
                schema.surface.cli_help.push(self.parse_cli_help()?);
            }
            TokenKind::Identifier(name) if name == "cli-shared-namespace" => {
                reject_annotations(&annotations, "a CLI namespace")?;
                self.advance();
                let word = self.expect_word("expected a namespace word")?;
                self.expect(&TokenKind::Semicolon, "expected `;` after the namespace")?;
                schema.surface.cli_shared_namespaces.push(word);
            }
            TokenKind::Identifier(name) if name == "keybinding" => {
                reject_annotations(&annotations, "a keybinding")?;
                schema.surface.keybindings.push(self.parse_keybinding()?);
            }
            other => {
                return Err(parse_error(
                    token.span,
                    format!(
                        "expected `interface`, `world`, `command`, `contribute`, `extension-point`, `component`, `cli-command`, `cli-help`, `cli-shared-namespace`, or `keybinding` (got {other:?})"
                    ),
                ));
            }
        }
        Ok(())
    }

    fn parse_plugin_header(&mut self) -> Result<PluginHeader, Error> {
        let docs = self.take_docs();
        let span = self.expect(&TokenKind::Plugin, "expected `plugin` keyword")?;
        let plugin_id = self.parse_dotted_ident("expected plugin id after `plugin`")?;
        self.expect(&TokenKind::Version, "expected `version` keyword")?;
        let version = self.expect_int("expected integer version literal")?;
        self.expect(&TokenKind::Semicolon, "expected `;` ending plugin header")?;
        let version = u32::try_from(version)
            .map_err(|_| parse_error(span, format!("plugin version {version} out of u32 range")))?;
        Ok(PluginHeader {
            docs,
            plugin_id,
            version,
            span,
        })
    }

    fn parse_import(&mut self) -> Result<Import, Error> {
        // Imports carry no documentation; consume any for uniformity.
        let _ = self.take_docs();
        let span = self.expect(&TokenKind::Import, "expected `import` keyword")?;
        let alias = self.expect_identifier("expected import alias")?;
        self.expect(&TokenKind::Equals, "expected `=` after import alias")?;
        let plugin_id = self.parse_dotted_ident("expected plugin id in import")?;
        self.expect(&TokenKind::Semicolon, "expected `;` ending import")?;
        Ok(Import {
            alias,
            plugin_id,
            span,
        })
    }

    fn parse_capability(&mut self) -> Result<CapabilityDecl, Error> {
        let docs = self.take_docs();
        let span = self.expect_contextual_keyword("capability", "expected `capability` keyword")?;
        let name = self.expect_identifier("expected capability constant name")?;
        self.expect(&TokenKind::Equals, "expected `=` after capability name")?;
        let id = self.parse_dotted_ident("expected capability id")?;
        self.expect(&TokenKind::Semicolon, "expected `;` ending capability")?;
        Ok(CapabilityDecl {
            docs,
            name,
            id,
            span,
        })
    }

    fn parse_interface(
        &mut self,
        docs: Docs,
        mut annotations: Vec<Annotation>,
    ) -> Result<Interface, Error> {
        let stability = take_stability(&mut annotations)?;
        let mut capability = None;
        let provider_scoped = take_provider_scoped(&mut annotations)?;
        let mut interface_version = None;
        let mut major = None;
        let access = Annotation::single_access(&annotations)?;
        for annotation in annotations.iter().filter(|a| a.name != "access") {
            match annotation.name.as_str() {
                "capability" => {
                    let value = match &annotation.arg {
                        Some(AnnotationArg::Name(value)) => value.clone(),
                        _ => {
                            return Err(parse_error(
                                annotation.span,
                                "expected capability constant name in `@capability(NAME)`",
                            ));
                        }
                    };
                    if capability.replace(value).is_some() {
                        return Err(parse_error(
                            annotation.span,
                            "duplicate `@capability` interface annotation",
                        ));
                    }
                }
                "interface-version" => {
                    if interface_version
                        .replace(interface_version_arg(annotation)?)
                        .is_some()
                    {
                        return Err(parse_error(
                            annotation.span,
                            "duplicate `@interface-version` annotation",
                        ));
                    }
                }
                "major" => {
                    let value = annotation.int_arg()?;
                    if value == 0 {
                        return Err(parse_error(
                            annotation.span,
                            "contract major must be greater than zero",
                        ));
                    }
                    if major.replace(value).is_some() {
                        return Err(parse_error(
                            annotation.span,
                            "duplicate `@major` annotation",
                        ));
                    }
                }
                other => {
                    return Err(parse_error(
                        annotation.span,
                        format!(
                            "unknown interface annotation `@{other}`; expected `@capability(NAME)`, `@provider-scoped`, `@access(CLASS)`, `@interface-version(N)`, `@major(N)`, `@since(N)`, `@unstable(feature)`, or `@deprecated(N)`"
                        ),
                    ));
                }
            }
        }
        let span = self.expect(&TokenKind::Interface, "expected `interface` keyword")?;
        let name = self.expect_identifier("expected interface name")?;
        self.expect(&TokenKind::LBrace, "expected `{` opening interface body")?;
        let mut items = Vec::new();
        while !self.check_after_docs(&TokenKind::RBrace) {
            items.push(self.parse_interface_item()?);
        }
        let _ = self.take_docs();
        self.expect(&TokenKind::RBrace, "expected `}` closing interface body")?;
        if major.is_some() && interface_version.is_some() {
            return Err(parse_error(
                span,
                "`@major` is only for interfaces without `@interface-version`, whose version is their major",
            ));
        }
        Ok(Interface {
            docs,
            stability,
            name,
            interface_version,
            major,
            capability,
            provider_scoped,
            access,
            items,
            span,
        })
    }

    // One dispatch over every interface item kind and its legal
    // annotations; splitting it would scatter the annotation rules.
    #[allow(clippy::too_many_lines)]
    fn parse_interface_item(&mut self) -> Result<InterfaceItem, Error> {
        let mut docs = self.take_docs();
        let mut annotations = self.parse_annotations()?;
        docs.extend(self.take_docs());
        let stability = take_stability(&mut annotations)?;
        let tok = self.peek().cloned().ok_or_else(|| {
            parse_error(Span::new(0, 0), "unexpected end of input inside interface")
        })?;
        let reentrant = annotations.iter().filter(|a| a.name == "reentrant").count();
        let access = Annotation::single_access(&annotations)?;
        let state = annotations.iter().any(|a| a.name == "state");
        if reentrant > 1 {
            return Err(parse_error(
                tok.span,
                "`@reentrant` must directly precede a `query` operation",
            ));
        }
        let item_annotations = |allowed: &[&str], target: &str| -> Result<(), Error> {
            for annotation in &annotations {
                if !allowed.contains(&annotation.name.as_str()) {
                    return Err(parse_error(
                        annotation.span,
                        format!("unknown annotation `@{}` on {target}", annotation.name),
                    ));
                }
            }
            Ok(())
        };
        if reentrant == 1 && !matches!(tok.kind, TokenKind::Query) {
            return Err(match tok.kind {
                TokenKind::Command => parse_error(
                    tok.span,
                    "`@reentrant` is only allowed on `query` operations; commands may mutate instance state and are never re-entrant",
                ),
                other => parse_error(
                    tok.span,
                    format!("`@reentrant` must precede a `query` operation (got {other:?})"),
                ),
            });
        }
        match &tok.kind {
            TokenKind::Record => {
                item_annotations(&["strict"], "a record")?;
                let mut record = self.parse_record(docs, stability)?;
                record.strict = strict_annotation(&annotations)?;
                Ok(InterfaceItem::Record(record))
            }
            TokenKind::Variant => {
                item_annotations(&["strict", "tag", "content"], "a variant")?;
                let mut variant = self.parse_variant(docs, stability)?;
                variant.strict = strict_annotation(&annotations)?;
                variant.tagging = variant_tagging(&annotations)?;
                Ok(InterfaceItem::Variant(variant))
            }
            TokenKind::Enum => {
                item_annotations(&[], "an enum")?;
                Ok(InterfaceItem::Enum(self.parse_enum(docs, stability)?))
            }
            TokenKind::Identifier(name) if name == "flags" => {
                item_annotations(&[], "a flags type")?;
                Ok(InterfaceItem::Flags(self.parse_flags(docs, stability)?))
            }
            TokenKind::Identifier(name) if name == "newtype" => {
                item_annotations(&[], "a newtype")?;
                Ok(InterfaceItem::Newtype(self.parse_newtype(docs, stability)?))
            }
            TokenKind::Identifier(name) if name == "resource" => {
                item_annotations(&[], "a resource")?;
                Ok(InterfaceItem::Resource(
                    self.parse_resource(docs, stability)?,
                ))
            }
            TokenKind::Query => {
                item_annotations(&["reentrant", "access"], "a query")?;
                let mut operation = self.parse_operation(OpKind::Query, docs, stability)?;
                operation.access = access;
                if reentrant == 1 {
                    if operation.emits.is_some() {
                        return Err(parse_error(
                            operation.span,
                            format!(
                                "`@reentrant` is not allowed on streaming operation `{}`; operations with `emits` cannot be re-entered",
                                operation.name,
                            ),
                        ));
                    }
                    operation.reentrant = true;
                }
                Ok(InterfaceItem::Query(operation))
            }
            TokenKind::Command => {
                item_annotations(&["access"], "a command")?;
                let mut operation = self.parse_operation(OpKind::Command, docs, stability)?;
                operation.access = access;
                Ok(InterfaceItem::Command(operation))
            }
            TokenKind::Events => {
                for annotation in &annotations {
                    if annotation.name != "state" {
                        return Err(parse_error(
                            annotation.span,
                            format!(
                                "unknown annotation `@{}`; only `@state` is recognised as a delivery hint on `events` declarations",
                                annotation.name,
                            ),
                        ));
                    }
                }
                let delivery = if state {
                    DeliveryMode::State
                } else {
                    DeliveryMode::Broadcast
                };
                Ok(InterfaceItem::Events(
                    self.parse_events(delivery, docs, stability)?,
                ))
            }
            _ => {
                if let Some(annotation) = annotations.first() {
                    return Err(parse_error(
                        annotation.span,
                        format!(
                            "unknown annotation `@{}` before {:?}",
                            annotation.name, tok.kind
                        ),
                    ));
                }
                Err(parse_error(
                    tok.span,
                    format!("unexpected token in interface body: {:?}", tok.kind),
                ))
            }
        }
    }

    fn parse_record(&mut self, docs: Docs, stability: Stability) -> Result<RecordDef, Error> {
        let span = self.expect(&TokenKind::Record, "expected `record`")?;
        let name = self.expect_identifier("expected record name")?;
        self.expect(&TokenKind::LBrace, "expected `{` opening record fields")?;
        let fields = self.parse_fields()?;
        self.expect(&TokenKind::RBrace, "expected `}` closing record fields")?;
        Ok(RecordDef {
            docs,
            stability,
            name,
            strict: false,
            fields,
            span,
        })
    }

    fn parse_variant(&mut self, docs: Docs, stability: Stability) -> Result<VariantDef, Error> {
        let span = self.expect(&TokenKind::Variant, "expected `variant`")?;
        let name = self.expect_identifier("expected variant name")?;
        self.expect(&TokenKind::LBrace, "expected `{` opening variant cases")?;
        let mut cases = Vec::new();
        while !self.check_after_docs(&TokenKind::RBrace) {
            let case_docs = self.take_docs();
            let is_default = self.consume_default_annotation();
            let case_span = self.peek().map_or(Span::new(0, 0), |t| t.span);
            let case_name = self.expect_member_name("expected variant case name")?;
            let payload = if self.check(&TokenKind::LBrace) {
                self.advance();
                let fields = self.parse_fields()?;
                self.expect(&TokenKind::RBrace, "expected `}` closing variant payload")?;
                fields
            } else {
                Vec::new()
            };
            let value = if payload.is_empty() && self.check(&TokenKind::LParen) {
                self.advance();
                let value = self.parse_type()?;
                self.expect(
                    &TokenKind::RParen,
                    "expected `)` closing variant case value; a value case carries one type",
                )?;
                Some(value)
            } else {
                None
            };
            if is_default && (!payload.is_empty() || value.is_some()) {
                return Err(parse_error(
                    case_span,
                    format!(
                        "@default is only allowed on unit cases; variant case `{case_name}` carries payload",
                    ),
                ));
            }
            cases.push(VariantCase {
                docs: case_docs,
                name: case_name,
                payload,
                value,
                is_default,
                span: case_span,
            });
            if self.check(&TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        let _ = self.take_docs();
        self.expect(&TokenKind::RBrace, "expected `}` closing variant cases")?;
        Ok(VariantDef {
            docs,
            stability,
            name,
            strict: false,
            tagging: None,
            cases,
            span,
        })
    }

    fn parse_enum(&mut self, docs: Docs, stability: Stability) -> Result<EnumDef, Error> {
        let span = self.expect(&TokenKind::Enum, "expected `enum`")?;
        let name = self.expect_identifier("expected enum name")?;
        self.expect(&TokenKind::LBrace, "expected `{` opening enum cases")?;
        let mut cases = Vec::new();
        while !self.check_after_docs(&TokenKind::RBrace) {
            let case_docs = self.take_docs();
            let is_default = self.consume_default_annotation();
            let case_span = self.peek().map_or(Span::new(0, 0), |t| t.span);
            let case_name = self.expect_member_name("expected enum case name")?;
            cases.push(EnumCase {
                docs: case_docs,
                name: case_name,
                is_default,
                span: case_span,
            });
            if self.check(&TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        let _ = self.take_docs();
        self.expect(&TokenKind::RBrace, "expected `}` closing enum cases")?;
        Ok(EnumDef {
            docs,
            stability,
            name,
            cases,
            span,
        })
    }

    fn parse_flags(&mut self, docs: Docs, stability: Stability) -> Result<FlagsDef, Error> {
        let span = self.expect_contextual_keyword("flags", "expected `flags`")?;
        let name = self.expect_identifier("expected flags name")?;
        self.expect(&TokenKind::LBrace, "expected `{` opening flags")?;
        let mut flags = Vec::new();
        while !self.check_after_docs(&TokenKind::RBrace) {
            let flag_docs = self.take_docs();
            let flag_span = self.peek().map_or(Span::new(0, 0), |t| t.span);
            let flag_name = self.expect_member_name("expected flag name")?;
            flags.push(FlagDef {
                docs: flag_docs,
                name: flag_name,
                span: flag_span,
            });
            if self.check(&TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        let _ = self.take_docs();
        self.expect(&TokenKind::RBrace, "expected `}` closing flags")?;
        Ok(FlagsDef {
            docs,
            stability,
            name,
            flags,
            span,
        })
    }

    fn parse_newtype(&mut self, docs: Docs, stability: Stability) -> Result<NewtypeDef, Error> {
        let span = self.expect_contextual_keyword("newtype", "expected `newtype`")?;
        let name = self.expect_identifier("expected newtype name")?;
        self.expect(&TokenKind::Equals, "expected `=` after newtype name")?;
        let inner = self.parse_type()?;
        self.expect(&TokenKind::Semicolon, "expected `;` ending newtype")?;
        Ok(NewtypeDef {
            docs,
            stability,
            name,
            inner,
            span,
        })
    }

    fn parse_resource(&mut self, docs: Docs, stability: Stability) -> Result<ResourceDef, Error> {
        let span = self.expect_contextual_keyword("resource", "expected `resource`")?;
        let name = self.expect_identifier("expected resource name")?;
        self.expect(&TokenKind::LBrace, "expected `{` opening resource methods")?;
        let mut methods = Vec::new();
        while !self.check_after_docs(&TokenKind::RBrace) {
            let mut method_docs = self.take_docs();
            let mut annotations = self.parse_annotations()?;
            method_docs.extend(self.take_docs());
            let method_stability = take_stability(&mut annotations)?;
            reject_annotations(&annotations, "a resource method")?;
            let method_span = self.peek().map_or(Span::new(0, 0), |t| t.span);
            if self.check_identifier("constructor") {
                self.advance();
                let params = self.parse_params()?;
                self.expect(&TokenKind::Semicolon, "expected `;` ending constructor")?;
                methods.push(ResourceMethod {
                    docs: method_docs,
                    stability: method_stability,
                    kind: ResourceMethodKind::Constructor,
                    name: "constructor".to_string(),
                    params,
                    returns: None,
                    span: method_span,
                });
                continue;
            }
            let is_static = self.check_identifier("static");
            if is_static {
                self.advance();
            }
            let kind = match self.peek().map(|token| &token.kind) {
                Some(TokenKind::Query) if is_static => ResourceMethodKind::StaticQuery,
                Some(TokenKind::Command) if is_static => ResourceMethodKind::StaticCommand,
                Some(TokenKind::Query) => ResourceMethodKind::Query,
                Some(TokenKind::Command) => ResourceMethodKind::Command,
                other => {
                    return Err(parse_error(
                        method_span,
                        format!(
                            "expected `constructor`, `query`, `command`, or `static` in resource body (got {other:?})"
                        ),
                    ));
                }
            };
            self.advance();
            let method_name = self.expect_contextual_name("expected resource method name")?;
            let params = self.parse_params()?;
            self.expect(&TokenKind::Arrow, "expected `->` before return type")?;
            let returns = self.parse_type()?;
            self.expect(&TokenKind::Semicolon, "expected `;` ending resource method")?;
            methods.push(ResourceMethod {
                docs: method_docs,
                stability: method_stability,
                kind,
                name: method_name,
                params,
                returns: Some(returns),
                span: method_span,
            });
        }
        let _ = self.take_docs();
        self.expect(&TokenKind::RBrace, "expected `}` closing resource")?;
        Ok(ResourceDef {
            docs,
            stability,
            name,
            methods,
            span,
        })
    }

    fn parse_operation(
        &mut self,
        kind: OpKind,
        docs: Docs,
        stability: Stability,
    ) -> Result<Operation, Error> {
        let span = self.expect(
            match kind {
                OpKind::Query => &TokenKind::Query,
                OpKind::Command => &TokenKind::Command,
            },
            "expected operation keyword",
        )?;
        let name = self.expect_contextual_name("expected operation name")?;
        let params = self.parse_params()?;
        self.expect(&TokenKind::Arrow, "expected `->` before return type")?;
        let returns = self.parse_type()?;
        let emits = if self.check(&TokenKind::Emits) {
            self.advance();
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(&TokenKind::Semicolon, "expected `;` ending operation")?;
        Ok(Operation {
            docs,
            stability,
            name,
            params,
            returns,
            emits,
            reentrant: false,
            access: None,
            span,
        })
    }

    /// `( [docs] [@secret] name: type, ... )`
    fn parse_params(&mut self) -> Result<Vec<Field>, Error> {
        self.expect(&TokenKind::LParen, "expected `(` opening params")?;
        let mut params = Vec::new();
        while !self.check_after_docs(&TokenKind::RParen) {
            let docs = self.take_docs();
            let param_span = self.peek().map_or(Span::new(0, 0), |t| t.span);
            let secret = self.parse_field_secret()?;
            let param_name = self.expect_member_name("expected parameter name")?;
            self.expect(&TokenKind::Colon, "expected `:` after parameter name")?;
            let ty = self.parse_type()?;
            params.push(Field {
                docs,
                secret,
                boxed: false,
                default: None,
                name: param_name,
                ty,
                span: param_span,
            });
            if self.check(&TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        let _ = self.take_docs();
        self.expect(&TokenKind::RParen, "expected `)` closing params")?;
        Ok(params)
    }

    fn parse_events(
        &mut self,
        delivery: DeliveryMode,
        docs: Docs,
        stability: Stability,
    ) -> Result<EventsDecl, Error> {
        let span = self.expect(&TokenKind::Events, "expected `events`")?;
        let ty = self.parse_type()?;
        self.expect(
            &TokenKind::Semicolon,
            "expected `;` ending events declaration",
        )?;
        Ok(EventsDecl {
            docs,
            stability,
            ty,
            delivery,
            span,
        })
    }

    fn parse_world(&mut self, docs: Docs, stability: Stability) -> Result<World, Error> {
        let span = self.expect_contextual_keyword("world", "expected `world`")?;
        let name = self.expect_identifier("expected world name")?;
        self.expect(&TokenKind::LBrace, "expected `{` opening world")?;
        let mut items = Vec::new();
        while !self.check_after_docs(&TokenKind::RBrace) {
            items.push(self.parse_world_item()?);
        }
        let _ = self.take_docs();
        self.expect(&TokenKind::RBrace, "expected `}` closing world")?;
        Ok(World {
            docs,
            stability,
            name,
            items,
            span,
        })
    }

    /// Is the token after the cursor an identifier (contextual keyword use)?
    fn next_is_identifier(&self) -> bool {
        matches!(
            self.tokens.get(self.index + 1).map(|token| &token.kind),
            Some(TokenKind::Identifier(_))
        )
    }

    fn parse_world_item(&mut self) -> Result<WorldItem, Error> {
        let docs = self.take_docs();
        let span = self.peek().map_or(Span::new(0, 0), |t| t.span);
        let item = if self.check_identifier("provide") {
            self.advance();
            if self.check_identifier("opaque") && self.next_is_identifier() {
                self.advance();
                self.parse_provide_opaque(docs, span)?
            } else if self.check_identifier("capability") && self.next_is_identifier() {
                self.advance();
                let capability = self.parse_dotted_ident("expected capability id")?;
                WorldItem::ProvideCapability {
                    docs,
                    capability,
                    span,
                }
            } else if self.check_identifier("feature") && self.next_is_identifier() {
                self.advance();
                let feature = self.parse_dotted_ident("expected feature id")?;
                WorldItem::ProvideFeature {
                    docs,
                    feature,
                    span,
                }
            } else if self.check_identifier("signal") && self.next_is_identifier() {
                self.advance();
                let name = self.expect_identifier("expected ready signal name")?;
                let description = self.optional_string();
                WorldItem::ProvideSignal {
                    docs,
                    name,
                    description,
                    span,
                }
            } else {
                let interface = self.parse_interface_ref()?;
                let capability = if self.check_identifier("capability") {
                    self.advance();
                    Some(self.parse_dotted_ident("expected capability id")?)
                } else {
                    None
                };
                WorldItem::Provide {
                    docs,
                    interface,
                    capability,
                    span,
                }
            }
        } else if self.check_identifier("require") {
            self.advance();
            let optional = self.check_identifier("optional")
                && (self.next_is_identifier()
                    || matches!(
                        self.tokens.get(self.index + 1).map(|token| &token.kind),
                        Some(TokenKind::Plugin)
                    ));
            if optional {
                self.advance();
            }
            if self.check_identifier("capability") && self.next_is_identifier() {
                self.advance();
                let capability = self.parse_dotted_ident("expected capability id")?;
                WorldItem::RequireCapability {
                    docs,
                    optional,
                    capability,
                    span,
                }
            } else if self.check(&TokenKind::Plugin) && self.next_is_identifier() {
                self.advance();
                let plugin = self.parse_dotted_ident("expected plugin id")?;
                let version_req = self.optional_string();
                WorldItem::RequirePlugin {
                    docs,
                    optional,
                    plugin,
                    version_req,
                    span,
                }
            } else {
                WorldItem::Require {
                    docs,
                    optional,
                    interface: self.parse_interface_ref()?,
                    span,
                }
            }
        } else if self.check_identifier("publish") || self.check_identifier("subscribe") {
            self.parse_event_world_item(docs, span)?
        } else {
            return Err(parse_error(
                span,
                format!(
                    "expected `provide`, `require`, `publish`, or `subscribe` in world body (got {:?})",
                    self.peek().map(|token| &token.kind)
                ),
            ));
        };
        self.expect(&TokenKind::Semicolon, "expected `;` ending world item")?;
        Ok(item)
    }

    /// `opaque <name>[@N]: <kind> capability <id>` after `provide`.
    fn parse_provide_opaque(&mut self, docs: Docs, span: Span) -> Result<WorldItem, Error> {
        let name = self.expect_identifier("expected opaque service interface name")?;
        let version = self.parse_optional_version()?;
        self.expect(&TokenKind::Colon, "expected `:` before opaque service kind")?;
        let kind = match self.advance().map(|token| token.kind.clone()) {
            Some(TokenKind::Query) => ServiceKindDecl::Query,
            Some(TokenKind::Command) => ServiceKindDecl::Command,
            Some(TokenKind::Events) => ServiceKindDecl::Events,
            other => {
                return Err(parse_error(
                    span,
                    format!(
                        "expected `query`, `command`, or `events` service kind (got {other:?})"
                    ),
                ));
            }
        };
        self.expect_contextual_keyword(
            "capability",
            "opaque services must name their `capability <id>`",
        )?;
        let capability = self.parse_dotted_ident("expected capability id")?;
        Ok(WorldItem::ProvideOpaque {
            docs,
            name,
            version,
            kind,
            capability,
            span,
        })
    }

    /// `publish "<kind>" [state | stream] [forward]` or `subscribe "<kind>", ...`.
    fn parse_event_world_item(&mut self, docs: Docs, span: Span) -> Result<WorldItem, Error> {
        if self.check_identifier("subscribe") {
            self.advance();
            let mut kinds = vec![self.expect_string("expected a subscribed event kind string")?];
            while self.check(&TokenKind::Comma) {
                self.advance();
                kinds.push(self.expect_string("expected a subscribed event kind string")?);
            }
            return Ok(WorldItem::Subscribe { docs, kinds, span });
        }
        self.advance();
        let kind = self.expect_string("expected the published event kind string")?;
        let state = self.check_identifier("state");
        if state {
            self.advance();
        }
        let stream = !state && self.check_identifier("stream");
        if stream {
            self.advance();
        }
        let forward = self.check_identifier("forward");
        if forward {
            self.advance();
        }
        Ok(WorldItem::Publish {
            docs,
            kind,
            state,
            stream,
            forward,
            span,
        })
    }

    /// `name`, `alias.name`, either with an optional `@N` wire version.
    fn parse_interface_ref(&mut self) -> Result<InterfaceRef, Error> {
        let span = self.peek().map_or(Span::new(0, 0), |t| t.span);
        let first = self.expect_identifier("expected interface name")?;
        let (alias, name) = if self.check(&TokenKind::Dot) {
            self.advance();
            (
                Some(first),
                self.expect_identifier("expected interface name after `.`")?,
            )
        } else {
            (None, first)
        };
        let version = self.parse_optional_version()?;
        Ok(InterfaceRef {
            alias,
            name,
            version,
            span,
        })
    }

    fn parse_optional_version(&mut self) -> Result<Option<u32>, Error> {
        if !self.check(&TokenKind::At) {
            return Ok(None);
        }
        let span = self.expect(&TokenKind::At, "expected `@`")?;
        let version = self.expect_int("expected wire version after `@`")?;
        let version = u32::try_from(version)
            .ok()
            .filter(|version| *version > 0)
            .ok_or_else(|| parse_error(span, "wire version must be a positive u32"))?;
        Ok(Some(version))
    }

    fn parse_plugin_command(
        &mut self,
        docs: Docs,
        stability: Stability,
    ) -> Result<PluginCommand, Error> {
        let span = self.expect(&TokenKind::Command, "expected `command`")?;
        let name = self.expect_contextual_name("expected command name")?;
        let params = self.parse_params()?;
        let title = if self.check_identifier("title") {
            self.advance();
            Some(self.expect_string("expected string after `title`")?)
        } else {
            None
        };
        self.expect(&TokenKind::Semicolon, "expected `;` ending command")?;
        Ok(PluginCommand {
            docs,
            stability,
            name,
            params,
            title,
            span,
        })
    }

    /// The next string literal, if there is one.
    fn optional_string(&mut self) -> Option<String> {
        match self.peek().map(|token| &token.kind) {
            Some(TokenKind::StringLiteral(value)) => {
                let value = value.clone();
                self.advance();
                Some(value)
            }
            _ => None,
        }
    }

    /// An identifier or any keyword spelling: CLI words and argument
    /// names are free-form (`list`, `version`, `import`, ...).
    fn expect_word(&mut self, message: &str) -> Result<String, Error> {
        let tok = self.peek().cloned().ok_or_else(|| {
            parse_error(
                Span::new(0, 0),
                format!("{message} (unexpected end of input)"),
            )
        })?;
        let word = match &tok.kind {
            TokenKind::Identifier(name) => name.clone(),
            other => other
                .keyword()
                .ok_or_else(|| parse_error(tok.span, format!("{message} (got {other:?})")))?
                .to_string(),
        };
        self.advance();
        Ok(word)
    }

    fn is_word(&self) -> bool {
        self.peek().is_some_and(|token| {
            matches!(token.kind, TokenKind::Identifier(_)) || token.kind.keyword().is_some()
        })
    }

    /// One or more words up to the next `;`.
    fn parse_words(&mut self, message: &str) -> Result<Vec<String>, Error> {
        let mut words = vec![self.expect_word(message)?];
        while self.is_word() {
            words.push(self.expect_word(message)?);
        }
        Ok(words)
    }

    /// `"MIN" ["MAX"]`.
    fn parse_api_range(&mut self) -> Result<ApiRange, Error> {
        let minimum = self.expect_string("expected the minimum version string")?;
        Ok(ApiRange {
            minimum,
            maximum: self.optional_string(),
        })
    }

    fn statement_end(&mut self, what: &str) -> Result<(), Error> {
        self.expect(
            &TokenKind::Semicolon,
            &format!("expected `;` ending `{what}`"),
        )
        .map(|_| ())
    }

    /// `component { name "..."; roles backend; execution native-fast; ... }`.
    fn parse_component(&mut self) -> Result<Component, Error> {
        self.expect_contextual_keyword("component", "expected `component`")?;
        self.expect(&TokenKind::LBrace, "expected `{` opening the component")?;
        let mut component = Component::default();
        let mut seen = std::collections::BTreeSet::new();
        while !self.check(&TokenKind::RBrace) {
            let span = self.peek().map_or(Span::new(0, 0), |t| t.span);
            let key = self.expect_word("expected a component setting")?;
            if !seen.insert(key.clone()) {
                return Err(parse_error(
                    span,
                    format!("duplicate component setting `{key}`"),
                ));
            }
            self.parse_component_setting(&mut component, &key, span)?;
            self.statement_end(&key)?;
        }
        self.expect(&TokenKind::RBrace, "expected `}` closing the component")?;
        Ok(component)
    }

    fn parse_component_setting(
        &mut self,
        component: &mut Component,
        key: &str,
        span: Span,
    ) -> Result<(), Error> {
        match key {
            "name" => component.name = Some(self.expect_string("expected the display name")?),
            "description" => {
                component.description = Some(self.expect_string("expected a description")?);
            }
            "homepage" => component.homepage = Some(self.expect_string("expected a URL")?),
            "roles" => {
                for role in self.parse_words("expected `backend` or `frontend`")? {
                    component
                        .roles
                        .push(ComponentRole::parse(&role).ok_or_else(|| {
                            parse_error(
                                span,
                                format!("unknown role `{role}`; expected `backend` or `frontend`"),
                            )
                        })?);
                }
            }
            "execution" => {
                let class = self.expect_word("expected an execution class")?;
                component.execution = Some(ExecutionClass::parse(&class).ok_or_else(|| {
                    parse_error(
                        span,
                        format!(
                            "unknown execution class `{class}`; expected `native-fast`, `native-standard`, or `interpreter`"
                        ),
                    )
                })?);
            }
            "native-abi" => component.native_abi = Some(self.parse_api_range()?),
            "plugin-api" => component.plugin_api = Some(self.parse_api_range()?),
            "provider-priority" => {
                let value = self.expect_int("expected an integer priority")?;
                component.provider_priority = Some(
                    u32::try_from(value)
                        .map_err(|_| parse_error(span, "provider priority must fit in u32"))?,
                );
            }
            "disabled-by-default" => component.disabled_by_default = true,
            "live-reload" => component.live_reload = true,
            "exact-host" => component.exact_host = true,
            "live-settings" => component.live_settings = true,
            "bundled-only" => {
                component.bundled_only =
                    Some(self.expect_string("expected the reason the plugin is bundled-only")?);
            }
            other => {
                return Err(parse_error(
                    span,
                    format!("unknown component setting `{other}`"),
                ));
            }
        }
        Ok(())
    }

    /// `cli-command NAME "summary" ( ';' | '{' item* '}' )`.
    fn parse_cli_command(&mut self, docs: Docs) -> Result<CliCommand, Error> {
        self.expect_contextual_keyword("cli-command", "expected `cli-command`")?;
        let name = self.expect_word("expected the command name")?;
        let summary = self.expect_string("expected the command summary string")?;
        let mut command = CliCommand {
            name,
            summary,
            path: Vec::new(),
            aliases: Vec::new(),
            description: None,
            access: None,
            execution: None,
            accepts_repeat: false,
            forward_help: false,
            host_instance: false,
            owns_terminal: false,
            hidden: false,
            internal: false,
            arguments: Vec::new(),
            docs,
        };
        if self.check(&TokenKind::Semicolon) {
            self.advance();
            return Ok(command);
        }
        self.expect(
            &TokenKind::LBrace,
            "expected `;` or `{` after the command summary",
        )?;
        while !self.check(&TokenKind::RBrace) {
            let span = self.peek().map_or(Span::new(0, 0), |t| t.span);
            let key = self.expect_word("expected a command setting or argument")?;
            if matches!(key.as_str(), "option" | "positional" | "arg") {
                let argument = self.parse_cli_argument(&key, span)?;
                command.arguments.push(argument);
                continue;
            }
            self.parse_cli_command_setting(&mut command, &key, span)?;
            self.statement_end(&key)?;
        }
        self.expect(&TokenKind::RBrace, "expected `}` closing the command")?;
        Ok(command)
    }

    fn parse_cli_command_setting(
        &mut self,
        command: &mut CliCommand,
        key: &str,
        span: Span,
    ) -> Result<(), Error> {
        match key {
            "path" if command.path.is_empty() => {
                command.path = self.parse_words("expected a path word")?;
            }
            "alias" => command
                .aliases
                .push(self.parse_words("expected an alias path word")?),
            "description" if command.description.is_none() => {
                command.description = Some(self.expect_string("expected a description")?);
            }
            "execution" if command.execution.is_none() => {
                let value = self.expect_word("expected an execution kind")?;
                command.execution = Some(CliExecution::parse(&value).ok_or_else(|| {
                    parse_error(
                        span,
                        format!(
                            "unknown execution `{value}`; expected `provider-exec`, `background-task`, `caller-process`, or `runtime-hook`"
                        ),
                    )
                })?);
            }
            "accepts-repeat" if !command.accepts_repeat => command.accepts_repeat = true,
            "forward-help" if !command.forward_help => command.forward_help = true,
            "host-instance" if !command.host_instance => command.host_instance = true,
            "owns-terminal" if !command.owns_terminal => command.owns_terminal = true,
            "hidden" if !command.hidden => command.hidden = true,
            "internal" if !command.internal => command.internal = true,
            other => {
                return Err(parse_error(
                    span,
                    format!("unknown or repeated command setting `{other}`"),
                ));
            }
        }
        Ok(())
    }

    /// `option NAME: KIND modifier* ;`, `positional N NAME: KIND ...;` or
    /// `arg NAME: KIND ...;` — the placement word is already consumed.
    fn parse_cli_argument(&mut self, placement: &str, span: Span) -> Result<CliArgument, Error> {
        let position = if placement == "positional" {
            let value = self.expect_int("expected the argument position")?;
            Some(
                u32::try_from(value)
                    .map_err(|_| parse_error(span, "argument position must fit in u32"))?,
            )
        } else {
            None
        };
        let name = self.expect_word("expected the argument name")?;
        self.expect(&TokenKind::Colon, "expected `:` before the argument kind")?;
        let kind = self.expect_word("expected the argument kind")?;
        let kind = CliArgumentKind::parse(&kind).ok_or_else(|| {
            parse_error(
                span,
                format!(
                    "unknown argument kind `{kind}`; expected `string`, `integer`, `boolean`, `path`, or `choice`"
                ),
            )
        })?;
        let mut argument = CliArgument {
            long: (placement == "option").then(|| name.clone()),
            name,
            kind,
            position,
            short: None,
            required: false,
            multiple: false,
            trailing_var_arg: false,
            allow_hyphen_values: false,
            summary: None,
            value_name: None,
            default_value: None,
            values: Vec::new(),
            choice_aliases: std::collections::BTreeMap::new(),
            conflicts_with: Vec::new(),
        };
        let mut seen = std::collections::BTreeSet::new();
        while !self.check(&TokenKind::Semicolon) {
            let span = self.peek().map_or(Span::new(0, 0), |t| t.span);
            let modifier = self.expect_word("expected an argument modifier or `;`")?;
            if modifier != "choice-alias" && !seen.insert(modifier.clone()) {
                return Err(parse_error(
                    span,
                    format!("repeated argument modifier `{modifier}`"),
                ));
            }
            self.parse_cli_argument_modifier(&mut argument, placement, &modifier, span)?;
        }
        self.statement_end("argument")?;
        Ok(argument)
    }

    fn parse_cli_argument_modifier(
        &mut self,
        argument: &mut CliArgument,
        placement: &str,
        modifier: &str,
        span: Span,
    ) -> Result<(), Error> {
        match modifier {
            "required" => argument.required = true,
            "multiple" => argument.multiple = true,
            "trailing-var-arg" => argument.trailing_var_arg = true,
            "allow-hyphen-values" => argument.allow_hyphen_values = true,
            "long" if placement == "option" => {
                argument.long = Some(self.expect_string("expected the long flag name")?);
            }
            "short" => {
                let value = self.expect_string("expected a one-character short flag")?;
                let mut chars = value.chars();
                argument.short = match (chars.next(), chars.next()) {
                    (Some(short), None) => Some(short),
                    _ => return Err(parse_error(span, "a short flag is exactly one character")),
                };
            }
            "summary" => argument.summary = Some(self.expect_string("expected a summary")?),
            "value-name" => {
                argument.value_name = Some(self.expect_string("expected a value name")?);
            }
            "default" => {
                argument.default_value = Some(self.expect_string("expected a default value")?);
            }
            "values" => {
                self.expect(&TokenKind::LParen, "expected `(` opening the values")?;
                loop {
                    argument
                        .values
                        .push(self.expect_string("expected a value string")?);
                    if !self.check(&TokenKind::Comma) {
                        break;
                    }
                    self.advance();
                }
                self.expect(&TokenKind::RParen, "expected `)` closing the values")?;
            }
            "choice-alias" => {
                let spelling = self.expect_string("expected the alias spelling")?;
                let canonical = self.expect_string("expected the canonical value")?;
                if argument
                    .choice_aliases
                    .insert(spelling.clone(), canonical)
                    .is_some()
                {
                    return Err(parse_error(
                        span,
                        format!("repeated choice alias `{spelling}`"),
                    ));
                }
            }
            "conflicts-with" => {
                self.expect(&TokenKind::LParen, "expected `(` opening the conflicts")?;
                loop {
                    argument
                        .conflicts_with
                        .push(self.expect_word("expected a sibling argument name")?);
                    if !self.check(&TokenKind::Comma) {
                        break;
                    }
                    self.advance();
                }
                self.expect(&TokenKind::RParen, "expected `)` closing the conflicts")?;
            }
            other => {
                return Err(parse_error(
                    span,
                    format!("unknown argument modifier `{other}`"),
                ));
            }
        }
        Ok(())
    }

    /// `cli-help "path" { summary "..."; order N; before "sibling"; }`.
    fn parse_cli_help(&mut self) -> Result<CliHelp, Error> {
        self.expect_contextual_keyword("cli-help", "expected `cli-help`")?;
        let path = self.expect_string("expected the CLI path string")?;
        self.expect(&TokenKind::LBrace, "expected `{` opening CLI help")?;
        let mut help = CliHelp {
            path,
            summary: None,
            order: None,
            before: None,
        };
        while !self.check(&TokenKind::RBrace) {
            let span = self.peek().map_or(Span::new(0, 0), |t| t.span);
            let key = self.expect_word("expected `summary`, `order`, or `before`")?;
            match key.as_str() {
                "summary" if help.summary.is_none() => {
                    help.summary = Some(self.expect_string("expected a summary")?);
                }
                "order" if help.order.is_none() => {
                    help.order = Some(self.expect_int("expected an integer order")?);
                }
                "before" if help.before.is_none() => {
                    help.before = Some(self.expect_string("expected the sibling name")?);
                }
                other => {
                    return Err(parse_error(
                        span,
                        format!("unknown or repeated CLI help setting `{other}`"),
                    ));
                }
            }
            self.statement_end(&key)?;
        }
        self.expect(&TokenKind::RBrace, "expected `}` closing CLI help")?;
        Ok(help)
    }

    /// `keybinding SCOPE "KEY" = ( "action" | command ["arguments"] );`.
    fn parse_keybinding(&mut self) -> Result<Keybinding, Error> {
        let span = self.expect_contextual_keyword("keybinding", "expected `keybinding`")?;
        let scope = self.expect_word("expected `runtime`, `global`, or `scroll`")?;
        let scope = KeyScope::parse(&scope).ok_or_else(|| {
            parse_error(
                span,
                format!("unknown keymap `{scope}`; expected `runtime`, `global`, or `scroll`"),
            )
        })?;
        let key = self.expect_string("expected the key string")?;
        self.expect(&TokenKind::Equals, "expected `=` after the key")?;
        let action = match self.optional_string() {
            Some(action) => KeyAction::Action(action),
            None => KeyAction::Command {
                name: self.expect_word("expected a command name or an action string")?,
                arguments: self.optional_string(),
            },
        };
        self.statement_end("keybinding")?;
        Ok(Keybinding { scope, key, action })
    }

    fn parse_contribution(&mut self, docs: Docs) -> Result<Contribution, Error> {
        let span = self.expect_contextual_keyword("contribute", "expected `contribute`")?;
        let ref_span = self.peek().map_or(Span::new(0, 0), |t| t.span);
        let first = self.expect_identifier("expected extension point name")?;
        let (alias, name) = if self.check(&TokenKind::Dot) {
            self.advance();
            (
                Some(first),
                self.expect_identifier("expected extension point name after `.`")?,
            )
        } else {
            (None, first)
        };
        let version = self
            .parse_optional_version()?
            .ok_or_else(|| parse_error(ref_span, "contributions must name `extension-point@N`"))?;
        self.expect(&TokenKind::LBrace, "expected `{` opening contribution data")?;
        let mut values = Vec::new();
        while !self.check(&TokenKind::RBrace) {
            let field = self.expect_member_name("expected contribution field name")?;
            self.expect(&TokenKind::Colon, "expected `:` after contribution field")?;
            values.push((field, self.parse_literal()?));
            if self.check(&TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&TokenKind::RBrace, "expected `}` closing contribution data")?;
        Ok(Contribution {
            docs,
            extension_point: ExtensionPointRef {
                alias,
                name,
                version,
                span: ref_span,
            },
            values,
            span,
        })
    }

    fn parse_literal(&mut self) -> Result<Literal, Error> {
        let token = self.advance().cloned().ok_or_else(|| {
            parse_error(
                Span::new(0, 0),
                "expected literal (unexpected end of input)",
            )
        })?;
        match token.kind {
            TokenKind::StringLiteral(value) => Ok(Literal::String(value)),
            TokenKind::IntLiteral(value) => Ok(Literal::Int(value)),
            TokenKind::Identifier(value) if value == "true" => Ok(Literal::Bool(true)),
            TokenKind::Identifier(value) if value == "false" => Ok(Literal::Bool(false)),
            TokenKind::Identifier(value) => Ok(Literal::Case(value)),
            TokenKind::LBracket => {
                let mut items = Vec::new();
                while !self.check(&TokenKind::RBracket) {
                    items.push(self.parse_literal()?);
                    if self.check(&TokenKind::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect(&TokenKind::RBracket, "expected `]` closing list literal")?;
                Ok(Literal::List(items))
            }
            other => Err(parse_error(
                token.span,
                format!(
                    "expected string, integer, boolean, enum case, or list literal (got {other:?})"
                ),
            )),
        }
    }

    fn parse_extension_point(
        &mut self,
        docs: Docs,
        stability: Stability,
    ) -> Result<ExtensionPoint, Error> {
        let span =
            self.expect_contextual_keyword("extension-point", "expected `extension-point`")?;
        let name = self.expect_identifier("expected extension point name")?;
        self.expect(
            &TokenKind::Version,
            "expected `version` after extension point name",
        )?;
        let version = self.expect_int("expected extension point version")?;
        let version = u32::try_from(version)
            .ok()
            .filter(|version| *version > 0)
            .ok_or_else(|| parse_error(span, "extension point version must be a positive u32"))?;
        self.expect(&TokenKind::LBrace, "expected `{` opening extension point")?;
        self.expect_contextual_keyword("data", "extension points start with `data { ... }`")?;
        self.expect(
            &TokenKind::LBrace,
            "expected `{` opening extension point data",
        )?;
        let data = self.parse_fields()?;
        self.expect(
            &TokenKind::RBrace,
            "expected `}` closing extension point data",
        )?;
        let mut operations = Vec::new();
        if self.check(&TokenKind::Interface) {
            self.advance();
            self.expect(
                &TokenKind::LBrace,
                "expected `{` opening extension point interface",
            )?;
            while !self.check_after_docs(&TokenKind::RBrace) {
                let mut op_docs = self.take_docs();
                let mut annotations = self.parse_annotations()?;
                op_docs.extend(self.take_docs());
                let op_stability = take_stability(&mut annotations)?;
                reject_annotations(&annotations, "an extension point operation")?;
                let operation = match self.peek().map(|token| &token.kind) {
                    Some(TokenKind::Query) => ExtensionOperation::Query(self.parse_operation(
                        OpKind::Query,
                        op_docs,
                        op_stability,
                    )?),
                    Some(TokenKind::Command) => ExtensionOperation::Command(self.parse_operation(
                        OpKind::Command,
                        op_docs,
                        op_stability,
                    )?),
                    other => {
                        return Err(parse_error(
                            span,
                            format!(
                                "expected `query` or `command` in extension point interface (got {other:?})"
                            ),
                        ));
                    }
                };
                operations.push(operation);
            }
            let _ = self.take_docs();
            self.expect(
                &TokenKind::RBrace,
                "expected `}` closing extension point interface",
            )?;
        }
        self.expect(&TokenKind::RBrace, "expected `}` closing extension point")?;
        Ok(ExtensionPoint {
            docs,
            stability,
            name,
            version,
            data,
            operations,
            span,
        })
    }

    /// Parse zero or more `@name` / `@name(arg)` annotations.
    fn parse_annotations(&mut self) -> Result<Vec<Annotation>, Error> {
        let mut annotations = Vec::new();
        while self.check(&TokenKind::At) {
            let at_span = self.expect(&TokenKind::At, "expected `@`")?;
            let (name, span) = match self.advance().cloned() {
                Some(Token {
                    kind: TokenKind::Identifier(name),
                    span,
                }) => (name, span),
                Some(other) => {
                    return Err(parse_error(
                        other.span,
                        format!("expected identifier after `@`; got {:?}", other.kind),
                    ));
                }
                None => {
                    return Err(parse_error(
                        at_span,
                        "expected annotation identifier after `@`",
                    ));
                }
            };
            let arg = if self.check(&TokenKind::LParen) {
                self.advance();
                let arg = match self.advance().cloned() {
                    Some(Token {
                        kind: TokenKind::Identifier(value),
                        ..
                    }) => AnnotationArg::Name(value),
                    Some(Token {
                        kind: TokenKind::IntLiteral(value),
                        ..
                    }) => AnnotationArg::Int(value),
                    Some(Token {
                        kind: TokenKind::StringLiteral(value),
                        ..
                    }) => AnnotationArg::Str(value),
                    other => {
                        return Err(parse_error(
                            span,
                            format!(
                                "expected name, integer or string argument in `@{name}(...)` (got {:?})",
                                other.map(|token| token.kind)
                            ),
                        ));
                    }
                };
                self.expect(
                    &TokenKind::RParen,
                    "expected `)` closing annotation argument",
                )?;
                Some(arg)
            } else {
                None
            };
            annotations.push(Annotation { name, arg, span });
        }
        Ok(annotations)
    }

    fn parse_field_secret(&mut self) -> Result<bool, Error> {
        if !self.check(&TokenKind::At) {
            return Ok(false);
        }
        let span = self.expect(&TokenKind::At, "expected `@`")?;
        let name = self.expect_identifier("expected field annotation")?;
        if name != "secret" {
            return Err(parse_error(
                span,
                format!("`@{name}` on a parameter: parameters take only `@secret`"),
            ));
        }
        if self.check(&TokenKind::At) {
            return Err(parse_error(
                span,
                "only one `@secret` annotation is allowed on a field or parameter",
            ));
        }
        Ok(true)
    }

    /// `@secret`, `@boxed` and `@default ['(' literal ')']` before a record
    /// or variant case field, each at most once, in any order.
    fn parse_field_annotations(&mut self) -> Result<FieldAnnotations, Error> {
        let mut secret = false;
        let mut boxed = false;
        let mut default = None;
        while self.check(&TokenKind::At) {
            let span = self.expect(&TokenKind::At, "expected `@`")?;
            let name = self.expect_identifier("expected field annotation")?;
            match name.as_str() {
                "secret" if !secret => secret = true,
                "boxed" if !boxed => boxed = true,
                "default" if default.is_none() => {
                    default = Some(if self.check(&TokenKind::LParen) {
                        self.advance();
                        let value = self.parse_literal()?;
                        self.expect(&TokenKind::RParen, "expected `)` closing `@default(...)`")?;
                        FieldDefault::Value(value)
                    } else {
                        FieldDefault::Type
                    });
                }
                "secret" | "boxed" | "default" => {
                    return Err(parse_error(span, format!("duplicate `@{name}` on a field")));
                }
                other => {
                    return Err(parse_error(
                        span,
                        format!(
                            "unknown field annotation `@{other}`; fields take `@secret`, `@boxed` and `@default`"
                        ),
                    ));
                }
            }
        }
        Ok(FieldAnnotations {
            secret,
            boxed,
            default,
        })
    }

    fn parse_fields(&mut self) -> Result<Vec<Field>, Error> {
        let mut fields = Vec::new();
        while !self.check_after_docs(&TokenKind::RBrace) {
            let docs = self.take_docs();
            let span = self.peek().map_or(Span::new(0, 0), |t| t.span);
            let FieldAnnotations {
                secret,
                boxed,
                default,
            } = self.parse_field_annotations()?;
            let name = self.expect_member_name("expected field name")?;
            self.expect(&TokenKind::Colon, "expected `:` after field name")?;
            let ty = self.parse_type()?;
            fields.push(Field {
                docs,
                secret,
                boxed,
                default,
                name,
                ty,
                span,
            });
            if self.check(&TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        let _ = self.take_docs();
        Ok(fields)
    }

    fn parse_single_type_param(&mut self, keyword: &str) -> Result<TypeRef, Error> {
        self.expect(
            &TokenKind::LAngle,
            &format!("expected `<` after `{keyword}`"),
        )?;
        let inner = self.parse_type()?;
        self.expect(
            &TokenKind::RAngle,
            &format!("expected `>` closing `{keyword}<...>`"),
        )?;
        Ok(inner)
    }

    fn parse_type(&mut self) -> Result<TypeRef, Error> {
        let tok = self
            .peek()
            .cloned()
            .ok_or_else(|| parse_error(Span::new(0, 0), "unexpected end of input in type"))?;
        let next_is_angle = matches!(
            self.tokens.get(self.index + 1).map(|token| &token.kind),
            Some(TokenKind::LAngle)
        );
        let ty = match tok.kind {
            TokenKind::List => {
                self.advance();
                TypeRef::List(Box::new(self.parse_single_type_param("list")?))
            }
            TokenKind::Map => {
                self.advance();
                self.expect(&TokenKind::LAngle, "expected `<` after `map`")?;
                let key = self.parse_type()?;
                self.expect(&TokenKind::Comma, "expected `,` between map types")?;
                let value = self.parse_type()?;
                self.expect(&TokenKind::RAngle, "expected `>` closing `map<...>`")?;
                TypeRef::Map(Box::new(key), Box::new(value))
            }
            TokenKind::Result => {
                self.advance();
                self.expect(&TokenKind::LAngle, "expected `<` after `result`")?;
                let ok = self.parse_type()?;
                self.expect(&TokenKind::Comma, "expected `,` between result types")?;
                let err = self.parse_type()?;
                self.expect(&TokenKind::RAngle, "expected `>` closing `result<...>`")?;
                TypeRef::Result(Box::new(ok), Box::new(err))
            }
            TokenKind::Unit => {
                self.advance();
                TypeRef::Unit
            }
            // Contextual generic type constructors. Without a following `<`
            // these words remain ordinary type names.
            TokenKind::Identifier(ref name) if next_is_angle && name == "tuple" => {
                self.advance();
                self.expect(&TokenKind::LAngle, "expected `<` after `tuple`")?;
                let mut items = vec![self.parse_type()?];
                while self.check(&TokenKind::Comma) {
                    self.advance();
                    items.push(self.parse_type()?);
                }
                self.expect(&TokenKind::RAngle, "expected `>` closing `tuple<...>`")?;
                TypeRef::Tuple(items)
            }
            TokenKind::Identifier(ref name) if next_is_angle && name == "stream" => {
                self.advance();
                TypeRef::Stream(Box::new(self.parse_single_type_param("stream")?))
            }
            TokenKind::Identifier(ref name) if next_is_angle && name == "future" => {
                self.advance();
                TypeRef::Future(Box::new(self.parse_single_type_param("future")?))
            }
            TokenKind::Identifier(ref name) if next_is_angle && name == "own" => {
                self.advance();
                TypeRef::Own(Box::new(self.parse_single_type_param("own")?))
            }
            TokenKind::Identifier(ref name) if next_is_angle && name == "borrow" => {
                self.advance();
                TypeRef::Borrow(Box::new(self.parse_single_type_param("borrow")?))
            }
            TokenKind::Identifier(ref name) => {
                self.advance();
                // Qualified reference: `alias.type-name`.
                if self.check(&TokenKind::Dot) {
                    self.advance();
                    let type_name = self.expect_identifier(
                        "expected type name after `.` in qualified type reference",
                    )?;
                    TypeRef::Qualified {
                        alias: name.clone(),
                        name: type_name,
                    }
                } else if let Some(prim) = Primitive::from_keyword(name) {
                    TypeRef::Primitive(prim)
                } else {
                    TypeRef::Named(name.clone())
                }
            }
            _ => {
                return Err(parse_error(
                    tok.span,
                    format!("expected type, got {:?}", tok.kind),
                ));
            }
        };

        // Trailing `?` makes the type nullable.
        if self.check(&TokenKind::Question) {
            self.advance();
            Ok(TypeRef::Option(Box::new(ty)))
        } else {
            Ok(ty)
        }
    }

    /// Parse a dotted identifier sequence (`bmux.tabs`, `plugin.name`).
    /// Requires at least one identifier; subsequent `.<ident>` segments
    /// are joined with `.` in the returned string.
    fn parse_dotted_ident(&mut self, message: &str) -> Result<String, Error> {
        let mut out = self.expect_identifier(message)?;
        while self.check(&TokenKind::Dot) {
            self.advance();
            // Id segments may spell keywords (`bmux.events.subscribe`).
            let seg = match self.peek().and_then(|token| token.kind.keyword()) {
                Some(keyword) => {
                    self.advance();
                    keyword.to_string()
                }
                None => self.expect_identifier("expected identifier after `.`")?,
            };
            out.push('.');
            out.push_str(&seg);
        }
        Ok(out)
    }

    /// Consume `@default` if present. Returns true if consumed.
    fn consume_default_annotation(&mut self) -> bool {
        if !self.check(&TokenKind::At) {
            return false;
        }
        // Peek one past `@` for an identifier `default`.
        if let Some(Token {
            kind: TokenKind::Identifier(name),
            ..
        }) = self.tokens.get(self.index + 1)
            && name == "default"
        {
            self.advance(); // @
            self.advance(); // default
            return true;
        }
        false
    }

    /// Consume consecutive `///` documentation lines.
    fn take_docs(&mut self) -> Docs {
        let mut docs = Vec::new();
        while let Some(Token {
            kind: TokenKind::DocComment(line),
            ..
        }) = self.peek()
        {
            docs.push(line.clone());
            self.index += 1;
        }
        docs
    }

    /// Like [`Self::check`], looking past documentation lines.
    fn check_after_docs(&self, kind: &TokenKind) -> bool {
        self.tokens[self.index.min(self.tokens.len())..]
            .iter()
            .find(|token| !matches!(token.kind, TokenKind::DocComment(_)))
            .is_some_and(|token| &token.kind == kind)
    }

    fn check_identifier_after_docs(&self, value: &str) -> bool {
        self.tokens[self.index.min(self.tokens.len())..]
            .iter()
            .find(|token| !matches!(token.kind, TokenKind::DocComment(_)))
            .is_some_and(
                |token| matches!(&token.kind, TokenKind::Identifier(ident) if ident == value),
            )
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.index)
    }

    fn advance(&mut self) -> Option<&Token> {
        let t = self.tokens.get(self.index);
        if t.is_some() {
            self.index += 1;
        }
        t
    }

    fn check(&self, kind: &TokenKind) -> bool {
        self.peek().is_some_and(|t| &t.kind == kind)
    }

    fn check_identifier(&self, value: &str) -> bool {
        matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Identifier(ident)) if ident == value)
    }

    fn expect(&mut self, kind: &TokenKind, message: &str) -> Result<Span, Error> {
        let tok = self.peek().ok_or_else(|| {
            parse_error(
                Span::new(0, 0),
                format!("{message} (unexpected end of input)"),
            )
        })?;
        if &tok.kind == kind {
            let span = tok.span;
            self.advance();
            Ok(span)
        } else {
            Err(parse_error(
                tok.span,
                format!("{message} (got {:?})", tok.kind),
            ))
        }
    }

    fn expect_contextual_keyword(&mut self, value: &str, message: &str) -> Result<Span, Error> {
        let tok = self.peek().cloned().ok_or_else(|| {
            parse_error(
                Span::new(0, 0),
                format!("{message} (unexpected end of input)"),
            )
        })?;
        if let TokenKind::Identifier(name) = &tok.kind
            && name == value
        {
            self.advance();
            Ok(tok.span)
        } else {
            Err(parse_error(
                tok.span,
                format!("{message} (got {:?})", tok.kind),
            ))
        }
    }

    fn expect_contextual_name(&mut self, message: &str) -> Result<String, Error> {
        let tok = self.peek().cloned().ok_or_else(|| {
            parse_error(
                Span::new(0, 0),
                format!("{message} (unexpected end of input)"),
            )
        })?;
        let name = match tok.kind {
            TokenKind::Identifier(name) => name,
            TokenKind::List => "list".to_string(),
            TokenKind::Map => "map".to_string(),
            TokenKind::Result => "result".to_string(),
            TokenKind::Unit => "unit".to_string(),
            TokenKind::Events => "events".to_string(),
            other => {
                return Err(parse_error(tok.span, format!("{message} (got {other:?})")));
            }
        };
        self.advance();
        Ok(name)
    }

    /// A member name: a field, parameter, case or flag. Only a name can
    /// stand here (a `:`, `,`, `{` or `}` follows it), so every keyword is
    /// unambiguous and may be spelled as one (`version: u32`, `enum`).
    fn expect_member_name(&mut self, message: &str) -> Result<String, Error> {
        if let Some(keyword) = self.peek().and_then(|token| token.kind.keyword()) {
            self.advance();
            return Ok(keyword.to_owned());
        }
        self.expect_identifier(message)
    }

    fn expect_identifier(&mut self, message: &str) -> Result<String, Error> {
        let tok = self.peek().cloned().ok_or_else(|| {
            parse_error(
                Span::new(0, 0),
                format!("{message} (unexpected end of input)"),
            )
        })?;
        if let TokenKind::Identifier(name) = tok.kind {
            self.advance();
            Ok(name)
        } else {
            Err(parse_error(
                tok.span,
                format!("{message} (got {:?})", tok.kind),
            ))
        }
    }

    fn expect_string(&mut self, message: &str) -> Result<String, Error> {
        let tok = self.peek().cloned().ok_or_else(|| {
            parse_error(
                Span::new(0, 0),
                format!("{message} (unexpected end of input)"),
            )
        })?;
        if let TokenKind::StringLiteral(value) = tok.kind {
            self.advance();
            Ok(value)
        } else {
            Err(parse_error(
                tok.span,
                format!("{message} (got {:?})", tok.kind),
            ))
        }
    }

    fn expect_int(&mut self, message: &str) -> Result<u64, Error> {
        let tok = self.peek().cloned().ok_or_else(|| {
            parse_error(
                Span::new(0, 0),
                format!("{message} (unexpected end of input)"),
            )
        })?;
        if let TokenKind::IntLiteral(n) = tok.kind {
            self.advance();
            Ok(n)
        } else {
            Err(parse_error(
                tok.span,
                format!("{message} (got {:?})", tok.kind),
            ))
        }
    }
}

#[derive(Clone, Copy)]
enum OpKind {
    Query,
    Command,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::tokenize;

    fn must_parse(source: &str) -> Schema {
        let tokens = tokenize(source).expect("lex");
        parse(&tokens).expect("parse")
    }

    #[test]
    fn parses_plugin_header_only() {
        let schema = must_parse("plugin bmux.tabs version 1;");
        assert_eq!(schema.plugin.plugin_id, "bmux.tabs");
        assert_eq!(schema.plugin.version, 1);
        assert_eq!(schema.interfaces, [] as [crate::ast::Interface; 0]);
        assert_eq!(schema.imports, [] as [crate::ast::Import; 0]);
    }

    #[test]
    fn parses_record_with_primitive_and_option() {
        let schema = must_parse(
            "plugin p version 1;\n\
             interface i {\n\
               record r { id: uuid, name: string?, count: u32 }\n\
             }",
        );
        let InterfaceItem::Record(rec) = &schema.interfaces[0].items[0] else {
            panic!("expected record");
        };
        assert_eq!(rec.name, "r");
        assert_eq!(rec.fields.len(), 3);
    }

    #[test]
    fn parses_variant_with_payload() {
        let schema = must_parse(
            "plugin p version 1;\n\
             interface i {\n\
               variant v {\n\
                 on,\n\
                 off { reason: string },\n\
               }\n\
             }",
        );
        let InterfaceItem::Variant(var) = &schema.interfaces[0].items[0] else {
            panic!("expected variant");
        };
        assert_eq!(var.cases.len(), 2);
        assert_eq!(var.cases[0].payload.len(), 0);
        assert_eq!(var.cases[1].payload.len(), 1);
    }

    #[test]
    fn parses_type_keywords_as_contextual_operation_and_field_names() {
        let schema = must_parse(
            "plugin p version 1;\n\
             interface state {\n\
               record event-list { events: list<string> }\n\
               query list() -> event-list;\n\
             }",
        );
        let InterfaceItem::Record(record) = &schema.interfaces[0].items[0] else {
            panic!("expected record");
        };
        assert_eq!(record.fields[0].name, "events");
        let InterfaceItem::Query(operation) = &schema.interfaces[0].items[1] else {
            panic!("expected query");
        };
        assert_eq!(operation.name, "list");
    }

    #[test]
    fn parses_keywords_as_member_names() {
        let schema = must_parse(
            "plugin p version 1;\n\
             interface state {\n\
               enum kind { version, @default enum }\n\
               variant change { record { version: u32 }, unit }\n\
               flags mode { list, import }\n\
               record header { version: u32, plugin: string, enum: kind, interface: bool }\n\
               query get(version: u32, command: string) -> header;\n\
             }",
        );
        let names = |fields: &[Field]| fields.iter().map(|f| f.name.clone()).collect::<Vec<_>>();
        let items = &schema.interfaces[0].items;
        let InterfaceItem::Enum(kind) = &items[0] else {
            panic!("expected enum");
        };
        assert_eq!(kind.cases[0].name, "version");
        assert_eq!(kind.cases[1].name, "enum");
        let InterfaceItem::Variant(change) = &items[1] else {
            panic!("expected variant");
        };
        assert_eq!(change.cases[0].name, "record");
        assert_eq!(names(&change.cases[0].payload), ["version"]);
        let InterfaceItem::Flags(mode) = &items[2] else {
            panic!("expected flags");
        };
        assert_eq!(mode.flags[1].name, "import");
        let InterfaceItem::Record(header) = &items[3] else {
            panic!("expected record");
        };
        assert_eq!(
            names(&header.fields),
            ["version", "plugin", "enum", "interface"]
        );
        let InterfaceItem::Query(get) = &items[4] else {
            panic!("expected query");
        };
        assert_eq!(names(&get.params), ["version", "command"]);
    }

    #[test]
    fn parses_versioned_interface_annotations_in_either_order() {
        let schema = must_parse(
            "plugin p version 1;\n\
             capability READ = p.read;\n\
             @interface-version(2)\n\
             @capability(READ)\n\
             interface state { query get() -> bool; }",
        );
        let interface = &schema.interfaces[0];
        assert_eq!(interface.name, "state");
        assert_eq!(interface.interface_version, Some(2));
        assert_eq!(interface.capability.as_deref(), Some("READ"));
    }

    #[test]
    fn rejects_zero_interface_version() {
        let tokens = tokenize(
            "plugin p version 1;\n\
             @interface-version(0) interface state {}",
        )
        .expect("lex");
        let error = parse(&tokens).expect_err("zero interface version should fail");
        assert!(error.to_string().contains("greater than zero"));
    }

    #[test]
    fn rejects_duplicate_interface_version() {
        let tokens = tokenize(
            "plugin p version 1;\n\
             @interface-version(1) @interface-version(2) interface state {}",
        )
        .expect("lex");
        let error = parse(&tokens).expect_err("duplicate interface version should fail");
        assert!(error.to_string().contains("duplicate `@interface-version`"));
    }

    #[test]
    fn parses_query_command_events() {
        let schema = must_parse(
            "plugin p version 1;\n\
             interface i {\n\
               record e { kind: u32 }\n\
               query q(id: uuid) -> bool;\n\
               command c(id: uuid) -> result<unit, string>;\n\
               events e;\n\
             }",
        );
        let items = &schema.interfaces[0].items;
        assert!(matches!(items[1], InterfaceItem::Query(_)));
        assert!(matches!(items[2], InterfaceItem::Command(_)));
        let InterfaceItem::Events(decl) = &items[3] else {
            panic!("expected events");
        };
        assert_eq!(decl.delivery, DeliveryMode::Broadcast);
    }

    #[test]
    fn parses_state_annotated_events() {
        let schema = must_parse(
            "plugin p version 1;\n\
             interface focus {\n\
               record focus-state { pane_id: uuid }\n\
               @state events focus-state;\n\
             }",
        );
        let InterfaceItem::Events(decl) = &schema.interfaces[0].items[1] else {
            panic!("expected events declaration");
        };
        assert_eq!(decl.delivery, DeliveryMode::State);
    }

    #[test]
    fn rejects_unknown_events_annotation() {
        let source = "plugin p version 1;\n\
                      interface focus {\n\
                        record r { pane_id: uuid }\n\
                        @durable events r;\n\
                      }";
        let tokens = tokenize(source).expect("lex");
        let err = parse(&tokens).expect_err("unknown annotation must fail");
        match err {
            Error::Parse { message, .. } => {
                assert!(
                    message.contains("@durable"),
                    "parse error should mention the unknown annotation name; got: {message}",
                );
            }
            other => panic!("expected parse error, got {other:?}"),
        }
    }

    fn parse_error(source: &str) -> String {
        let tokens = tokenize(source).expect("lex");
        match parse(&tokens).expect_err("must be rejected") {
            Error::Parse { message, .. } => message,
            other => panic!("expected parse error, got {other:?}"),
        }
    }

    #[test]
    fn parses_reentrant_query_marker() {
        let schema = must_parse(
            "plugin p version 1;\n\
             interface i {\n\
               @reentrant query provenance() -> u32;\n\
               query plain() -> u32;\n\
             }",
        );
        let InterfaceItem::Query(marked) = &schema.interfaces[0].items[0] else {
            panic!("expected query");
        };
        assert_eq!(marked.name, "provenance");
        assert!(marked.reentrant);
        let InterfaceItem::Query(plain) = &schema.interfaces[0].items[1] else {
            panic!("expected query");
        };
        assert!(!plain.reentrant);
    }

    #[test]
    fn rejects_reentrant_on_commands_streams_and_other_items() {
        let command = parse_error(
            "plugin p version 1; interface i { @reentrant command set(n: u32) -> unit; }",
        );
        assert!(
            command.contains("only allowed on `query`"),
            "command rejection must explain the restriction; got: {command}"
        );
        let streaming = parse_error(
            "plugin p version 1; interface i { record e { n: u32 } @reentrant query watch() -> unit emits e; }",
        );
        assert!(
            streaming.contains("streaming operation `watch`"),
            "streaming rejection must name the operation; got: {streaming}"
        );
        let events = parse_error(
            "plugin p version 1; interface i { record e { n: u32 } @reentrant events e; }",
        );
        assert!(events.contains("must precede a `query`"), "got: {events}");
        let doubled = parse_error(
            "plugin p version 1; interface i { @reentrant @reentrant query get() -> u32; }",
        );
        assert!(doubled.contains("directly precede"), "got: {doubled}");
    }

    #[test]
    fn parses_interface_access_and_operation_overrides() {
        let schema = must_parse(
            "plugin p version 1;\n\
             @access(observe) @capability(READ)\n\
             interface i {\n\
               query get() -> u32;\n\
               @access(owner-local) query secret() -> u32;\n\
               @reentrant @access(input) query poke() -> u32;\n\
             }\n\
             @capability(WRITE) interface c { @access(manage) command set(n: u32) -> unit; }",
        );
        let iface = &schema.interfaces[0];
        assert_eq!(iface.access, Some(Access::Observe));
        let access = |index: usize| match &iface.items[index] {
            InterfaceItem::Query(op) => op.access,
            other => panic!("expected query, got {other:?}"),
        };
        assert_eq!(access(0), None);
        assert_eq!(access(1), Some(Access::OwnerLocal));
        assert_eq!(access(2), Some(Access::Input));
        assert_eq!(schema.interfaces[1].access, None);
        let InterfaceItem::Command(set) = &schema.interfaces[1].items[0] else {
            panic!("expected command");
        };
        assert_eq!(set.access, Some(Access::Manage));
    }

    #[test]
    fn rejects_bad_access_annotations() {
        let unknown =
            parse_error("plugin p version 1; @access(admin) interface i { query get() -> u32; }");
        assert!(
            unknown.contains("unknown access class `admin`"),
            "got: {unknown}"
        );
        let missing =
            parse_error("plugin p version 1; @access interface i { query get() -> u32; }");
        assert!(missing.contains("expected access class"), "got: {missing}");
        let doubled = parse_error(
            "plugin p version 1; interface i { @access(input) @access(observe) query get() -> u32; }",
        );
        assert!(doubled.contains("duplicate `@access`"), "got: {doubled}");
        let doubled_iface = parse_error(
            "plugin p version 1; @access(input) @access(observe) interface i { query get() -> u32; }",
        );
        assert!(
            doubled_iface.contains("duplicate `@access`"),
            "got: {doubled_iface}"
        );
        let on_events = parse_error(
            "plugin p version 1; interface i { record e { n: u32 } @access(observe) events e; }",
        );
        assert!(on_events.contains("@access"), "got: {on_events}");
        let on_record =
            parse_error("plugin p version 1; interface i { @access(observe) record e { n: u32 } }");
        assert!(on_record.contains("@access"), "got: {on_record}");
    }

    #[test]
    fn parses_import_directive() {
        let schema = must_parse(
            "plugin p version 1;\n\
             import windows = bmux.tabs;\n\
             interface i { record r { id: uuid } }",
        );
        assert_eq!(schema.imports.len(), 1);
        assert_eq!(schema.imports[0].alias, "windows");
        assert_eq!(schema.imports[0].plugin_id, "bmux.tabs");
    }

    #[test]
    fn parses_capability_directive() {
        let schema = must_parse(
            "plugin p version 1;\n\
              capability FOO_READ = bmux.foo.read;\n\
              interface i { query q() -> unit; }",
        );
        assert_eq!(schema.capabilities.len(), 1);
        assert_eq!(schema.capabilities[0].name, "FOO_READ");
        assert_eq!(schema.capabilities[0].id, "bmux.foo.read");
    }

    #[test]
    fn parses_map_type() {
        let schema = must_parse(
            "plugin p version 1;\n\
             interface i {\n\
               record r { labels: map<string, u32> }\n\
             }",
        );
        let InterfaceItem::Record(rec) = &schema.interfaces[0].items[0] else {
            panic!("expected record");
        };
        let TypeRef::Map(k, v) = &rec.fields[0].ty else {
            panic!("expected map type");
        };
        assert!(matches!(**k, TypeRef::Primitive(Primitive::String)));
        assert!(matches!(**v, TypeRef::Primitive(Primitive::U32)));
    }

    #[test]
    fn parses_qualified_type_reference() {
        let schema = must_parse(
            "plugin p version 1;\n\
             import windows = bmux.tabs;\n\
             interface i {\n\
               query q(id: uuid) -> windows.pane-state;\n\
             }",
        );
        let InterfaceItem::Query(op) = &schema.interfaces[0].items[0] else {
            panic!("expected query");
        };
        let TypeRef::Qualified { alias, name } = &op.returns else {
            panic!("expected qualified type ref");
        };
        assert_eq!(alias, "windows");
        assert_eq!(name, "pane-state");
    }

    #[test]
    fn parses_default_on_enum_case() {
        let schema = must_parse(
            "plugin p version 1;\n\
             interface i {\n\
               enum e { a, @default b, c }\n\
             }",
        );
        let InterfaceItem::Enum(en) = &schema.interfaces[0].items[0] else {
            panic!("expected enum");
        };
        assert!(!en.cases[0].is_default);
        assert!(en.cases[1].is_default);
        assert!(!en.cases[2].is_default);
    }

    #[test]
    fn parses_request_scoped_streaming_command() {
        let schema = must_parse(
            "plugin p version 1;\n\
             interface i {\n\
               record start { prompt: string }\n\
               record finish { text: string }\n\
               variant turn-event { delta { text: string }, done }\n\
               command start-turn(request: start) -> finish emits turn-event;\n\
             }",
        );
        let InterfaceItem::Command(op) = &schema.interfaces[0].items[3] else {
            panic!("expected command");
        };
        assert_eq!(op.name, "start-turn");
        assert!(matches!(op.emits, Some(TypeRef::Named(ref name)) if name == "turn-event"));
    }

    #[test]
    fn rejects_unknown_streaming_event_type() {
        let tokens = tokenize(
            "plugin p version 1;\n\
             interface i {\n\
               record start { prompt: string }\n\
               record finish { text: string }\n\
               command start-turn(request: start) -> finish emits missing-event;\n\
             }",
        )
        .expect("lex");
        let schema = parse(&tokens).expect("parse");
        let err = crate::validator::validate(&schema).unwrap_err();
        assert!(matches!(err, Error::Validate { .. }));
    }

    #[test]
    fn rejects_default_on_variant_case_with_payload() {
        let tokens = tokenize(
            "plugin p version 1;\n\
             interface i {\n\
               variant v { @default on { reason: string }, off }\n\
             }",
        )
        .expect("lex");
        let err = parse(&tokens).unwrap_err();
        assert!(matches!(err, Error::Parse { .. }));
    }
}
