// Plain-HTTP forwarding (absolute-form request target) versus CONNECT, against a scripted
// loopback proxy that records the raw requests it receives.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, TcpListener, TcpStream};
use std::thread::{self, JoinHandle};

use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{ConnectProxyConnector, Connector, NextTimeout, TcpConnector};
use ureq::{Agent, Error, Proxy, ProxyProtocol};

/// Resolves everything to loopback: the default resolver returns a fake address under the
/// `_test` feature.
#[derive(Debug)]
struct LoopbackResolver;

impl Resolver for LoopbackResolver {
    fn resolve(&self, uri: &Uri, _: &Config, _: NextTimeout) -> Result<ResolvedSocketAddrs, Error> {
        if uri.host() == Some("unresolvable.test") {
            return Err(Error::HostNotFound);
        }
        let mut addrs = self.empty();
        addrs.push(SocketAddr::from((
            [127, 0, 0, 1],
            uri.port_u16().unwrap_or(80),
        )));
        Ok(addrs)
    }
}

const OK_HELLO: &str = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
const OK_WORLD: &str = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nworld";
const ESTABLISHED: &str = "HTTP/1.1 200 Connection established\r\n\r\n";
const FORBIDDEN: &str = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
const PROXY_AUTH_REQUIRED: &str =
    "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n";

/// Accepts exactly one connection and answers each request on it with the next reply.
/// Returns the raw request heads, in order.
fn proxy_server(replies: Vec<&'static str>) -> (SocketAddr, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut requests = Vec::new();
        for reply in replies {
            requests.push(read_head(&mut stream));
            stream.write_all(reply.as_bytes()).unwrap();
        }
        requests
    });
    (address, server)
}

fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
        assert!(head.len() <= 16 * 1024, "request head too large");
    }
    String::from_utf8(head).unwrap()
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case(name).then_some(v.trim())
    })
}

fn proxy(address: SocketAddr, force_tunnel: bool) -> Proxy {
    Proxy::builder(ProxyProtocol::Http)
        .host("127.0.0.1")
        .port(address.port())
        .username("user")
        .password("pass")
        .force_tunnel(force_tunnel)
        .build()
        .unwrap()
}

fn agent(proxy: Proxy) -> Agent {
    let config = Agent::config_builder()
        .proxy(Some(proxy))
        .timeout_global(Some(std::time::Duration::from_secs(10)))
        .build();
    // Exercise real sockets even when CI enables the _test transport.
    let connector = ().chain(ConnectProxyConnector::default()).chain(TcpConnector::default());
    Agent::with_parts(config, connector, LoopbackResolver)
}

#[test]
fn forwards_plain_http_in_absolute_form() {
    let (address, server) = proxy_server(vec![OK_HELLO]);
    let agent = agent(proxy(address, false));

    let mut res = agent
        .get("http://target.test:8080/path?q=1")
        .call()
        .unwrap();
    assert_eq!(res.body_mut().read_to_string().unwrap(), "hello");

    let requests = server.join().unwrap();
    let head = &requests[0];
    assert!(
        head.starts_with("GET http://target.test:8080/path?q=1 HTTP/1.1\r\n"),
        "{head}"
    );
    assert_eq!(header(head, "host"), Some("target.test:8080"));
    // base64("user:pass")
    assert_eq!(
        header(head, "proxy-authorization"),
        Some("Basic dXNlcjpwYXNz")
    );
}

#[test]
fn proxy_from_new_forwards_by_default() {
    let (address, server) = proxy_server(vec![OK_HELLO]);
    let proxy = Proxy::new(&format!("http://user:pass@127.0.0.1:{}", address.port())).unwrap();
    let agent = agent(proxy);

    let mut res = agent.get("http://target.test/x").call().unwrap();
    assert_eq!(res.body_mut().read_to_string().unwrap(), "hello");

    let requests = server.join().unwrap();
    assert!(requests[0].starts_with("GET http://target.test/x HTTP/1.1\r\n"));
    assert_eq!(
        header(&requests[0], "proxy-authorization"),
        Some("Basic dXNlcjpwYXNz")
    );
}

#[test]
fn keeps_userinfo_out_of_request_line() {
    let (address, server) = proxy_server(vec![OK_HELLO]);
    let agent = agent(proxy(address, false));

    agent.get("http://u:p@target.test/").call().unwrap();

    let requests = server.join().unwrap();
    assert!(
        requests[0].starts_with("GET http://target.test/ HTTP/1.1\r\n"),
        "{}",
        requests[0]
    );
    assert!(!requests[0].contains("u:p@"));
}

#[test]
fn request_proxy_authorization_header_wins() {
    let (address, server) = proxy_server(vec![OK_HELLO]);
    let agent = agent(proxy(address, false));

    agent
        .get("http://target.test/")
        .header("Proxy-Authorization", "Bearer custom")
        .call()
        .unwrap();

    let requests = server.join().unwrap();
    assert_eq!(
        header(&requests[0], "proxy-authorization"),
        Some("Bearer custom")
    );
}

