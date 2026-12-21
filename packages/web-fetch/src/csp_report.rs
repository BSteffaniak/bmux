//! CSP violation reports (CSP 3 "report a violation", Reporting API).
//!
//! A [`Violation`] from [`crate::csp`] plus where it happened ([`ReportContext`]) becomes:
//!
//! * the fields of a `SecurityPolicyViolationEvent` ([`ViolationEvent`]), which the
//!   document fires at the element or document;
//! * requests to the policy's endpoints ([`report_requests`]): with `report-to`, one
//!   `application/reports+json` POST to the endpoint the response's `Reporting-Endpoints`
//!   header names ([`ReportingEndpoints`]); otherwise one `application/csp-report` POST
//!   per `report-uri` URL.
//!
//! Reports are fetched with destination `report`, mode `no-cors`, credentials
//! `same-origin` and `keepalive`, so they pass through the same fetch seam as everything
//! else (the page policy, mixed content); CSP itself never governs them.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use switchy_url::Url;

use crate::csp::{Disposition, Violation};
use crate::headers::HeaderList;
use crate::request::{CredentialsMode, Destination, Mode, Request};

/// Where a violation happened, for its report and event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportContext {
    /// The document's URL.
    pub document_url: Url,
    /// The document's referrer (empty for none).
    pub referrer: String,
    /// The HTTP status of the document's response (0 when not fetched over HTTP).
    pub status_code: u16,
    /// The script that caused it, when known.
    pub source_file: Option<Url>,
    /// Its line (1-based, 0 when unknown).
    pub line_number: u32,
    /// Its column (1-based, 0 when unknown).
    pub column_number: u32,
    /// The `User-Agent` reports carry.
    pub user_agent: String,
}

impl ReportContext {
    /// A context for a document at `document_url` with nothing else known.
    #[must_use]
    pub const fn new(document_url: Url) -> Self {
        Self {
            document_url,
            referrer: String::new(),
            status_code: 0,
            source_file: None,
            line_number: 0,
            column_number: 0,
            user_agent: String::new(),
        }
    }
}

/// "Strip URL for use in reports": `url` without its fragment and credentials; for a URL
/// whose scheme is not HTTP(S), the scheme only.
#[must_use]
pub fn strip_url_for_reports(url: &Url) -> String {
    if !matches!(url.scheme(), "http" | "https") {
        return url.scheme().to_string();
    }
    let mut url = url.clone();
    url.set_username("");
    url.set_password("");
    url.without_fragment().to_string()
}

/// The blocked URL a report carries: `inline`, `eval`, `wasm-eval` and `trusted-types-*`
/// as they are, URLs stripped for reports.
fn blocked_uri(violation: &Violation) -> String {
    Url::parse(&violation.blocked_url).map_or_else(
        |_| violation.blocked_url.clone(),
        |url| strip_url_for_reports(&url),
    )
}

/// The fields of a `SecurityPolicyViolationEvent` (and of a report body).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViolationEvent {
    /// `documentURI`.
    pub document_uri: String,
    /// `referrer`.
    pub referrer: String,
    /// `blockedURI`.
    pub blocked_uri: String,
    /// `effectiveDirective` (also `violatedDirective`).
    pub effective_directive: String,
    /// `originalPolicy`.
    pub original_policy: String,
    /// `sourceFile`.
    pub source_file: String,
    /// `sample`.
    pub sample: String,
    /// `disposition`: `enforce` or `report`.
    pub disposition: &'static str,
    /// `statusCode`.
    pub status_code: u16,
    /// `lineNumber`.
    pub line_number: u32,
    /// `columnNumber`.
    pub column_number: u32,
}

impl ViolationEvent {
    /// The event fields for `violation` in `context`.
    #[must_use]
    pub fn new(violation: &Violation, context: &ReportContext) -> Self {
        Self {
            document_uri: strip_url_for_reports(&context.document_url),
            referrer: context.referrer.clone(),
            blocked_uri: blocked_uri(violation),
            effective_directive: violation.effective_directive.clone(),
            original_policy: violation.policy.clone(),
            source_file: context
                .source_file
                .as_ref()
                .map(strip_url_for_reports)
                .unwrap_or_default(),
            sample: violation.sample.clone(),
            disposition: match violation.disposition {
                Disposition::Enforce => "enforce",
                Disposition::Report => "report",
            },
            status_code: context.status_code,
            line_number: context.line_number,
            column_number: context.column_number,
        }
    }

