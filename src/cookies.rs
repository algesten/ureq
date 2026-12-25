use std::borrow::Cow;
use std::fmt;
use std::iter;
use std::sync::{Mutex, MutexGuard};

use cookie_store::{CookiePath, CookieStore};
use http::Uri;

use crate::Error;
use crate::http;
use crate::util::UriExt;

#[cfg(feature = "json")]
use std::io;

#[derive(Debug)]
pub(crate) struct SharedCookieJar {
    inner: Mutex<RedactedCookieStore>,
}

struct RedactedCookieStore(CookieStore);
impl std::ops::Deref for RedactedCookieStore {
    type Target = CookieStore;
    fn deref(&self) -> &CookieStore {
        &self.0
    }
}
impl std::ops::DerefMut for RedactedCookieStore {
    fn deref_mut(&mut self) -> &mut CookieStore {
        &mut self.0
    }
}
impl fmt::Debug for RedactedCookieStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CookieStore").finish_non_exhaustive()
    }
}

/// Collection of cookies.
///
/// The jar is accessed using [`Agent::cookie_jar_lock`][crate::Agent::cookie_jar_lock].
/// It can be saved and loaded.
pub struct CookieJar<'a>(MutexGuard<'a, RedactedCookieStore>);

/// Representation of an HTTP cookie.
///
/// Conforms to [IETF RFC6265](https://datatracker.ietf.org/doc/html/rfc6265)
///
/// ## Constructing a `Cookie`
///
/// To construct a cookie it must be parsed and bound to a uri:
///
/// ```
/// use ureq::Cookie;
/// use ureq::http::Uri;
///
/// let uri = Uri::from_static("https://my.server.com");
/// let cookie = Cookie::parse("name=value", &uri)?;
/// assert_eq!(cookie.to_string(), "name=value");
/// # Ok::<_, ureq::Error>(())
/// ```
pub struct Cookie<'a>(CookieInner<'a>);

#[allow(clippy::large_enum_variant)]
enum CookieInner<'a> {
    Borrowed(&'a cookie_store::Cookie<'a>),
    Owned(cookie_store::Cookie<'a>),
}

impl<'a> CookieInner<'a> {
    fn into_static(self) -> cookie_store::Cookie<'static> {
        match self {
            CookieInner::Borrowed(v) => v.clone().into_owned(),
            CookieInner::Owned(v) => v.into_owned(),
        }
    }
}

impl<'a> Cookie<'a> {
    /// Parses a new [`Cookie`] from a string
    pub fn parse<S>(cookie_str: S, uri: &Uri) -> Result<Cookie<'a>, Error>
    where
        S: Into<Cow<'a, str>>,
    {
        let url = uri.try_into_url()?;
        let mut cookie = cookie_store::Cookie::parse(cookie_str, &url)?;
        if !cookie.path.is_from_path_attr() && uri.path() != url.path() {
            // RFC 6265 section 5.1.4 uses the request path up to the last slash.
            let (dir, _) = uri.path().rsplit_once('/').unwrap_or_default();
            cookie.path = CookiePath::parse(if dir.is_empty() { "/" } else { dir })
                .expect("absolute request path");
        }
        Ok(Cookie(CookieInner::Owned(cookie)))
    }

    /// The cookie's name.
    pub fn name(&self) -> &str {
        match &self.0 {
            CookieInner::Borrowed(v) => v.name(),
            CookieInner::Owned(v) => v.name(),
        }
    }

    /// The cookie's value.
    pub fn value(&self) -> &str {
        match &self.0 {
            CookieInner::Borrowed(v) => v.value(),
            CookieInner::Owned(v) => v.value(),
        }
    }
}

impl Cookie<'static> {
    fn into_owned(self) -> cookie_store::Cookie<'static> {
        match self.0 {
            CookieInner::Owned(v) => v,
            _ => unreachable!(),
        }
    }
}

