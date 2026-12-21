//! Content Security Policy Level 3.
//!
//! Parsing, source-list matching, the fetch integration (pre-request and post-request
//! checks), inline and `eval` checks, `base-uri`, `form-action`,
//! `upgrade-insecure-requests`, and violation reports.

use switchy_url::{HostRef, Origin, Url};

use crate::headers::HeaderList;
use crate::request::{Destination, Initiator, ParserMetadata, Request};
use crate::sri;

/// Whether a policy is enforced or only reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Disposition {
    /// Enforce: violations block.
    #[default]
    Enforce,
    /// Report only.
    Report,
}

/// Where a policy came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PolicySource {
    /// A response header.
    #[default]
    Header,
    /// A `<meta http-equiv>` element.
    Meta,
}

/// A directive: a lowercase name and its value tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Directive {
    /// The name (lowercase).
    pub name: String,
    /// The value tokens.
    pub value: Vec<String>,
}

/// A policy.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Policy {
    /// The directives in order (no duplicates).
    pub directives: Vec<Directive>,
    /// The disposition.
    pub disposition: Disposition,
    /// The source.
    pub source: PolicySource,
}

const fn is_ascii_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

impl Policy {
    /// "Parse a serialized CSP". The policy may have no directives.
    #[must_use]
    pub fn parse(serialized: &str, source: PolicySource, disposition: Disposition) -> Self {
        let mut policy = Self {
            directives: Vec::new(),
            disposition,
            source,
        };
        for token in serialized.split(';') {
            let token = token.trim_matches(is_ascii_whitespace);
            if token.is_empty() {
                continue;
            }
            let (name, rest) = token
                .find(is_ascii_whitespace)
                .map_or((token, ""), |i| (&token[..i], &token[i..]));
            let name = name.to_ascii_lowercase();
            if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                continue;
            }
            if policy.directives.iter().any(|d| d.name == name) {
                continue;
            }
            if source == PolicySource::Meta
                && matches!(name.as_str(), "report-uri" | "frame-ancestors" | "sandbox")
            {
                continue;
            }
            let value = rest
                .split(is_ascii_whitespace)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .collect();
            policy.directives.push(Directive { name, value });
        }
        policy
    }

    /// A directive by name.
    #[must_use]
    pub fn directive(&self, name: &str) -> Option<&Directive> {
        self.directives.iter().find(|d| d.name == name)
    }

    /// The serialization (for reports).
    #[must_use]
    pub fn serialize(&self) -> String {
        self.directives
            .iter()
            .map(|d| {
                if d.value.is_empty() {
                    d.name.clone()
                } else {
                    format!("{} {}", d.name, d.value.join(" "))
                }
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// The directive that governs `effective` in this policy, following the fallback
    /// list ("should fetch directive execute").
    #[must_use]
    pub fn governing(&self, effective: &str) -> Option<&Directive> {
        fallback_list(effective)
            .iter()
            .find_map(|name| self.directive(name))
    }
}

/// A list of policies.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CspList {
    /// The policies.
    pub policies: Vec<Policy>,
}

/// What kind of inline content is being checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InlineType {
    /// An inline `<script>`.
    Script,
    /// An event handler attribute.
    ScriptAttribute,
    /// An inline `<style>`.
    Style,
    /// A `style` attribute.
    StyleAttribute,
    /// A `javascript:` navigation.
    Navigation,
}

impl InlineType {
    const fn effective_directive(self) -> &'static str {
        match self {
            Self::Script | Self::Navigation => "script-src-elem",
            Self::ScriptAttribute => "script-src-attr",
            Self::Style => "style-src-elem",
            Self::StyleAttribute => "style-src-attr",
        }
    }

    const fn is_script(self) -> bool {
        matches!(
            self,
            Self::Script | Self::ScriptAttribute | Self::Navigation
        )
    }
}

/// A CSP violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// The violated directive's name.
    pub directive: String,
    /// The effective directive.
    pub effective_directive: String,
    /// The blocked URL, or `inline`, `eval`, `wasm-eval`.
    pub blocked_url: String,
    /// The violated policy, serialized.
    pub policy: String,
    /// The policy's disposition.
    pub disposition: Disposition,
    /// A sample of inline content (with `'report-sample'`), at most 40 characters.
    pub sample: String,
    /// The `report-uri` / `report-to` endpoints of the policy.
    pub report_endpoints: Vec<String>,
    /// The policy's `report-uri` URLs (unresolved).
    pub report_uri: Vec<String>,
    /// The policy's `report-to` endpoint group name. When present, `report-uri` is
    /// ignored (CSP 3 "report a violation").
    pub report_to: Option<String>,
}

/// The outcome of checking a request, response or inline content.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CspDecision {
    /// An enforced policy blocked it.
    pub blocked: bool,
    /// Violations to report (enforced and report-only).
    pub violations: Vec<Violation>,
}