    /// The `application/csp-report` body (`report-uri`).
    #[must_use]
    pub fn csp_report_json(&self) -> String {
        let mut out = String::from("{\"csp-report\":{");
        let fields: [(&str, Json<'_>); 11] = [
            ("document-uri", Json::Str(&self.document_uri)),
            ("referrer", Json::Str(&self.referrer)),
            ("violated-directive", Json::Str(&self.effective_directive)),
            ("effective-directive", Json::Str(&self.effective_directive)),
            ("original-policy", Json::Str(&self.original_policy)),
            ("disposition", Json::Str(self.disposition)),
            ("blocked-uri", Json::Str(&self.blocked_uri)),
            ("line-number", Json::Num(self.line_number.into())),
            ("column-number", Json::Num(self.column_number.into())),
            ("source-file", Json::Str(&self.source_file)),
            ("status-code", Json::Num(self.status_code.into())),
        ];
        write_fields(&mut out, &fields);
        out.push_str(",\"script-sample\":");
        write_string(&mut out, &self.sample);
        out.push_str("}}");
        out
    }

    /// The Reporting API body of a `csp-violation` report (camel-case fields).
    #[must_use]
    pub fn report_body_json(&self) -> String {
        let mut out = String::from("{");
        let fields: [(&str, Json<'_>); 11] = [
            ("documentURL", Json::Str(&self.document_uri)),
            ("referrer", Json::Str(&self.referrer)),
            ("blockedURL", Json::Str(&self.blocked_uri)),
            ("effectiveDirective", Json::Str(&self.effective_directive)),
            ("originalPolicy", Json::Str(&self.original_policy)),
            ("sourceFile", Json::Str(&self.source_file)),
            ("sample", Json::Str(&self.sample)),
            ("disposition", Json::Str(self.disposition)),
            ("statusCode", Json::Num(self.status_code.into())),
            ("lineNumber", Json::Num(self.line_number.into())),
            ("columnNumber", Json::Num(self.column_number.into())),
        ];
        write_fields(&mut out, &fields);
        out.push('}');
        out
    }
}

enum Json<'a> {
    Str(&'a str),
    Num(u64),
}

fn write_fields(out: &mut String, fields: &[(&str, Json<'_>)]) {
    for (i, (name, value)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_string(out, name);
        out.push(':');
        match value {
            Json::Str(text) => write_string(out, text),
            Json::Num(n) => {
                let _ = write!(out, "{n}");
            }
        }
    }
}

/// `text` as a JSON string literal.
fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A response's `Reporting-Endpoints` (Reporting API): endpoint names and their URLs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReportingEndpoints {
    endpoints: BTreeMap<String, Url>,
}

impl ReportingEndpoints {
    /// The endpoints the `Reporting-Endpoints` headers of a response at `base` declare:
    /// a structured-field dictionary of names to string URLs, resolved against `base`.
    /// Members that are not strings, URLs that do not parse and URLs that are not
    /// potentially trustworthy (HTTPS, or a local host) are ignored.
    #[must_use]
    pub fn from_headers(headers: &HeaderList, base: &Url) -> Self {
        let mut endpoints = BTreeMap::new();
        for value in headers.get_all("reporting-endpoints") {
            let text = crate::headers::isomorphic_decode(value);
            for (name, url) in parse_string_dictionary(&text) {
                let Ok(url) = Url::parse_with_base(&url, Some(base)) else {
                    continue;
                };
                if trustworthy(&url) {
                    endpoints.insert(name, url);
                }
            }
        }
        Self { endpoints }
    }

    /// The endpoint named `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Url> {
        self.endpoints.get(name)
    }

    /// Whether no endpoint is declared.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }
}

/// "Potentially trustworthy" for report endpoints: `https`, `wss`, or a loopback host.
fn trustworthy(url: &Url) -> bool {
    match url.scheme() {
        "https" | "wss" => true,
        "http" | "ws" => matches!(url.host_str(), "localhost" | "127.0.0.1" | "[::1]"),
        _ => false,
    }
}

/// The `key="string"` members of an RFC 8941 dictionary (later duplicates win; members
/// with other value types, and the rest of a malformed field, are skipped).
fn parse_string_dictionary(text: &str) -> Vec<(String, String)> {
    let mut members: Vec<(String, String)> = Vec::new();
    let mut rest = text.trim_start_matches([' ', '\t']);
    while !rest.is_empty() {
        let key_end = rest
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || "_-.*".contains(c)))
            .unwrap_or(rest.len());
        let key = &rest[..key_end];
        if key.is_empty() || !key.starts_with(|c: char| c.is_ascii_lowercase() || c == '*') {
            break;
        }
        rest = &rest[key_end..];
        let mut value = None;
        if let Some(after) = rest.strip_prefix('=') {
            if let Some((string, after_string)) = parse_sf_string(after) {
                value = Some(string);
                rest = after_string;
            } else {
                // Another item type: skip to the next member.
                rest = after.find(',').map_or("", |i| &after[i..]);
            }
        }
        // Parameters are ignored.
        while let Some(after) = rest.strip_prefix(';') {
            rest = after.find([',', ';']).map_or("", |i| &after[i..]);
        }
        if let Some(value) = value {
            members.retain(|(k, _)| k != key);
            members.push((key.to_string(), value));
        }
        rest = rest.trim_start_matches([' ', '\t']);
        match rest.strip_prefix(',') {
            Some(after) => rest = after.trim_start_matches([' ', '\t']),
            None => break,
        }
    }
    members
}