impl<'a> CookieJar<'a> {
    /// Returns a reference to the __unexpired__ `Cookie` corresponding to the specified `domain`,
    /// `path`, and `name`.
    pub fn get(&self, domain: &str, path: &str, name: &str) -> Option<Cookie<'_>> {
        self.0
            .get(domain, path, name)
            .map(|c| Cookie(CookieInner::Borrowed(c)))
    }

    /// Removes a `Cookie` from the jar, returning the `Cookie` if it was in the jar
    pub fn remove(&mut self, domain: &str, path: &str, name: &str) -> Option<Cookie<'static>> {
        self.0
            .remove(domain, path, name)
            .map(|c| Cookie(CookieInner::Owned(c)))
    }

    /// Inserts `cookie`, received from `uri`, into the jar, following the rules of the
    /// [IETF RFC6265 Storage Model](https://datatracker.ietf.org/doc/html/rfc6265#section-5.3).
    /// Returns an error if URL conversion changes the host to a different target.
    pub fn insert(&mut self, cookie: Cookie<'static>, uri: &Uri) -> Result<(), Error> {
        let url = cookie_url(uri)?;
        self.0.insert(cookie.into_owned(), &url)?;
        Ok(())
    }

    /// Clear the contents of the jar
    pub fn clear(&mut self) {
        self.0.clear()
    }

    /// An iterator visiting all the __unexpired__ cookies in the jar
    pub fn iter(&self) -> impl Iterator<Item = Cookie<'_>> {
        self.0
            .iter_unexpired()
            .map(|c| Cookie(CookieInner::Borrowed(c)))
    }

    /// Serialize any __unexpired__ and __persistent__ cookies in the jar to JSON format and
    /// write them to `writer`
    #[cfg(feature = "json")]
    pub fn save_json<W: io::Write>(&self, writer: &mut W) -> Result<(), Error> {
        Ok(cookie_store::serde::json::save(&self.0, writer)?)
    }

    /// Load JSON-formatted cookies from `reader`, skipping any __expired__ cookies
    ///
    /// Replaces all the contents of the current cookie jar.
    #[cfg(feature = "json")]
    pub fn load_json<R: io::BufRead>(&mut self, reader: R) -> Result<(), Error> {
        let store = cookie_store::serde::json::load(reader)?;
        **self.0 = store;
        Ok(())
    }

    pub(crate) fn store_response_cookies<'b>(
        &mut self,
        iter: impl Iterator<Item = Cookie<'b>>,
        uri: &Uri,
    ) {
        let Ok(url) = cookie_url(uri) else {
            return;
        };
        for cookie in iter {
            // Inserting the raw cookie would recalculate its default path from the URL.
            if let Err(e) = self.0.insert(cookie.0.into_static(), &url) {
                debug!("Unable to store cookie: {:?}", e);
            }
        }
    }

    /// Release the cookie jar.
    pub fn release(self) {}
}

// Url can interpret a name like 10.5 as an IPv4 address. Only allow a
// different spelling if both hosts represent the same IPv6 address.
fn cookie_url(uri: &Uri) -> Result<url::Url, Error> {
    let url = uri.try_into_url()?;
    let host = uri.host().unwrap_or_default();
    if url.host_str().is_some_and(|h| host.eq_ignore_ascii_case(h)) {
        return Ok(url);
    }
    if let Some(url::Host::Ipv6(addr)) = url.host() {
        let raw = host.strip_prefix('[').and_then(|s| s.strip_suffix(']'));
        if raw.and_then(|s| s.parse().ok()) == Some(addr) {
            return Ok(url);
        }
    }
    Err(Error::BadUri(
        "URL conversion changed the cookie host".into(),
    ))
}

// CookieStore::new() changes parameters depending on feature flag "public_suffix".
// That means if a user enables public_suffix for CookieStore through diamond dependency,
// we start having compilation errors un ureq.
//
// This workaround instantiates a CookieStore in a way that does not change with flags.
fn instantiate_cookie_store() -> CookieStore {
    let i = iter::empty::<Result<cookie_store::Cookie<'static>, &str>>();
    CookieStore::from_cookies(i, true).unwrap()
}

impl SharedCookieJar {
    pub(crate) fn new() -> Self {
        SharedCookieJar {
            inner: Mutex::new(RedactedCookieStore(instantiate_cookie_store())),
        }
    }