#[test]
fn https_target_still_uses_connect() {
    let (address, server) = proxy_server(vec![FORBIDDEN]);
    let agent = agent(proxy(address, false));

    let err = agent.get("https://target.test/").call().unwrap_err();
    assert!(matches!(err, Error::ConnectProxyFailed(_)), "{err:?}");

    let requests = server.join().unwrap();
    assert!(
        requests[0].starts_with("CONNECT target.test:443 HTTP/1.1\r\n"),
        "{}",
        requests[0]
    );
}

#[test]
fn force_tunnel_uses_connect_for_http_targets() {
    let (address, server) = proxy_server(vec![FORBIDDEN]);
    let agent = agent(proxy(address, true));

    let err = agent.get("http://target.test/").call().unwrap_err();
    assert!(matches!(err, Error::ConnectProxyFailed(_)), "{err:?}");

    let requests = server.join().unwrap();
    assert!(
        requests[0].starts_with("CONNECT target.test:80 HTTP/1.1\r\n"),
        "{}",
        requests[0]
    );
}

#[test]
fn one_proxy_connection_serves_different_targets() {
    // The mock accepts a single connection: a second one would never be answered.
    let (address, server) = proxy_server(vec![OK_HELLO, OK_WORLD]);
    let agent = agent(proxy(address, false));

    let mut res = agent.get("http://one.test/a").call().unwrap();
    assert_eq!(res.body_mut().read_to_string().unwrap(), "hello");
    let mut res = agent.get("http://two.test/b").call().unwrap();
    assert_eq!(res.body_mut().read_to_string().unwrap(), "world");

    let requests = server.join().unwrap();
    assert!(requests[0].starts_with("GET http://one.test/a HTTP/1.1\r\n"));
    assert!(requests[1].starts_with("GET http://two.test/b HTTP/1.1\r\n"));
}

#[test]
fn proxy_407_is_an_ordinary_status_error() {
    let (address, server) = proxy_server(vec![PROXY_AUTH_REQUIRED]);
    let agent = agent(proxy(address, false));

    let err = agent.get("http://target.test/").call().unwrap_err();
    assert!(matches!(err, Error::StatusCode(407)), "{err:?}");
    server.join().unwrap();
}

#[test]
fn forwarding_leaves_target_resolution_to_the_proxy() {
    // resolve_target(true) only matters for CONNECT: a forwarded request must not
    // fail on a target only the proxy can resolve.
    let (address, server) = proxy_server(vec![OK_HELLO]);
    let proxy = Proxy::builder(ProxyProtocol::Http)
        .host("127.0.0.1")
        .port(address.port())
        .resolve_target(true)
        .build()
        .unwrap();
    let agent = agent(proxy);

    let mut res = agent.get("http://unresolvable.test/").call().unwrap();
    assert_eq!(res.body_mut().read_to_string().unwrap(), "hello");

    let requests = server.join().unwrap();
    assert!(requests[0].starts_with("GET http://unresolvable.test/ HTTP/1.1\r\n"));
}

#[test]
fn no_proxy_target_bypasses_forwarding() {
    // The origin is the listener itself, reached directly and in origin-form.
    let (address, server) = proxy_server(vec![OK_HELLO]);
    let proxy = Proxy::builder(ProxyProtocol::Http)
        .host("127.0.0.1")
        .port(1)
        .no_proxy("127.0.0.1")
        .build()
        .unwrap();
    let agent = agent(proxy);

    let url = format!("http://127.0.0.1:{}/direct", address.port());
    let mut res = agent.get(&url).call().unwrap();
    assert_eq!(res.body_mut().read_to_string().unwrap(), "hello");

    let requests = server.join().unwrap();
    assert!(requests[0].starts_with("GET /direct HTTP/1.1\r\n"));
}

#[test]
fn redirect_does_not_carry_proxy_authorization() {
    // The origin is reached directly (NO_PROXY), so it must not see the proxy credentials
    // ureq added for the forwarded first hop.
    let (origin_address, origin) = proxy_server(vec![OK_HELLO]);
    let location = format!("http://127.0.0.1:{}/landed", origin_address.port());
    let redirect: &'static str =
        format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n").leak();
    let (proxy_address, proxy_server) = proxy_server(vec![redirect]);
    let proxy = Proxy::builder(ProxyProtocol::Http)
        .host("localhost")
        .port(proxy_address.port())
        .username("user")
        .password("pass")
        .no_proxy("127.0.0.1")
        .build()
        .unwrap();
    let agent = agent(proxy);

    let mut res = agent.get("http://target.test/start").call().unwrap();
    assert_eq!(res.body_mut().read_to_string().unwrap(), "hello");

    let proxied = proxy_server.join().unwrap();
    assert!(header(&proxied[0], "proxy-authorization").is_some());
    let direct = origin.join().unwrap();
    assert!(
        direct[0].starts_with("GET /landed HTTP/1.1\r\n"),
        "{}",
        direct[0]
    );
    assert_eq!(header(&direct[0], "proxy-authorization"), None);
}