impl CspList {
    /// An empty list.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            policies: Vec::new(),
        }
    }

    /// "Parse a response's Content Security Policies".
    #[must_use]
    pub fn from_headers(headers: &HeaderList) -> Self {
        let mut list = Self::new();
        for (name, disposition) in [
            ("content-security-policy", Disposition::Enforce),
            ("content-security-policy-report-only", Disposition::Report),
        ] {
            for value in headers.get_all(name) {
                let text = crate::headers::isomorphic_decode(value);
                for serialized in text.split(',') {
                    let policy = Policy::parse(serialized, PolicySource::Header, disposition);
                    if !policy.directives.is_empty() {
                        list.policies.push(policy);
                    }
                }
            }
        }
        list
    }

    /// Add policies from a `<meta http-equiv="Content-Security-Policy">` content.
    pub fn add_meta(&mut self, content: &str) {
        let policy = Policy::parse(content, PolicySource::Meta, Disposition::Enforce);
        if !policy.directives.is_empty() {
            self.policies.push(policy);
        }
    }

    /// Whether the list is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.policies.is_empty()
    }

    /// Whether an enforced policy has `upgrade-insecure-requests`.
    #[must_use]
    pub fn upgrade_insecure_requests(&self) -> bool {
        self.policies.iter().any(|p| {
            p.disposition == Disposition::Enforce
                && p.directive("upgrade-insecure-requests").is_some()
        })
    }

    /// "Should request be blocked by Content Security Policy?" (pre-request), for
    /// policies with `disposition` (`None` for all).
    #[must_use]
    pub fn check_request(
        &self,
        request: &Request,
        origin: &Origin,
        disposition: Option<Disposition>,
    ) -> CspDecision {
        let mut decision = CspDecision::default();
        let Some(effective) = effective_directive_for_request(request) else {
            return decision;
        };
        for policy in &self.policies {
            if disposition.is_some_and(|d| d != policy.disposition) {
                continue;
            }
            let Some(directive) = policy.governing(effective) else {
                continue;
            };
            if !pre_request_allows(directive, request, origin) {
                decision.record(policy, directive, effective, request.current_url().as_str());
            }
        }
        decision
    }

    /// "Should response to request be blocked by Content Security Policy?"
    /// (post-request), with the response's URL list.
    #[must_use]
    pub fn check_response(
        &self,
        request: &Request,
        response_urls: &[Url],
        origin: &Origin,
    ) -> CspDecision {
        let mut decision = CspDecision::default();
        let Some(effective) = effective_directive_for_request(request) else {
            return decision;
        };
        for policy in &self.policies {
            let Some(directive) = policy.governing(effective) else {
                continue;
            };
            if !post_request_allows(directive, request, response_urls, origin) {
                let blocked = response_urls
                    .last()
                    .map_or_else(String::new, |u| u.as_str().to_string());
                decision.record(policy, directive, effective, &blocked);
            }
        }
        decision
    }

    /// "Should element's inline type behavior be blocked?": `nonce` is the element's
    /// nonce (empty when not nonceable), `source` the inline text.
    #[must_use]
    pub fn check_inline(&self, inline: InlineType, nonce: &str, source: &str) -> CspDecision {
        let mut decision = CspDecision::default();
        let effective = inline.effective_directive();
        for policy in &self.policies {
            let Some(directive) = policy.governing(effective) else {
                continue;
            };
            if !element_matches(&directive.value, inline, nonce, source) {
                let sample = if directive
                    .value
                    .iter()
                    .any(|v| v.eq_ignore_ascii_case("'report-sample'"))
                {
                    source.chars().take(40).collect()
                } else {
                    String::new()
                };
                decision.record(policy, directive, effective, "inline");
                if let Some(last) = decision.violations.last_mut() {
                    last.sample = sample;
                }
            }
        }
        decision
    }

    /// "Can compile strings?" (`eval`, `new Function`).
    #[must_use]
    pub fn check_eval(&self) -> CspDecision {
        let mut decision = CspDecision::default();
        for policy in &self.policies {
            let Some(directive) = policy.governing("script-src") else {
                continue;
            };
            if !directive
                .value
                .iter()
                .any(|v| v.eq_ignore_ascii_case("'unsafe-eval'"))
            {
                decision.record(policy, directive, "script-src", "eval");
            }
        }
        decision
    }

    /// "Is base allowed for document?" (`base-uri`).
    #[must_use]
    pub fn check_base_uri(&self, base: &Url, origin: &Origin) -> CspDecision {
        self.check_single_directive("base-uri", base, origin)
    }

    /// The `form-action` navigation check.
    #[must_use]
    pub fn check_form_action(&self, action: &Url, origin: &Origin) -> CspDecision {
        self.check_single_directive("form-action", action, origin)
    }

    /// The `frame-src` / `child-src` navigation check for a nested navigable.
    #[must_use]
    pub fn check_frame_navigation(&self, url: &Url, origin: &Origin) -> CspDecision {
        let mut decision = CspDecision::default();
        for policy in &self.policies {
            let Some(directive) = policy.governing("frame-src") else {
                continue;
            };
            if !url_matches_source_list(url, &directive.value, origin, 0) {
                decision.record(policy, directive, "frame-src", url.as_str());
            }
        }
        decision
    }

    /// "Navigation response's `frame-ancestors` check": whether a document at `url` with
    /// this list may be shown in a frame whose ancestor documents (nearest first) have the
    /// origins `ancestors`. Only header policies carry `frame-ancestors` (a `<meta>` one is
    /// dropped when parsed); an opaque ancestor origin matches no source expression.
    #[must_use]
    pub fn check_frame_ancestors(&self, url: &Url, ancestors: &[Origin]) -> CspDecision {
        let mut decision = CspDecision::default();
        let origin = url.origin();
        for policy in &self.policies {
            let Some(directive) = policy.directive("frame-ancestors") else {
                continue;
            };
            let refused = ancestors.iter().any(|ancestor| {
                let ancestor_url = (!ancestor.is_opaque())
                    .then(|| Url::parse(&ancestor.ascii_serialization()).ok())
                    .flatten();
                !ancestor_url.is_some_and(|ancestor_url| {
                    url_matches_source_list(&ancestor_url, &directive.value, &origin, 0)
                })
            });
            if refused {
                decision.record(policy, directive, "frame-ancestors", url.as_str());
            }
        }
        decision
    }

    /// Whether the policies require Trusted Types for script sinks
    /// (`require-trusted-types-for 'script'`), enforced and report-only.
    #[must_use]
    pub fn trusted_types_requirement(&self) -> TrustedTypesRequirement {
        let mut requirement = TrustedTypesRequirement::default();
        for policy in &self.policies {
            if policy
                .directive("require-trusted-types-for")
                .is_some_and(|d| has_keyword(&d.value, "'script'"))
            {
                match policy.disposition {
                    Disposition::Enforce => requirement.enforce = true,
                    Disposition::Report => requirement.report = true,
                }
            }
        }
        requirement
    }

    /// "Should Trusted Type policy creation be blocked by Content Security Policy?": a
    /// policy named `name`, after the policies `created` (`trusted-types`: the allowed
    /// names, `*`, `'allow-duplicates'`, `'none'`).
    #[must_use]
    pub fn check_trusted_types_policy(&self, name: &str, created: &[String]) -> CspDecision {
        let mut decision = CspDecision::default();
        for policy in &self.policies {
            let Some(directive) = policy.directive("trusted-types") else {
                continue;
            };
            let names = &directive.value;
            let duplicate =
                created.iter().any(|c| c == name) && !has_keyword(names, "'allow-duplicates'");
            let listed = names.iter().any(|n| n == name || n == "*");
            if duplicate || !listed {
                decision.record(policy, directive, "trusted-types", "trusted-types-policy");
                if let Some(last) = decision.violations.last_mut() {
                    last.sample = name.chars().take(40).collect();
                }
            }
        }
        decision
    }

    /// "Should sink type mismatch violation be blocked by Content Security Policy?": a
    /// plain string reached the Trusted Types sink `sink` (`Element innerHTML`, `eval`,
    /// ...) while `require-trusted-types-for 'script'` applies. The sample is the sink
    /// and the start of `source`.
    #[must_use]
    pub fn check_trusted_types_sink(&self, sink: &str, source: &str) -> CspDecision {
        let mut decision = CspDecision::default();
        for policy in &self.policies {
            let Some(directive) = policy.directive("require-trusted-types-for") else {
                continue;
            };
            if !has_keyword(&directive.value, "'script'") {
                continue;
            }
            decision.record(
                policy,
                directive,
                "require-trusted-types-for",
                "trusted-types-sink",
            );
            if let Some(last) = decision.violations.last_mut() {
                let trimmed: String = source.chars().take(40).collect();
                last.sample = format!("{sink}|{trimmed}");
            }
        }
        decision
    }

    /// The sandboxing flags the enforced policies' `sandbox` directives set (HTML "parse a
    /// sandboxing directive"; CSP 3 "sandbox" initialization). Report-only policies and
    /// `<meta>` policies never sandbox.
    #[must_use]
    pub fn sandbox_flags(&self) -> SandboxFlags {
        self.policies
            .iter()
            .filter(|p| p.disposition == Disposition::Enforce && p.source == PolicySource::Header)
            .filter_map(|p| p.directive("sandbox"))
            .fold(SandboxFlags::NONE, |flags, directive| {
                flags.union(SandboxFlags::parse(&directive.value))
            })
    }

    fn check_single_directive(&self, name: &str, url: &Url, origin: &Origin) -> CspDecision {
        let mut decision = CspDecision::default();
        for policy in &self.policies {
            let Some(directive) = policy.directive(name) else {
                continue;
            };
            if !url_matches_source_list(url, &directive.value, origin, 0) {
                decision.record(policy, directive, name, url.as_str());
            }
        }
        decision
    }
}