    pub(crate) fn lock(&self) -> CookieJar<'_> {
        let lock = self.inner.lock().unwrap();
        CookieJar(lock)
    }

    pub(crate) fn get_request_cookies(&self, uri: &Uri) -> String {
        let mut cookies = String::new();

        let Ok(url) = cookie_url(uri) else {
            return cookies;
        };

        let store = self.inner.lock().unwrap();
        let matching = if uri.path() == url.path() {
            store.matches(&url)
        } else {
            store
                .iter_unexpired()
                .filter(|c| matches_request(c, uri.path(), &url))
                .collect()
        };

        for cookie in matching {
            let (name, value) = cookie.name_value();
            if !is_cookie_rfc_compliant(name, value) {
                debug!("Do not send non compliant cookie: {:?}", name);
                continue;
            }

            // The Cookie header carries only the name and value of each cookie,
            // separated by "; " (RFC 6265bis 5.8.3).
            if !cookies.is_empty() {
                cookies.push_str("; ");
            }

            cookies.push_str(name);
            cookies.push('=');
            cookies.push_str(value);
        }

        cookies
    }
}

// Url normalized the path. Match the literal request path (RFC 6265 section
// 5.1.4), then let cookie_store enforce its usual domain and scheme rules.
fn matches_request(cookie: &cookie_store::Cookie<'_>, path: &str, url: &url::Url) -> bool {
    let Some(rest) = path.strip_prefix(cookie.path.as_ref()) else {
        return false;
    };
    if !rest.is_empty() && !cookie.path.ends_with('/') && !rest.starts_with('/') {
        return false;
    }

    // Avoid cloning cookies for unrelated hosts when scanning the jar.
    if !cookie.domain.matches(url) {
        return false;
    }
    let mut candidate = cookie.clone();
    candidate.path = CookiePath::parse("/").unwrap();
    candidate.matches(url)
}

fn is_cookie_rfc_compliant(name: &str, value: &str) -> bool {
    // https://tools.ietf.org/html/rfc6265#page-9
    // set-cookie-header = "Set-Cookie:" SP set-cookie-string
    // set-cookie-string = cookie-pair *( ";" SP cookie-av )
    // cookie-pair       = cookie-name "=" cookie-value
    // cookie-name       = token
    // cookie-value      = *cookie-octet / ( DQUOTE *cookie-octet DQUOTE )
    // cookie-octet      = %x21 / %x23-2B / %x2D-3A / %x3C-5B / %x5D-7E
    //                       ; US-ASCII characters excluding CTLs,
    //                       ; whitespace DQUOTE, comma, semicolon,
    //                       ; and backslash
    // token             = <token, defined in [RFC2616], Section 2.2>

    // https://tools.ietf.org/html/rfc2616#page-17
    // CHAR           = <any US-ASCII character (octets 0 - 127)>
    // ...
    //        CTL            = <any US-ASCII control character
    //                         (octets 0 - 31) and DEL (127)>
    // ...
    //        token          = 1*<any CHAR except CTLs or separators>
    //        separators     = "(" | ")" | "<" | ">" | "@"
    //                       | "," | ";" | ":" | "\" | <">
    //                       | "/" | "[" | "]" | "?" | "="
    //                       | "{" | "}" | SP | HT

    fn is_valid_name(b: &u8) -> bool {
        is_tchar(b)
    }

    fn is_valid_value(b: &u8) -> bool {
        b.is_ascii()
            && !b.is_ascii_control()
            && !b.is_ascii_whitespace()
            && *b != b'"'
            && *b != b','
            && *b != b';'
            && *b != b'\\'
    }

    let valid_name = name.as_bytes().iter().all(is_valid_name);

    if !valid_name {
        log::trace!("cookie name is not valid: {:?}", name);
        return false;
    }

    let value = value.as_bytes();

    let valid_value = value
        .strip_prefix(br#"""#)
        .and_then(|value| value.strip_suffix(br#"""#))
        .unwrap_or(value)
        .iter()
        .all(is_valid_value);

    if !valid_value {
        // NB. Do not log cookie value since it might be secret
        log::trace!("cookie value is not valid: {:?}", name);
        return false;
    }

    true
}

#[inline]
pub(crate) fn is_tchar(b: &u8) -> bool {
    match b {
        b'!' | b'#' | b'$' | b'%' | b'&' => true,
        b'\'' | b'*' | b'+' | b'-' | b'.' => true,
        b'^' | b'_' | b'`' | b'|' | b'~' => true,
        b if b.is_ascii_alphanumeric() => true,
        _ => false,
    }
}

impl fmt::Display for Cookie<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            CookieInner::Borrowed(v) => v.fmt(f),
            CookieInner::Owned(v) => v.fmt(f),
        }
    }
}

#[cfg(test)]
mod test {

    use std::convert::TryFrom;

