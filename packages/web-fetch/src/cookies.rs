//! Cookies and credentials: the switchy cookie jar behind fetch's credentials modes,
//! with `SameSite` decided from the request's site for cookies (RFC 6265bis 5.2).

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use switchy_http_cookie::{Api, Context, CookieJar};
use switchy_url::Url;

use crate::request::{Destination, Mode, Request};
use crate::site::same_site;

/// Where fetch reads and stores cookies.
pub trait CookieStore: Send + Sync {
    /// The `Cookie` header value for `url` in `context`, if any cookie matches.
    fn cookie_header(&self, url: &Url, context: Context, now: SystemTime) -> Option<String>;
    /// Store the `Set-Cookie` fields of a response from `url`.
    fn store(&self, url: &Url, set_cookie: &[String], context: Context, now: SystemTime);
}

impl CookieStore for Mutex<CookieJar> {
    fn cookie_header(&self, url: &Url, context: Context, now: SystemTime) -> Option<String> {
        self.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .header(url, context, now)
    }

    fn store(&self, url: &Url, set_cookie: &[String], context: Context, now: SystemTime) {
        self.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_all(url, set_cookie.iter().map(String::as_str), context, now);
    }
}

impl<T: CookieStore + ?Sized> CookieStore for Arc<T> {
    fn cookie_header(&self, url: &Url, context: Context, now: SystemTime) -> Option<String> {
        (**self).cookie_header(url, context, now)
    }

    fn store(&self, url: &Url, set_cookie: &[String], context: Context, now: SystemTime) {
        (**self).store(url, set_cookie, context, now);
    }
}

/// A shared jar, as `switchy_http`'s client takes one.
#[must_use]
pub fn shared_jar() -> Arc<Mutex<CookieJar>> {
    Arc::new(Mutex::new(CookieJar::new()))
}

/// The cookie context of a request.
///
/// It is same-site when every URL in its redirect chain is (schemefully) same-site
/// with the client's site for cookies, a top-level navigation for document
/// navigations, and records whether the method is safe.
#[must_use]
pub fn context_for(request: &Request) -> Context {
    let top_level_navigation =
        request.mode == Mode::Navigate && request.destination == Destination::Document;
    let site = request.client.as_ref().map_or_else(
        || {
            // No client: a top-level navigation the user started is same-site.
            top_level_navigation.then(|| request.current_url().origin())
        },
        crate::request::FetchClient::site_for_cookies,
    );
    let same_site_chain = site.is_some_and(|site| {
        request
            .url_list
            .iter()
            .all(|url| same_site(&url.origin(), &site))
    });
    Context {
        api: Api::Http,
        same_site: same_site_chain,
        top_level_navigation,
        safe_method: matches!(
            request.method.as_str(),
            "GET" | "HEAD" | "OPTIONS" | "TRACE"
        ),
    }
}

#[cfg(test)]
mod tests {
    use switchy_url::Url;

    use super::context_for;
    use crate::request::{FetchClient, Request};

    #[test]
    fn same_site_context() {
        let client = FetchClient::new(Url::parse("https://www.example.com/").unwrap());
        let req = Request::new(Url::parse("https://api.example.com/x").unwrap())
            .with_client(client.clone());
        assert!(context_for(&req).same_site);
        let req =
            Request::new(Url::parse("https://tracker.test/x").unwrap()).with_client(client.clone());
        assert!(!context_for(&req).same_site);
        let mut nested = client;
        nested.top_level_origin = Some(Url::parse("https://other.test/").unwrap().origin());
        let req =
            Request::new(Url::parse("https://www.example.com/x").unwrap()).with_client(nested);
        assert!(!context_for(&req).same_site);
    }
}