/// Whether Trusted Types are required for script sinks, by disposition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TrustedTypesRequirement {
    /// An enforced policy requires them: a plain string at a sink is refused.
    pub enforce: bool,
    /// A report-only policy requires them: a plain string at a sink is reported.
    pub report: bool,
}

impl TrustedTypesRequirement {
    /// Whether either policy requires them (sinks run the default policy then).
    #[must_use]
    pub const fn any(self) -> bool {
        self.enforce || self.report
    }
}

/// A sandboxing flag set (HTML 7.1.3): what a sandboxed document may not do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SandboxFlags(u32);

impl SandboxFlags {
    /// No restrictions.
    pub const NONE: Self = Self(0);
    /// No navigating other browsing contexts (always set when sandboxed).
    pub const NAVIGATION: Self = Self(1);
    /// No auxiliary browsing contexts (popups); lifted by `allow-popups`.
    pub const AUXILIARY_NAVIGATION: Self = Self(1 << 1);
    /// No navigating the top-level traversable; lifted by `allow-top-navigation`.
    pub const TOP_LEVEL_NAVIGATION_WITHOUT_USER_ACTIVATION: Self = Self(1 << 2);
    /// No navigating the top-level traversable even with user activation; lifted by
    /// `allow-top-navigation` or `allow-top-navigation-by-user-activation`.
    pub const TOP_LEVEL_NAVIGATION_WITH_USER_ACTIVATION: Self = Self(1 << 3);
    /// No plugins (always set).
    pub const PLUGINS: Self = Self(1 << 4);
    /// The document has an opaque origin; lifted by `allow-same-origin`.
    pub const ORIGIN: Self = Self(1 << 5);
    /// No form submission; lifted by `allow-forms`.
    pub const FORMS: Self = Self(1 << 6);
    /// No pointer lock; lifted by `allow-pointer-lock`.
    pub const POINTER_LOCK: Self = Self(1 << 7);
    /// No scripts; lifted by `allow-scripts`.
    pub const SCRIPTS: Self = Self(1 << 8);
    /// No automatic features (autoplay, autofocus) (always set).
    pub const AUTOMATIC_FEATURES: Self = Self(1 << 9);
    /// No `document.domain` (always set).
    pub const DOCUMENT_DOMAIN: Self = Self(1 << 10);
    /// Auxiliary contexts inherit the sandbox; lifted by
    /// `allow-popups-to-escape-sandbox`.
    pub const PROPAGATES_TO_AUXILIARY: Self = Self(1 << 11);
    /// No modal dialogs (`alert`, `print`); lifted by `allow-modals`.
    pub const MODALS: Self = Self(1 << 12);
    /// No screen orientation lock; lifted by `allow-orientation-lock`.
    pub const ORIENTATION_LOCK: Self = Self(1 << 13);
    /// No presentation sessions; lifted by `allow-presentation`.
    pub const PRESENTATION: Self = Self(1 << 14);
    /// No downloads; lifted by `allow-downloads`.
    pub const DOWNLOADS: Self = Self(1 << 15);
    /// No navigating the top level to custom protocols; lifted by
    /// `allow-top-navigation-to-custom-protocols`.
    pub const CUSTOM_PROTOCOLS_NAVIGATION: Self = Self(1 << 16);
    /// Every flag.
    pub const ALL: Self = Self((1 << 17) - 1);