    use super::*;

    fn uri() -> Uri {
        Uri::try_from("https://example.test").unwrap()
    }

    #[test]
    fn request_cookies_match_the_wire_target() {
        // Same host and path, whatever the spelling.
        assert_eq!(cookies_for("http://a.test/alice/x"), "a=1");
        assert_eq!(cookies_for("http://A.test:80/alice/..x?y=/../"), "a=1");
        assert_eq!(cookies_for("http://a.test/alice/%2e%2E%2f{x}/ä"), "a=1");
        assert_eq!(cookies_for("http://10.0.0.5/alice"), "a=1");
        assert_eq!(cookies_for("http://[0:0::1]/alice"), "a=1");

        // These are names to resolve, Url makes them the address 10.0.0.5.
        assert_eq!(cookies_for("http://10.0.0.5./alice"), "");
        assert_eq!(cookies_for("http://10.5/alice"), "");
        assert_eq!(cookies_for("http://0xa.0.0.5/alice"), "");

        // These are sent as they are, Url makes them /alice.
        assert_eq!(cookies_for("http://a.test/mallory/../alice"), "");
        assert_eq!(cookies_for("http://a.test/mallory/.%2E/alice"), "");
        assert_eq!(cookies_for("http://a.test/mallory\\..\\alice"), "");
        assert_eq!(cookies_for("http://a.test/./alice"), "");
    }

    fn cookies_for(uri: &'static str) -> String {
        let jar = SharedCookieJar::new();
        for origin in ["http://a.test/", "http://10.0.0.5/", "http://[::1]/"] {
            let origin = Uri::from_static(origin);
            let cookie = Cookie::parse("a=1; Path=/alice", &origin).unwrap();
            jar.lock().insert(cookie, &origin).unwrap();
        }
        jar.get_request_cookies(&Uri::from_static(uri))
    }

    #[test]
    fn response_cookies_match_the_wire_target() {
        assert_eq!(stored_from("http://10.0.0.5/alice"), 1);
        assert_eq!(stored_from("http://10.0.0.5./alice"), 0);
        assert_eq!(stored_from("http://a.test/alice/x"), 1);
        assert_eq!(stored_from("http://[0:0::1]/alice"), 1);
    }

    fn stored_from(uri: &'static str) -> usize {
        let uri = Uri::from_static(uri);
        let jar = SharedCookieJar::new();
        let cookie = Cookie::parse("a=1", &uri).unwrap();
        let mut lock = jar.lock();
        lock.store_response_cookies(iter::once(cookie), &uri);
        lock.iter().count()
    }

    #[test]
    fn cookies_use_literal_request_paths() {
        let jar = SharedCookieJar::new();
        let uri = Uri::from_static("http://a.test/other/../alice");
        let cookies = [
            "root=1; Path=/",
            "other=1; Path=/other",
            "alice=1; Path=/alice",
            "default=1",
            "secure=1; Path=/; Secure",
        ]
        .into_iter()
        .map(|s| Cookie::parse(s, &uri).unwrap());
        jar.lock().store_response_cookies(cookies, &uri);

        assert!(jar.lock().get("a.test", "/other/..", "default").is_some());
        assert_eq!(jar.get_request_cookies(&uri), "root=1; other=1; default=1");
        let encoded = Uri::from_static("http://a.test/other/%2e%2e/alice");
        assert_eq!(jar.get_request_cookies(&encoded), "root=1; other=1");
        let canonical = Uri::from_static("http://a.test/alice");
        assert_eq!(jar.get_request_cookies(&canonical), "root=1; alice=1");
        let different = Uri::from_static("http://b.test/other/../alice");
        assert_eq!(jar.get_request_cookies(&different), "");
        let boundary = Uri::from_static("http://a.test/others/../alice");
        assert_eq!(jar.get_request_cookies(&boundary), "root=1");
    }