/// An RFC 8941 string at the start of `text`, and what follows it.
fn parse_sf_string(text: &str) -> Option<(String, &str)> {
    let mut chars = text.strip_prefix('"')?.char_indices();
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some((_, escaped @ ('"' | '\\'))) => out.push(escaped),
                _ => return None,
            },
            '"' => return Some((out, &text[i + 2..])),
            ' '..='~' => out.push(c),
            _ => return None,
        }
    }
    None
}

/// A report to send: where, as what, and the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportDelivery {
    /// The endpoint.
    pub url: Url,
    /// `application/reports+json` or `application/csp-report`.
    pub content_type: &'static str,
    /// The JSON body.
    pub body: String,
}

impl ReportDelivery {
    /// The request that sends it: `POST`, destination `report`, mode `no-cors`,
    /// credentials `same-origin`, `keepalive`, the body's content type.
    #[must_use]
    pub fn request(&self) -> Request {
        let mut request = Request::new(self.url.clone())
            .with_method("POST")
            .with_mode(Mode::NoCors)
            .with_destination(Destination::Report)
            .with_credentials(CredentialsMode::SameOrigin)
            .with_header("Content-Type", self.content_type)
            .with_body(self.body.clone().into_bytes());
        request.keepalive = true;
        request
    }
}