    /// Whether every flag of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The flags set in either.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether no flag is set (the document is not sandboxed).
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// "Parse a sandboxing directive": every flag, less those the `allow-*` tokens
    /// (ASCII case-insensitive) lift.
    #[must_use]
    pub fn parse(tokens: &[String]) -> Self {
        let has = |name: &str| tokens.iter().any(|t| t.eq_ignore_ascii_case(name));
        let mut flags = Self::ALL.0;
        let mut lift = |flag: Self| flags &= !flag.0;
        if has("allow-popups") {
            lift(Self::AUXILIARY_NAVIGATION);
        }
        if has("allow-top-navigation") {
            lift(Self::TOP_LEVEL_NAVIGATION_WITHOUT_USER_ACTIVATION);
            lift(Self::TOP_LEVEL_NAVIGATION_WITH_USER_ACTIVATION);
        }
        if has("allow-top-navigation-by-user-activation") {
            lift(Self::TOP_LEVEL_NAVIGATION_WITH_USER_ACTIVATION);
        }
        if has("allow-same-origin") {
            lift(Self::ORIGIN);
        }
        if has("allow-forms") {
            lift(Self::FORMS);
        }
        if has("allow-pointer-lock") {
            lift(Self::POINTER_LOCK);
        }
        if has("allow-scripts") {
            lift(Self::SCRIPTS);
        }
        if has("allow-popups-to-escape-sandbox") {
            lift(Self::PROPAGATES_TO_AUXILIARY);
        }
        if has("allow-modals") {
            lift(Self::MODALS);
        }
        if has("allow-orientation-lock") {
            lift(Self::ORIENTATION_LOCK);
        }
        if has("allow-presentation") {
            lift(Self::PRESENTATION);
        }
        if has("allow-downloads") {
            lift(Self::DOWNLOADS);
        }
        if has("allow-top-navigation-to-custom-protocols") {
            lift(Self::CUSTOM_PROTOCOLS_NAVIGATION);
        }
        Self(flags)
    }
}

impl CspDecision {
    fn record(
        &mut self,
        policy: &Policy,
        directive: &Directive,
        effective: &str,
        blocked_url: &str,
    ) {
        if policy.disposition == Disposition::Enforce {
            self.blocked = true;
        }
        let mut endpoints = Vec::new();
        for name in ["report-uri", "report-to"] {
            if let Some(d) = policy.directive(name) {
                endpoints.extend(d.value.iter().cloned());
            }
        }
        let report_uri = policy
            .directive("report-uri")
            .map(|d| d.value.clone())
            .unwrap_or_default();
        let report_to = policy
            .directive("report-to")
            .and_then(|d| d.value.first().cloned());
        self.violations.push(Violation {
            directive: directive.name.clone(),
            effective_directive: effective.to_string(),
            blocked_url: blocked_url.to_string(),
            policy: policy.serialize(),
            disposition: policy.disposition,
            sample: String::new(),
            report_endpoints: endpoints,
            report_uri,
            report_to,
        });
    }
}

/// "Get the effective directive for request". `None` for reports.
#[must_use]
pub const fn effective_directive_for_request(request: &Request) -> Option<&'static str> {
    if matches!(
        request.initiator,
        Initiator::Prefetch | Initiator::Prerender
    ) {
        return Some("default-src");
    }
    Some(match request.destination {
        Destination::Manifest => "manifest-src",
        Destination::Object | Destination::Embed => "object-src",
        Destination::Frame | Destination::IFrame => "frame-src",
        Destination::Audio | Destination::Track | Destination::Video => "media-src",
        Destination::Font => "font-src",
        Destination::Image => "img-src",
        Destination::Style => "style-src-elem",
        Destination::Script
        | Destination::Xslt
        | Destination::AudioWorklet
        | Destination::PaintWorklet => "script-src-elem",
        Destination::ServiceWorker | Destination::SharedWorker | Destination::Worker => {
            "worker-src"
        }
        Destination::Report | Destination::Document => return None,
        _ => "connect-src",
    })
}