    #[test]
    fn literal_cookie_path_boundaries() {
        let jar = SharedCookieJar::new();
        let uri = Uri::from_static("https://a.test/");
        for cookie in ["base=1; Path=/a", "dir=1; Path=/a/", "dot=1; Path=/a/.."] {
            jar.lock()
                .insert(Cookie::parse(cookie, &uri).unwrap(), &uri)
                .unwrap();
        }
        for (path, expected) in [
            ("/a", "base=1"),
            ("/a/", "base=1; dir=1"),
            ("/a/.", "base=1; dir=1"),
            ("/a/..", "base=1; dir=1; dot=1"),
            ("/a/../x", "base=1; dir=1; dot=1"),
            ("/a/..x/../y", "base=1; dir=1"),
            ("/a//../x", "base=1; dir=1"),
            ("/a/%2e%2E/y", "base=1; dir=1"),
            ("/a/../y?x=/b", "base=1; dir=1; dot=1"),
            ("/a/ä", "base=1; dir=1"),
            ("/a%2fx/../a", ""),
            ("/a\\x/../a", ""),
            ("/aa/../a", ""),
            ("/A/../a", ""),
            ("/./a", ""),
            ("/%2e/a", ""),
        ] {
            let uri = format!("https://a.test{path}").parse().unwrap();
            assert_eq!(jar.get_request_cookies(&uri), expected, "{path}");
        }
    }

    #[test]
    fn response_cookie_default_paths() {
        for (path, expected) in [
            ("/", "/"),
            ("/..", "/"),
            ("/x/", "/x"),
            ("/x/../y", "/x/.."),
            ("/x/./y?z=/abc", "/x/."),
            ("/x/%2e%2E/y", "/x/%2e%2E"),
            ("/x//../", "/x//.."),
            ("/x\\y/z", "/x\\y"),
            ("/ä/b", "/ä"),
        ] {
            let uri: Uri = format!("https://a.test{path}").parse().unwrap();
            for header in ["k=v", "k=v; Path=relative", "k=v; Path="] {
                let jar = SharedCookieJar::new();
                let cookie = Cookie::parse(header, &uri).unwrap();
                jar.lock().store_response_cookies(iter::once(cookie), &uri);
                assert!(
                    jar.lock().get("a.test", expected, "k").is_some(),
                    "{path} {header}"
                );
                assert_eq!(jar.get_request_cookies(&uri), "k=v", "{path} {header}");
            }
        }
    }

    #[test]
    fn literal_paths_preserve_cookie_attributes() {
        let jar = SharedCookieJar::new();
        let uri = Uri::from_static("https://a.test/a/../x");
        let cookies = [
            "host=1; HttpOnly",
            "domain=1; Domain=a.test; Secure",
            "gone=1; Max-Age=0",
        ]
        .into_iter()
        .map(|s| Cookie::parse(s, &uri).unwrap());
        jar.lock().store_response_cookies(cookies, &uri);
        for (target, expected) in [
            ("https://a.test/a/../x", "host=1; domain=1"),
            ("http://a.test/a/../x", "host=1"),
            ("https://sub.a.test/a/../x", "domain=1"),
            ("http://sub.a.test/a/../x", ""),
            ("https://other.test/a/../x", ""),
            ("https://a.test/x", ""),
        ] {
            assert_eq!(
                jar.get_request_cookies(&Uri::from_static(target)),
                expected,
                "{target}"
            );
        }
        for (value, expected) in [
            ("host=2", "host=2; domain=1"),
            ("host=; Max-Age=0", "domain=1"),
        ] {
            let cookie = Cookie::parse(value, &uri).unwrap();
            jar.lock().store_response_cookies(iter::once(cookie), &uri);
            assert_eq!(jar.get_request_cookies(&uri), expected);
        }
    }

    #[test]
    fn equivalent_ipv6_hosts_share_cookies() {
        let jar = SharedCookieJar::new();
        let origin = Uri::from_static("https://[2001:0DB8:0:0:0:0:0:1]/a/../x");
        let cookie = Cookie::parse("k=v; Path=/a", &origin).unwrap();
        jar.lock()
            .store_response_cookies(iter::once(cookie), &origin);
        for (host, expected) in [
            ("[2001:db8::1]", "k=v"),
            ("[2001:DB8::1]:8443", "k=v"),
            ("[2001:0db8:0:0::1]", "k=v"),
            ("[2001:db8::2]", ""),
            ("[::1]", ""),
        ] {
            let uri = format!("https://{host}/a/../x").parse().unwrap();
            assert_eq!(jar.get_request_cookies(&uri), expected, "{host}");
        }
    }