/// The reports `violation` sends.
///
/// One to its `report-to` endpoint when the policy names one (and `endpoints` declares
/// it), otherwise one per `report-uri` URL (resolved against the document URL; ones that
/// do not parse are skipped).
#[must_use]
pub fn report_requests(
    violation: &Violation,
    context: &ReportContext,
    endpoints: &ReportingEndpoints,
) -> Vec<ReportDelivery> {
    let event = ViolationEvent::new(violation, context);
    if let Some(group) = &violation.report_to {
        let Some(url) = endpoints.get(group) else {
            return Vec::new();
        };
        let mut body = String::from("[{\"type\":\"csp-violation\",\"age\":0,\"url\":");
        write_string(&mut body, &event.document_uri);
        body.push_str(",\"user_agent\":");
        write_string(&mut body, &context.user_agent);
        body.push_str(",\"body\":");
        body.push_str(&event.report_body_json());
        body.push_str("}]");
        return vec![ReportDelivery {
            url: url.clone(),
            content_type: "application/reports+json",
            body,
        }];
    }
    violation
        .report_uri
        .iter()
        .filter_map(|uri| Url::parse_with_base(uri, Some(&context.document_url)).ok())
        .map(|url| ReportDelivery {
            url,
            content_type: "application/csp-report",
            body: event.csp_report_json(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::csp::{CspList, InlineType};

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn violation(header: &str) -> Violation {
        let mut headers = HeaderList::new();
        headers.append("content-security-policy", header.as_bytes().to_vec());
        let list = CspList::from_headers(&headers);
        list.check_inline(InlineType::Script, "", "alert(1)")
            .violations
            .remove(0)
    }

    #[test]
    fn strips_fragments_credentials_and_non_http_urls() {
        assert_eq!(
            strip_url_for_reports(&url("https://u:p@a.test/x?q#frag")),
            "https://a.test/x?q"
        );
        assert_eq!(strip_url_for_reports(&url("data:text/plain,hi")), "data");
    }

    #[test]
    fn report_uri_sends_a_csp_report_per_url() {
        let v = violation("script-src 'self' 'report-sample'; report-uri /csp https://r.test/r");
        let mut context = ReportContext::new(url("https://a.test/page#x"));
        context.status_code = 200;
        let deliveries = report_requests(&v, &context, &ReportingEndpoints::default());
        assert_eq!(deliveries.len(), 2);
        assert_eq!(deliveries[0].url.as_str(), "https://a.test/csp");
        assert_eq!(deliveries[0].content_type, "application/csp-report");
        let body: serde_json::Value = serde_json::from_str(&deliveries[0].body).unwrap();
        let report = &body["csp-report"];
        assert_eq!(report["document-uri"], "https://a.test/page");
        assert_eq!(report["blocked-uri"], "inline");
        assert_eq!(report["effective-directive"], "script-src-elem");
        assert_eq!(report["disposition"], "enforce");
        assert_eq!(report["status-code"], 200);
        assert_eq!(report["script-sample"], "alert(1)");
        let request = deliveries[1].request();
        assert_eq!(request.method, "POST");
        assert_eq!(request.destination, Destination::Report);
        assert!(request.keepalive);
    }

    #[test]
    fn report_to_wins_over_report_uri_and_needs_a_declared_endpoint() {
        let v = violation("script-src 'none'; report-uri /old; report-to main");
        let context = ReportContext::new(url("https://a.test/"));
        assert_eq!(
            report_requests(&v, &context, &ReportingEndpoints::default()),
            Vec::new()
        );
        let mut headers = HeaderList::new();
        headers.append(
            "reporting-endpoints",
            b"main=\"/reports\", other=\"http://insecure.test/x\", n=1".to_vec(),
        );
        let endpoints = ReportingEndpoints::from_headers(&headers, &url("https://a.test/"));
        assert!(endpoints.get("other").is_none());
        let deliveries = report_requests(&v, &context, &endpoints);
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].url.as_str(), "https://a.test/reports");
        assert_eq!(deliveries[0].content_type, "application/reports+json");
        let body: serde_json::Value = serde_json::from_str(&deliveries[0].body).unwrap();
        assert_eq!(body[0]["type"], "csp-violation");
        assert_eq!(body[0]["body"]["effectiveDirective"], "script-src-elem");
        assert_eq!(body[0]["body"]["blockedURL"], "inline");
    }

    #[test]
    fn string_dictionaries_parse_strictly() {
        assert_eq!(
            parse_string_dictionary(r#"a="x", b="y\"z";p=1, c=?1, a="w""#),
            vec![
                ("b".to_string(), "y\"z".to_string()),
                ("a".to_string(), "w".to_string())
            ]
        );
        assert_eq!(parse_string_dictionary("A=\"x\""), Vec::new());
        assert_eq!(parse_string_dictionary("a=\"unterminated"), Vec::new());
    }

    #[test]
    fn json_escapes_controls_and_quotes() {
        let mut out = String::new();
        write_string(&mut out, "a\"b\\\n\u{1}é");
        assert_eq!(out, "\"a\\\"b\\\\\\n\\u0001é\"");
    }
}