#[derive(Debug)]
struct FixedTargetResolver(SocketAddr);

impl Resolver for FixedTargetResolver {
    fn resolve(&self, uri: &Uri, _: &Config, _: NextTimeout) -> Result<ResolvedSocketAddrs, Error> {
        let mut addrs = self.empty();
        if uri.host() == Some("127.0.0.1") {
            addrs.push(SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                uri.port_u16().unwrap_or(80),
            )));
        } else {
            addrs.push(self.0);
        }
        Ok(addrs)
    }
}

fn agent_with_resolver(proxy: Proxy, resolver: impl Resolver) -> Agent {
    let config = Agent::config_builder()
        .proxy(Some(proxy))
        .timeout_global(Some(std::time::Duration::from_secs(10)))
        .build();
    let connector = ().chain(ConnectProxyConnector::default()).chain(TcpConnector::default());
    Agent::with_parts(config, connector, resolver)
}

#[test]
fn connect_resolve_target_sends_single_port_authority() {
    let cases = [
        (
            "https://target.test/",
            SocketAddr::from((Ipv4Addr::new(203, 0, 113, 10), 443)),
            "203.0.113.10:443",
        ),
        (
            "https://target.test:8443/",
            SocketAddr::from((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 8443)),
            "[2001:db8::1]:8443",
        ),
        (
            "https://target.test/",
            SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
                443,
                0,
                7,
            )),
            "[fe80::1]:443",
        ),
        (
            "https://target.test/",
            SocketAddr::from((Ipv4Addr::new(203, 0, 113, 10), 9443)),
            "203.0.113.10:9443",
        ),
    ];

    for (url, resolved, expected_authority) in cases {
        let (address, server) = proxy_server(vec![FORBIDDEN]);
        let proxy = Proxy::builder(ProxyProtocol::Http)
            .host("127.0.0.1")
            .port(address.port())
            .resolve_target(true)
            .build()
            .unwrap();
        let agent = agent_with_resolver(proxy, FixedTargetResolver(resolved));

        let err = agent.get(url).call().unwrap_err();
        assert!(matches!(err, Error::ConnectProxyFailed(_)), "{err:?}");

        let requests = server.join().unwrap();
        let expected_line = format!("CONNECT {expected_authority} HTTP/1.1\r\n");
        assert!(
            requests[0].starts_with(&expected_line),
            "expected {expected_line:?}, got {:?}",
            requests[0]
        );
        assert_eq!(header(&requests[0], "host"), Some(expected_authority));
    }
}

#[test]
fn connect_force_tunnel_with_resolve_target_preserves_inner_host() {
    let (address, server) = proxy_server(vec![ESTABLISHED, OK_HELLO]);
    let proxy = Proxy::builder(ProxyProtocol::Http)
        .host("127.0.0.1")
        .port(address.port())
        .force_tunnel(true)
        .resolve_target(true)
        .build()
        .unwrap();
    let resolved = SocketAddr::from((Ipv4Addr::new(203, 0, 113, 20), 8080));
    let agent = agent_with_resolver(proxy, FixedTargetResolver(resolved));

    let mut res = agent.get("http://target.test:8080/tunnel").call().unwrap();
    assert_eq!(res.body_mut().read_to_string().unwrap(), "hello");

    let requests = server.join().unwrap();
    assert!(
        requests[0].starts_with("CONNECT 203.0.113.20:8080 HTTP/1.1\r\n"),
        "{}",
        requests[0]
    );
    assert_eq!(header(&requests[0], "host"), Some("203.0.113.20:8080"));
    assert!(
        requests[1].starts_with("GET /tunnel HTTP/1.1\r\n"),
        "{}",
        requests[1]
    );
    assert_eq!(header(&requests[1], "host"), Some("target.test:8080"));
}

#[test]
fn connect_without_resolve_target_brackets_ipv6_literal() {
    let (address, server) = proxy_server(vec![FORBIDDEN]);
    let agent = agent(proxy(address, false));

    let err = agent.get("https://[::1]/").call().unwrap_err();
    assert!(matches!(err, Error::ConnectProxyFailed(_)), "{err:?}");

    let requests = server.join().unwrap();
    assert!(
        requests[0].starts_with("CONNECT [::1]:443 HTTP/1.1\r\n"),
        "{}",
        requests[0]
    );
    assert_eq!(header(&requests[0], "host"), Some("[::1]:443"));
}