    #[test]
    fn ambiguous_hosts_are_skipped_in_both_directions() {
        for host in ["10.5", "10.0.0.5.", "0xa.0.0.5"] {
            let uri = format!("http://{host}/a/../x").parse().unwrap();
            let jar = SharedCookieJar::new();
            let cookie = Cookie::parse("k=v; Path=/", &uri).unwrap();
            assert!(matches!(
                jar.lock().insert(cookie, &uri),
                Err(Error::BadUri(_))
            ));
            let cookie = Cookie::parse("k=v; Path=/", &uri).unwrap();
            jar.lock().store_response_cookies(iter::once(cookie), &uri);
            assert_eq!(jar.lock().iter().count(), 0, "{host}");
            let canonical = Uri::from_static("http://10.0.0.5/");
            let cookie = Cookie::parse("k=v; Path=/", &canonical).unwrap();
            jar.lock().insert(cookie, &canonical).unwrap();
            assert_eq!(jar.get_request_cookies(&uri), "", "{host}");
        }
    }

    #[cfg(feature = "json")]
    #[test]
    fn literal_default_path_survives_json_round_trip() {
        let jar = SharedCookieJar::new();
        let uri = Uri::from_static("https://a.test/other/../alice");
        let cookie = Cookie::parse("k=v; Max-Age=3600", &uri).unwrap();
        jar.lock().insert(cookie, &uri).unwrap();
        let mut bytes = vec![];
        jar.lock().save_json(&mut bytes).unwrap();
        let restored = SharedCookieJar::new();
        restored.lock().load_json(bytes.as_slice()).unwrap();
        assert_eq!(restored.get_request_cookies(&uri), "k=v");
        let normalized = Uri::from_static("https://a.test/alice");
        assert_eq!(restored.get_request_cookies(&normalized), "");
    }

    #[cfg(feature = "_test")]
    #[test]
    fn request_and_response_use_the_same_literal_path() {
        use crate::transport::set_handler_cb;
        let agent = crate::Agent::new_with_defaults();
        set_handler_cb(
            "/cookie-wire/../seed",
            200,
            &[("Set-Cookie", "k=v")],
            &[],
            |req| {
                assert_eq!(req.uri().path(), "/cookie-wire/../seed");
            },
        );
        agent
            .get("http://a.test/cookie-wire/../seed")
            .call()
            .unwrap();
        for (path, explicit, expected) in [
            ("/cookie-wire/../read", None, Some("k=v")),
            ("/cookie-wire/../override", Some("k=mine"), Some("k=mine")),
            ("/cookie-wire/../again", None, Some("k=v")),
            ("/cookie-wire-read", None, None),
        ] {
            set_handler_cb(path, 200, &[], &[], move |req| {
                assert_eq!(req.uri().path(), path);
                assert_eq!(
                    req.headers().get_all("cookie").iter().count(),
                    usize::from(expected.is_some())
                );
                assert_eq!(
                    req.headers().get("cookie").map(|v| v.to_str().unwrap()),
                    expected
                );
            });
            let mut request = agent.get(format!("http://a.test{path}"));
            if let Some(value) = explicit {
                request = request.header("Cookie", value);
            }
            request.call().unwrap();
        }
    }

    #[test]
    fn illegal_cookie_name() {
        let cookie = Cookie::parse("borked/=value", &uri()).unwrap();
        assert!(!is_cookie_rfc_compliant(cookie.name(), cookie.value()));
    }

    #[test]
    fn illegal_cookie_value() {
        let cookie = Cookie::parse("name=borked,", &uri()).unwrap();
        assert!(!is_cookie_rfc_compliant(cookie.name(), cookie.value()));
        let cookie = Cookie::parse("name=\"borked", &uri()).unwrap();
        assert!(!is_cookie_rfc_compliant(cookie.name(), cookie.value()));
        let cookie = Cookie::parse("name=borked\"", &uri()).unwrap();
        assert!(!is_cookie_rfc_compliant(cookie.name(), cookie.value()));
        let cookie = Cookie::parse("name=\"\"borked\"", &uri()).unwrap();
        assert!(!is_cookie_rfc_compliant(cookie.name(), cookie.value()));
    }

    #[test]
    fn legal_cookie_name_value() {
        let cookie = Cookie::parse("name=value", &uri()).unwrap();
        assert!(is_cookie_rfc_compliant(cookie.name(), cookie.value()));
        let cookie = Cookie::parse("name=\"value\"", &uri()).unwrap();
        assert!(is_cookie_rfc_compliant(cookie.name(), cookie.value()));
    }
}