/// "Get the effective directive fallback list".
#[must_use]
pub fn fallback_list(effective: &str) -> &'static [&'static str] {
    match effective {
        "script-src-elem" => &["script-src-elem", "script-src", "default-src"],
        "script-src-attr" => &["script-src-attr", "script-src", "default-src"],
        "script-src" => &["script-src", "default-src"],
        "style-src-elem" => &["style-src-elem", "style-src", "default-src"],
        "style-src-attr" => &["style-src-attr", "style-src", "default-src"],
        "style-src" => &["style-src", "default-src"],
        "worker-src" => &["worker-src", "child-src", "script-src", "default-src"],
        "connect-src" => &["connect-src", "default-src"],
        "manifest-src" => &["manifest-src", "default-src"],
        "object-src" => &["object-src", "default-src"],
        "frame-src" => &["frame-src", "child-src", "default-src"],
        "media-src" => &["media-src", "default-src"],
        "font-src" => &["font-src", "default-src"],
        "img-src" => &["img-src", "default-src"],
        "child-src" => &["child-src", "default-src"],
        "default-src" => &["default-src"],
        _ => &[],
    }
}

fn is_script_directive(name: &str) -> bool {
    matches!(
        name,
        "script-src" | "script-src-elem" | "default-src" | "worker-src"
    )
}

fn has_keyword(list: &[String], keyword: &str) -> bool {
    list.iter().any(|v| v.eq_ignore_ascii_case(keyword))
}

fn pre_request_allows(directive: &Directive, request: &Request, origin: &Origin) -> bool {
    let list = &directive.value;
    let url = request.current_url();
    let redirects = request.redirect_count;
    let scriptish = is_script_directive(&directive.name) && request.destination.is_script_like();
    if scriptish {
        if nonce_matches(&request.cryptographic_nonce, list) {
            return true;
        }
        if integrity_matches(&request.integrity, list) {
            return true;
        }
        if has_keyword(list, "'strict-dynamic'") {
            return request.parser_metadata != ParserMetadata::ParserInserted;
        }
        return url_matches_source_list(url, list, origin, redirects);
    }
    if matches!(directive.name.as_str(), "style-src" | "style-src-elem")
        && nonce_matches(&request.cryptographic_nonce, list)
    {
        return true;
    }
    url_matches_source_list(url, list, origin, redirects)
}

fn post_request_allows(
    directive: &Directive,
    request: &Request,
    urls: &[Url],
    origin: &Origin,
) -> bool {
    let list = &directive.value;
    let scriptish = is_script_directive(&directive.name) && request.destination.is_script_like();
    if scriptish {
        if nonce_matches(&request.cryptographic_nonce, list) {
            return true;
        }
        if integrity_matches(&request.integrity, list) {
            return true;
        }
        if has_keyword(list, "'strict-dynamic'") {
            return request.parser_metadata != ParserMetadata::ParserInserted;
        }
    } else if matches!(directive.name.as_str(), "style-src" | "style-src-elem")
        && nonce_matches(&request.cryptographic_nonce, list)
    {
        return true;
    }
    urls.last()
        .is_none_or(|url| url_matches_source_list(url, list, origin, request.redirect_count))
}

/// "Does nonce match source list?".
#[must_use]
pub fn nonce_matches(nonce: &str, list: &[String]) -> bool {
    if nonce.is_empty() {
        return false;
    }
    list.iter()
        .filter_map(|e| nonce_value(e))
        .any(|value| value == nonce)
}

fn nonce_value(expression: &str) -> Option<&str> {
    let inner = expression.strip_prefix('\'')?.strip_suffix('\'')?;
    if inner.len() < 6 || !inner[..6].eq_ignore_ascii_case("nonce-") {
        return None;
    }
    let value = &inner[6..];
    is_base64_value(value).then_some(value)
}

fn hash_value(expression: &str) -> Option<(sri::Algorithm, &str)> {
    let inner = expression.strip_prefix('\'')?.strip_suffix('\'')?;
    let (algorithm, value) = inner.split_once('-')?;
    let algorithm = sri::Algorithm::parse(algorithm)?;
    is_base64_value(value).then_some((algorithm, value))
}

fn is_base64_value(value: &str) -> bool {
    let trimmed = value.trim_end_matches('=');
    !trimmed.is_empty()
        && value.len() - trimmed.len() <= 2
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_'))
}

fn normalize_base64(value: &str) -> String {
    value
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect()
}

fn integrity_matches(integrity: &str, list: &[String]) -> bool {
    let hashes: Vec<(sri::Algorithm, String)> = list
        .iter()
        .filter_map(|e| hash_value(e))
        .map(|(a, v)| (a, normalize_base64(v)))
        .collect();
    if hashes.is_empty() {
        return false;
    }
    let metadata = sri::parse_metadata(integrity);
    !metadata.is_empty()
        && metadata.iter().all(|item| {
            hashes
                .iter()
                .any(|(a, v)| *a == item.algorithm && *v == normalize_base64(&item.value))
        })
}

