# bmux_web_fetch

The [WHATWG Fetch Standard](https://fetch.spec.whatwg.org/) for bmux's web engine, on top
of MoosicBox's `switchy_*` networking. Pure Rust, no third-party runtime dependencies:
URLs come from `switchy_url`, cookies from `switchy_http_cookie`, the HTTP cache from
`switchy_http_cache` and SHA-256 from `switchy_digest`. SHA-384/512, base64, MIME sniffing,
CSP, CORS and the rest are implemented here.

## What is in it

| Module | Spec | Contents |
| --- | --- | --- |
| `request`, `response`, `body` | Fetch 2.2 | `Request` (method, URL list, headers, body, mode, credentials, cache and redirect modes, referrer and policy, integrity, nonce, parser metadata, destination, initiator, priority, tainting), `FetchClient` (the environment: origin, URL, policy container, top-level and ancestor origins), `Response` with basic / CORS / opaque / opaque-redirect filtering, byte or streamed `Body`. |
| `fetch` (`Fetcher`) | Fetch 4 | Main fetch, scheme fetch (`http(s)`, `data:`, `blob:` via `FetchHost::blob`, `about:blank`, `file:` behind `ResourcePolicy::allow_file`, other schemes via `FetchHost::custom_scheme`), HTTP fetch, HTTP-redirect fetch (20-hop limit, method rewriting, credentials and scheme checks, `Authorization` stripping, origin tainting, `Referrer-Policy` on redirect), HTTP-network-or-cache fetch (cache modes over `switchy_http_cache`, `Origin`, `Referer`, `Sec-Fetch-*`, cookies, URL credentials), CORS-preflight fetch, HTTP-network fetch. |
| `headers` | Fetch 2.2.2, 5.1 | `HeaderList` (get / get-decode-split / combine / sort-and-combine), header name and value validity, forbidden request / response headers and methods, CORS-safelisted request and response headers, CORS-unsafe names, no-CORS rules, the `Headers` class with its guards, "extract a MIME type", "extract a length". |
| `cors` | Fetch 3.2, 4.8-4.10 | The CORS check, preflight construction and validation (`*` wildcards, `Authorization`), `PreflightCache` with max-age. |
| `csp` | CSP Level 3 | Policy parsing (headers, report-only, `<meta>`), source lists (`'self'`, schemes, hosts with wildcards / ports / paths, `'none'`, `*`), fetch directives with fallback lists (`default-src`, `script-src(-elem)`, `style-src(-elem)`, `img-src`, `connect-src`, `font-src`, `media-src`, `frame-src`, `child-src`, `worker-src`, `object-src`, `manifest-src`), nonces, hashes (including integrity metadata), `'strict-dynamic'`, `'unsafe-inline'`, `'unsafe-hashes'`, `'unsafe-eval'`, `'report-sample'`, inline checks, `base-uri`, `form-action`, `upgrade-insecure-requests`, `frame-ancestors` (`CspList::check_frame_ancestors`), `sandbox` (`CspList::sandbox_flags`, HTML's sandboxing flag set), Trusted Types (`require-trusted-types-for 'script'` and `trusted-types`: `trusted_types_requirement`, `check_trusted_types_policy`, `check_trusted_types_sink`), violations through `FetchHost::report_violation`. |
| `csp_report` | CSP Level 3, Reporting API | `SecurityPolicyViolationEvent` fields (`ViolationEvent`), "strip URL for use in reports", `report-uri` (`application/csp-report`) and `report-to` (`application/reports+json`, with `Reporting-Endpoints` parsed as an RFC 8941 dictionary) report bodies and requests (`POST`, destination `report`, `no-cors`, `keepalive`); `PageFetcher::send_report` sends one as the document. |
| `mixed_content` | Mixed Content 2, UIR | Upgrading images / audio / video, blocking the rest, redirect checks, `upgrade-insecure-requests` for subresources and same-host navigations. |
| `referrer` | Referrer Policy | Parsing (header, last valid token), stripping URLs, determining a request's referrer. |
| `sri` | SRI | Metadata parsing, strongest-algorithm selection, SHA-256/384/512 matching (base64 and base64url). |
| `mime` | MIME Sniffing | MIME type parsing / serialization / groups, the sniffing algorithm (unknown types, text-or-binary, feed-or-HTML, images, audio / video with the MP4, WebM and MP3 signatures, fonts, archives), context-specific sniffing, `nosniff`. |
| `orb` | Fetch ORB | Opaque response blocking for `no-cors` responses (safelist, never-sniffed list, media sniffing, `nosniff`, JSON / HTML / XML detection). |
| `cookies` | RFC 6265bis 5.2 | `CookieStore` over the switchy jar; the cookie `Context` (schemeful same-site across the redirect chain against the client's site for cookies, top-level navigation, safe method). |
| `policy` | | `ResourcePolicy`: network access from `bmux_html`'s `NetworkPolicy`, trowser-style `ResourceBlocking` (images, media, fonts, stylesheets, scripts, frames, third parties), `FetchLimits` (body bytes, per-exchange timeout, concurrent exchanges, redirects) and a `RequestFilter` hook. |
| `transport`, `loopback`, `switchy_transport` | | The I/O seam (`Transport`, `BlockingTransport`), an in-process `LoopbackNetwork`, and a transport over `switchy_http`'s native client (feature `switchy-http`, `switchy-http-tokio` for Tokio's sockets, or `switchy-http-simulator` for the simulator's TCP). |
| `socket`, `switchy_socket` | WebSockets | A page's `WebSocket` between page and network with its limits, the seam that opens it (`SocketTransport`), and one over `switchy_http`'s client (the same features). |
| `blocking`, `page` | | `BlockingFetcher` / `block_on`, and `PageFetcher`, the adapter for page engines. |

Fetch reads no clock of its own (`FetchHost::now`) and does no I/O outside the transport,
so it is deterministic under a deterministic transport and clock. The transport performs
single exchanges with redirects, cookies and caching turned off; fetch does those itself
so the spec's checks (CORS, CSP, mixed content, policy) run at every hop.

## Using it

```rust,ignore
use std::sync::Arc;
use bmux_web_fetch::{FetchClient, FetchConfig, Fetcher, Request, StaticHost, Url};
use bmux_web_fetch::switchy_transport::SwitchyTransport;

let fetcher = Fetcher::new(
    SwitchyTransport::new()?,
    Arc::new(StaticHost::default()),        // or a host with switchy_time, blobs, ...
    FetchConfig {
        cookies: Some(Arc::new(bmux_web_fetch::cookies::shared_jar())),
        cache_bytes: Some(32 << 20),
        ..FetchConfig::default()
    },
);
let document = FetchClient::new(Url::parse("https://example.com/")?);
let request = Request::from_script(Url::parse("https://api.example.com/data")?, document);
let (response, body) = fetcher.fetch_bytes(request).await?;
```

`BlockingFetcher` offers the same over a `BlockingTransport`. Content decoding comes from
`switchy_http`'s `gzip` / `deflate` / `brotli` / `zstd` features, which hosts enable on
their own `switchy_http` dependency.

## In bmux_html and bmux_web_api

`bmux_html`'s `AssetLoader` (`packages/html/src/assets.rs`) builds one `PageFetcher` per
document with `ResourcePolicy::from_page_policy` limits, the page's `NetworkPolicy` as a
`RequestFilter` (assets under the document's directory pass it), the document's CSP from
its response headers and `<head>` `<meta>` elements, and its `Referrer-Policy`. Page assets
on the host's schemes (`bmux-page:`, `file:` under the document's directory) come from the
host's `AssetResolver` through `FetchHost::custom_scheme` / `read_file`; `http(s)` goes to
a host `Transport` (`bmux_html::NetworkHooks`) or, without one, to the resolver. Elements
fetch with `fetch_asset(url, destination)`; error kinds `Policy` and `Limit` map onto
`ErrorKind::Limit`, the rest onto `ErrorKind::NotFound`.

`bmux_web_api`'s `WebHost::fetch_request` takes a `FetchRequest` (method, URL, header
pairs, body, mode, credentials, integrity) and returns a `FetchResponse` (type, URL,
redirected, status, status text, visible headers, body); `bmux_html` answers it with
`PageFetcher::fetch_script`, and `prelude.js` builds `fetch()`'s `Response` / `Headers` and
`XMLHttpRequest`'s state from it.

Inline `<script>` elements consult `check_inline` (`WebHost::allows_inline_script`). Not
adopted yet: inline `<style>` / `style=""` / event handler / `eval` checks, `base-uri` and `form-action`, and `crossorigin` element
fetches (`fetch_cors_asset`).

## Conformance

The vendored WPT data (BSD-3, `tests/wpt/`, see `tests/wpt/README.md` to refresh) runs
through the whole fetch algorithm or the matching entry point:

| Suite | Result |
| --- | --- |
| `fetch/data-urls/resources/data-urls.json` (via `fetch()`) | 72 / 72 |
| `fetch/data-urls/resources/base64.json` (via `fetch()`) | 80 / 80 |
| `mimesniff/mime-types/resources/{mime-types,generated-mime-types}.json` (parser + Request/Response `blob().type`) | 1899 / 1899 |
| `fetch/content-type/resources/content-types.json` (`fetch()` separate / combined + Request/Response) | 80 / 80 |

Behavioural expectations from these WPT directories are translated into Rust tests over
the loopback network (`tests/wpt_*.rs`): `fetch/api/redirect/` (14 tests), `fetch/api/cors/`
(14), `fetch/api/headers/`, `fetch/api/basic/`, `fetch/api/request/request-cache-*`,
`fetch/nosniff/`, `fetch/orb/`, `fetch/cross-origin-resource-policy/`, `fetch/metadata/`,
`subresource-integrity/` and `mixed-content/` (32), and `content-security-policy/` (16), all
passing. `tests/switchy_loopback.rs` (feature `switchy-http`, `--all-features` too) runs fetch
over a real loopback socket through `switchy_http`, on switchy's native runtime.

The Blob / File halves of the mimesniff suite belong to the File API and are not run.

## Known gaps

* Request body streams are buffered at the start of a fetch, so a streamed body can be
  replayed on a 307 / 308 (the spec makes that a network error).
* No HSTS, service workers, `Timing-Allow-Origin`, COEP, 401 / 407 credential prompts,
  421 retries, `keepalive` quotas or `Range` support for `blob:`.
* `stale-while-revalidate` serves the stale response without a background revalidation.
* CSP: Trusted Types checks are here; the API and its sinks are the embedder's (`bmux_html`
  has them). Top-level navigations are not checked against fetch directives (CSP 3 has no navigation
  directive besides `form-action` and `frame-src`); `frame-ancestors` is a check the
  embedder runs on a framed document's response, and `sandbox` yields the flags the
  embedder applies (`bmux_html` stops scripts and form submission).
* ORB follows the current explainer but does not try to parse JavaScript; any response
  that is not JSON, HTML or XML falls through as allowed.
* Without the `psl` feature, "same site" uses the last two host labels.