/// "Does element match source list for type and source?".
#[must_use]
pub fn element_matches(list: &[String], inline: InlineType, nonce: &str, source: &str) -> bool {
    let has_nonce_or_hash = list
        .iter()
        .any(|e| nonce_value(e).is_some() || hash_value(e).is_some());
    let allows_all_inline = has_keyword(list, "'unsafe-inline'")
        && !has_nonce_or_hash
        && !(inline.is_script() && has_keyword(list, "'strict-dynamic'"));
    if allows_all_inline {
        return true;
    }
    if matches!(inline, InlineType::Script | InlineType::Style) && nonce_matches(nonce, list) {
        return true;
    }
    let unsafe_hashes = has_keyword(list, "'unsafe-hashes'");
    if matches!(inline, InlineType::Script | InlineType::Style) || unsafe_hashes {
        for (algorithm, expected) in list.iter().filter_map(|e| hash_value(e)) {
            let actual = crate::base64::encode(&algorithm.digest(source.as_bytes()));
            if normalize_base64(&actual) == normalize_base64(expected) {
                return true;
            }
        }
    }
    false
}

/// "Does url match source list in origin with redirect count?".
#[must_use]
pub fn url_matches_source_list(
    url: &Url,
    list: &[String],
    origin: &Origin,
    redirect_count: u32,
) -> bool {
    if list.is_empty() || (list.len() == 1 && list[0].eq_ignore_ascii_case("'none'")) {
        return false;
    }
    list.iter()
        .any(|expression| url_matches_expression(url, expression, origin, redirect_count))
}

/// "scheme-part matching".
fn scheme_part_matches(a: &str, b: &str) -> bool {
    let a = a.to_ascii_lowercase();
    let b = b.to_ascii_lowercase();
    a == b
        || (a == "http" && b == "https")
        || (a == "ws" && matches!(b.as_str(), "wss" | "http" | "https"))
        || (a == "wss" && b == "https")
}

fn is_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

struct HostSource<'a> {
    scheme: Option<&'a str>,
    host: &'a str,
    port: Option<&'a str>,
    path: Option<&'a str>,
}

fn parse_host_source(expression: &str) -> Option<HostSource<'_>> {
    let (scheme, rest) = match expression.find("://") {
        Some(i) => {
            let scheme = &expression[..i];
            if !is_scheme(scheme) {
                return None;
            }
            (Some(scheme), &expression[i + 3..])
        }
        None => (None, expression),
    };
    let host_end = rest.find([':', '/']).unwrap_or(rest.len());
    let host = &rest[..host_end];
    if host.is_empty() {
        return None;
    }
    if host != "*" {
        let labels = host.strip_prefix("*.").unwrap_or(host);
        let labels = labels.strip_suffix('.').unwrap_or(labels);
        if labels.is_empty()
            || !labels
                .split('.')
                .all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        {
            return None;
        }
    }
    let mut rest = &rest[host_end..];
    let mut port = None;
    if let Some(after) = rest.strip_prefix(':') {
        let end = after.find('/').unwrap_or(after.len());
        let p = &after[..end];
        if p.is_empty() || (p != "*" && !p.bytes().all(|b| b.is_ascii_digit())) {
            return None;
        }
        port = Some(p);
        rest = &after[end..];
    }
    let path = if rest.is_empty() {
        None
    } else {
        if !rest.starts_with('/') || rest.contains([',', ';']) {
            return None;
        }
        Some(rest)
    };
    Some(HostSource {
        scheme,
        host,
        port,
        path,
    })
}

fn host_part_matches(pattern: &str, host: HostRef<'_>) -> bool {
    let pattern = pattern.strip_suffix('.').unwrap_or(pattern);
    let host_text = match host {
        HostRef::Domain(d) => d.strip_suffix('.').unwrap_or(d).to_string(),
        HostRef::Ipv4(_) | HostRef::Ipv6(_) => {
            return host.to_string().eq_ignore_ascii_case(pattern);
        }
        _ => return false,
    };
    if pattern == "*" {
        return true;
    }
    if let Some(remaining) = pattern.strip_prefix('*') {
        return host_text.len() > remaining.len()
            && host_text
                .to_ascii_lowercase()
                .ends_with(&remaining.to_ascii_lowercase());
    }
    pattern.eq_ignore_ascii_case(&host_text)
}

fn port_part_matches(port: Option<&str>, url: &Url) -> bool {
    let input = port.unwrap_or("");
    if input == "*" {
        return true;
    }
    let normalized: Option<u16> = if input.is_empty() {
        None
    } else {
        match input.parse() {
            Ok(p) => Some(p),
            Err(_) => return false,
        }
    };
    let url_port = crate::site::explicit_port(url);
    if normalized == url_port {
        return true;
    }
    if url_port.is_none() {
        let default = switchy_url::default_port(url.scheme());
        if normalized == default {
            return true;
        }
        // An `http` source on port 80 also covers the `https` default port.
        if normalized == Some(80) && url.scheme() == "https" {
            return true;
        }
    }
    false
}

fn path_part_matches(path_a: &str, path_b: &str) -> bool {
    if path_a.is_empty() || (path_a == "/" && path_b.is_empty()) {
        return true;
    }
    let exact = !path_a.ends_with('/');
    let mut list_a: Vec<&str> = path_a.split('/').collect();
    let list_b: Vec<&str> = path_b.split('/').collect();
    if list_a.len() > list_b.len() {
        return false;
    }
    if exact && list_a.len() != list_b.len() {
        return false;
    }
    if !exact {
        list_a.pop();
    }
    list_a.iter().zip(list_b.iter()).all(|(a, b)| {
        switchy_url::percent::decode(a.as_bytes()) == switchy_url::percent::decode(b.as_bytes())
    })
}

/// "Does url match expression in origin with redirect count?".
#[must_use]
pub fn url_matches_expression(
    url: &Url,
    expression: &str,
    origin: &Origin,
    redirect_count: u32,
) -> bool {
    let url_scheme = url.scheme();
    if expression == "*" {
        let origin_scheme = match origin {
            Origin::Tuple { scheme, .. } => Some(scheme.as_str()),
            Origin::Opaque => None,
        };
        return matches!(url_scheme, "http" | "https" | "ws" | "wss")
            || origin_scheme == Some(url_scheme);
    }
    if let Some(scheme) = expression.strip_suffix(':')
        && is_scheme(scheme)
    {
        return scheme_part_matches(scheme, url_scheme);
    }
    if expression.eq_ignore_ascii_case("'self'") {
        return self_matches(url, origin);
    }
    if expression.starts_with('\'') {
        return false;
    }
    let Some(source) = parse_host_source(expression) else {
        return false;
    };
    let Some(host) = url.host() else {
        return false;
    };
    let scheme = match (source.scheme, origin) {
        (Some(scheme), _) => scheme,
        (None, Origin::Tuple { scheme, .. }) => scheme.as_str(),
        (None, Origin::Opaque) => return false,
    };
    if !scheme_part_matches(scheme, url_scheme) {
        return false;
    }
    if !host_part_matches(source.host, host) {
        return false;
    }
    if !port_part_matches(source.port, url) {
        return false;
    }
    if let Some(path) = source.path
        && redirect_count == 0
        && !path_part_matches(path, url.path())
    {
        return false;
    }
    true
}

fn self_matches(url: &Url, origin: &Origin) -> bool {
    let url_origin = url.origin();
    if origin.same_origin(&url_origin) {
        return true;
    }
    let (
        Origin::Tuple {
            scheme: os,
            host: oh,
            port: op,
        },
        Origin::Tuple {
            scheme: us,
            host: uh,
            port: up,
        },
    ) = (origin, &url_origin)
    else {
        return false;
    };
    if oh != uh {
        return false;
    }
    let ports_ok = op == up || (op.is_none() && up.is_none());
    if !ports_ok {
        return false;
    }
    matches!(us.as_str(), "https" | "wss") || (os == "http" && matches!(us.as_str(), "http" | "ws"))
}

#[cfg(test)]
mod tests {
    use switchy_url::Url;

    use super::{
        CspList, Disposition, InlineType, Policy, PolicySource, SandboxFlags,
        url_matches_source_list,
    };
    use crate::headers::HeaderList;

    fn header_list(enforced: &str, report_only: &str) -> CspList {
        let mut headers = HeaderList::new();
        if !enforced.is_empty() {
            headers.append("content-security-policy", enforced.as_bytes().to_vec());
        }
        if !report_only.is_empty() {
            headers.append(
                "content-security-policy-report-only",
                report_only.as_bytes().to_vec(),
            );
        }
        CspList::from_headers(&headers)
    }

    #[test]
    fn frame_ancestors_checks_every_ancestor() {
        let url = Url::parse("https://a.test/framed").unwrap();
        let origin = |text: &str| Url::parse(text).unwrap().origin();
        let csp = header_list("frame-ancestors 'self' https://b.test", "");
        assert!(!csp.check_frame_ancestors(&url, &[]).blocked);
        assert!(
            !csp.check_frame_ancestors(
                &url,
                &[origin("https://a.test/"), origin("https://b.test/")]
            )
            .blocked
        );
        let decision = csp.check_frame_ancestors(
            &url,
            &[origin("https://a.test/"), origin("https://c.test/")],
        );
        assert!(decision.blocked);
        assert_eq!(
            decision.violations[0].effective_directive,
            "frame-ancestors"
        );
        assert!(
            csp.check_frame_ancestors(&url, &[super::Origin::Opaque])
                .blocked
        );
        assert!(
            header_list("frame-ancestors 'none'", "")
                .check_frame_ancestors(&url, &[origin("https://a.test/")])
                .blocked
        );
        // Report-only: reported, not blocked.
        let report = header_list("", "frame-ancestors 'none'")
            .check_frame_ancestors(&url, &[origin("https://a.test/")]);
        assert!(!report.blocked);
        assert_eq!(report.violations.len(), 1);
        // A <meta> policy drops it.
        let mut meta = CspList::new();
        meta.add_meta("frame-ancestors 'none'");
        assert!(
            !meta
                .check_frame_ancestors(&url, &[origin("https://c.test/")])
                .blocked
        );
    }

    #[test]
    fn sandbox_sets_every_flag_but_the_allowed_ones() {
        assert!(header_list("script-src *", "").sandbox_flags().is_empty());
        let all = header_list("sandbox", "").sandbox_flags();
        assert_eq!(all, SandboxFlags::ALL);
        let flags = header_list("sandbox allow-scripts ALLOW-FORMS", "").sandbox_flags();
        assert!(!flags.contains(SandboxFlags::SCRIPTS));
        assert!(!flags.contains(SandboxFlags::FORMS));
        assert!(flags.contains(SandboxFlags::ORIGIN));
        assert!(flags.contains(SandboxFlags::PLUGINS));
        let top =
            header_list("sandbox allow-top-navigation-by-user-activation", "").sandbox_flags();
        assert!(top.contains(SandboxFlags::TOP_LEVEL_NAVIGATION_WITHOUT_USER_ACTIVATION));
        assert!(!top.contains(SandboxFlags::TOP_LEVEL_NAVIGATION_WITH_USER_ACTIVATION));
        // Report-only and <meta> policies never sandbox.
        assert!(header_list("", "sandbox").sandbox_flags().is_empty());
        let mut meta = CspList::new();
        meta.add_meta("sandbox");
        assert!(meta.sandbox_flags().is_empty());
        // Two policies: the union of their restrictions.
        let both = header_list("sandbox allow-scripts, sandbox allow-forms", "").sandbox_flags();
        assert!(both.contains(SandboxFlags::SCRIPTS) && both.contains(SandboxFlags::FORMS));
    }

    #[test]
    fn trusted_types_requirements_policies_and_sinks() {
        let csp = header_list(
            "require-trusted-types-for 'script'; trusted-types one two",
            "require-trusted-types-for 'script'",
        );
        let requirement = csp.trusted_types_requirement();
        assert!(requirement.enforce && requirement.report);
        assert!(
            !header_list("script-src 'self'", "")
                .trusted_types_requirement()
                .any()
        );

        assert!(!csp.check_trusted_types_policy("one", &[]).blocked);
        let refused = csp.check_trusted_types_policy("three", &[]);
        assert!(refused.blocked);
        assert_eq!(refused.violations[0].effective_directive, "trusted-types");
        assert_eq!(refused.violations[0].blocked_url, "trusted-types-policy");
        assert_eq!(refused.violations[0].sample, "three");
        // Duplicates need 'allow-duplicates'; '*' allows any name.
        assert!(
            csp.check_trusted_types_policy("one", &["one".to_string()])
                .blocked
        );
        let lax = header_list("trusted-types * 'allow-duplicates'", "");
        assert!(
            !lax.check_trusted_types_policy("x", &["x".to_string()])
                .blocked
        );
        assert!(
            header_list("trusted-types 'none'", "")
                .check_trusted_types_policy("x", &[])
                .blocked
        );
        // No trusted-types directive: any policy.
        assert!(
            !header_list("script-src *", "")
                .check_trusted_types_policy("x", &[])
                .blocked
        );

        let sink =
            csp.check_trusted_types_sink("Element innerHTML", "<img src=x onerror=alert(1)>");
        assert!(sink.blocked);
        assert_eq!(sink.violations.len(), 2);
        assert_eq!(
            sink.violations[0].effective_directive,
            "require-trusted-types-for"
        );
        assert_eq!(sink.violations[0].blocked_url, "trusted-types-sink");
        assert_eq!(
            sink.violations[0].sample,
            "Element innerHTML|<img src=x onerror=alert(1)>"
        );
        let report_only = header_list("", "require-trusted-types-for 'script'");
        assert!(!report_only.check_trusted_types_sink("eval", "1").blocked);
    }

    #[test]
    fn violations_carry_report_uri_and_report_to_apart() {
        let csp = header_list("script-src 'none'; report-uri /a /b; report-to group", "");
        let violation = &csp.check_eval().violations[0];
        assert_eq!(
            violation.report_uri,
            vec!["/a".to_string(), "/b".to_string()]
        );
        assert_eq!(violation.report_to.as_deref(), Some("group"));
    }

    fn list(v: &str) -> Vec<String> {
        v.split(' ').map(str::to_string).collect()
    }

    #[test]
    fn parses() {
        let p = Policy::parse(
            " script-src 'self'  https:; SCRIPT-SRC none ; img-src *;;",
            PolicySource::Header,
            Disposition::Enforce,
        );
        assert_eq!(p.directives.len(), 2);
        assert_eq!(
            p.directive("script-src").unwrap().value,
            vec!["'self'", "https:"]
        );
    }

    #[test]
    fn source_matching() {
        let origin = Url::parse("https://example.com/").unwrap().origin();
        let m = |u: &str, l: &str| {
            url_matches_source_list(&Url::parse(u).unwrap(), &list(l), &origin, 0)
        };
        assert!(m("https://example.com/a.js", "'self'"));
        assert!(!m("https://evil.com/a.js", "'self'"));
        assert!(m("https://a.cdn.com/x", "*.cdn.com"));
        assert!(!m("https://cdn.com/x", "*.cdn.com"));
        assert!(m("https://cdn.com/x", "http://cdn.com"));
        assert!(!m("http://cdn.com/x", "https://cdn.com"));
        assert!(m("https://cdn.com/js/a.js", "cdn.com/js/"));
        assert!(!m("https://cdn.com/css/a.js", "cdn.com/js/"));
        assert!(m("https://cdn.com/js/a.js", "cdn.com/js/a.js"));
        assert!(!m("https://cdn.com:8443/x", "cdn.com"));
        assert!(m("https://cdn.com:8443/x", "cdn.com:*"));
        assert!(m("data:image/png,x", "data:"));
        assert!(!m("data:image/png,x", "*"));
        assert!(!m("https://example.com/", "'none'"));
    }

    #[test]
    fn inline_checks() {
        let mut csp = CspList::new();
        csp.add_meta(
            "script-src 'nonce-abc' 'sha256-qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng='",
        );
        assert!(!csp.check_inline(InlineType::Script, "abc", "x").blocked);
        assert!(csp.check_inline(InlineType::Script, "nope", "x").blocked);
        // sha256("alert(1)")... the hash above is of "alert('Hello, world.');".
        assert!(
            !csp.check_inline(InlineType::Script, "", "alert('Hello, world.');")
                .blocked
        );
        let mut csp = CspList::new();
        csp.add_meta("script-src 'unsafe-inline' 'nonce-abc'");
        assert!(csp.check_inline(InlineType::Script, "", "x").blocked);
        let mut csp = CspList::new();
        csp.add_meta("style-src 'unsafe-inline'");
        assert!(
            !csp.check_inline(InlineType::StyleAttribute, "", "color:red")
                .blocked
        );
        assert_eq!(csp.check_eval().violations, Vec::new());
    }
}
