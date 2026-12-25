use std::fmt;
use std::io::Write;
use std::net::SocketAddr;
use ureq_proto::parser::try_parse_response;

use http::{HeaderValue, StatusCode};

use crate::Error;
use crate::config::DEFAULT_USER_AGENT;
use crate::http;
use crate::transport::{Buffers, ConnectionDetails, Connector, Either, ResolvedSocketAddrs};
use crate::transport::{NextTimeout, Transport, TransportAdapter};
use crate::util::{HeadScan, SchemeExt, UriExt};

/// Connector for CONNECT proxy settings.
///
/// This operates on the previous chained transport typically a TcpConnector optionally
/// wrapped in TLS.
#[derive(Default)]
pub struct ConnectProxyConnector(());

impl<In: Transport> Connector<In> for ConnectProxyConnector {
    type Out = Either<In, Box<dyn Transport>>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, Error> {
        // If there is already a connection, do nothing.
        if let Some(transport) = chained {
            return Ok(Some(Either::A(transport)));
        }

        // If we're using a CONNECT proxy, we need to resolve that hostname.
        let maybe_connect_uri = details.config.connect_proxy_uri();

        let Some(connect_uri) = maybe_connect_uri else {
            // Not using CONNECT
            return Ok(None);
        };

        let target = details.uri;
        let target_addrs = &details.addrs;

        // Check if this host matches NO_PROXY
        // unwrap is ok because connect_proxy_uri() above checks it.
        let proxy = details.config.proxy().unwrap();
        if proxy.is_no_proxy(target) {
            return Ok(None);
        }

        // Forwarding uses the request's headers. Only CONNECT writes the configured
        // User-Agent and target authority separately.
        let connect = if details.config.forward_proxy(target).is_some() {
            None
        } else {
            let user_agent = details.config.user_agent().as_str(DEFAULT_USER_AGENT);
            if let Some(v) = user_agent {
                HeaderValue::from_str(v).map_err(http::Error::from)?;
            }
            let authority = connect_authority(target, target_addrs, proxy.resolve_target())?;
            Some((user_agent, authority))
        };

        // TODO(martin): it's a bit weird to put the CONNECT proxy
        // resolver timeout as part of Timeout::Connect, but we don't
        // have anything more granular for now.
        let timeout_at = |now| details.timeout.remaining_at(details.now, now).check();
        let proxy_addrs = details.resolver.resolve(
            connect_uri,
            details.config,
            timeout_at((details.current_time)())?,
        )?;
        let proxy_config = details.config.clone_without_proxy();
        let now = (details.current_time)();

        // ConnectionDetails to establish a connection to the CONNECT
        // proxy itself.
        let proxy_details = ConnectionDetails {
            uri: connect_uri,
            addrs: proxy_addrs,
            config: &proxy_config,
            request_level: details.request_level,
            resolver: details.resolver,
            now,
            timeout: timeout_at(now)?,
            current_time: details.current_time.clone(),
            run_connector: details.run_connector.clone(),
            register_shutdown: details.register_shutdown.clone(),
        };

        let transport = (details.run_connector)(&proxy_details)?;
        if proxy_details.needs_tls() && !transport.is_tls() {
            return Err(Error::TlsRequired);
        }

        // Plain-HTTP forwarding: the request goes to the proxy in absolute-form, there is
        // no tunnel. The transport may be TLS to the proxy, but the target is plain HTTP.
        let Some((user_agent, target_authority)) = connect else {
            trace!("Forward plain HTTP via proxy");
            return Ok(Some(Either::B(transport)));
        };

        let mut w = TransportAdapter::new(transport, details.current_time.clone());
        w.set_timeout_at(details.timeout, details.now);

        write!(w, "CONNECT {} HTTP/1.1\r\n", target_authority)?;
        write!(w, "Host: {}\r\n", target_authority)?;
        if let Some(v) = user_agent {
            write!(w, "User-Agent: {}\r\n", v)?;
        }
        write!(w, "Proxy-Connection: Keep-Alive\r\n")?;

        if let Some(auth) = proxy.basic_auth_value() {
            write!(w, "Proxy-Authorization: {}\r\n", auth)?;
        }

        write!(w, "\r\n")?;
        w.flush()?;

        let mut transport = w.into_inner();

        let mut head_scan = HeadScan::default();
        let response = loop {
            let made_progress =
                transport.maybe_await_input(timeout_at((details.current_time)())?)?;
            let buffers = transport.buffers();
            let input = buffers.input();
            if !head_scan.should_parse(input) && made_progress {
                buffers.input_consume(0);
                continue;
            }
            let Some((used_input, response)) = try_parse_response::<20>(input)? else {
                buffers.input_consume(0);
                if !made_progress {
                    let reason = "proxy server did not respond".to_string();
                    return Err(Error::ConnectProxyFailed(reason));
                }
                continue;
            };
            buffers.input_consume(used_input);
            break response;
        };

        match response.status() {
            StatusCode::OK => {
                trace!("CONNECT proxy connected");
            }
            x => {
                let reason = format!("proxy server responded {}/{}", x.as_u16(), x.as_str());
                return Err(Error::ConnectProxyFailed(reason));
            }
        }

        // CONNECT establishes a new connection context for the target. The transport
        // might have TLS to the proxy, but it does not have TLS to the target yet.
        Ok(Some(Either::B(TunnelTransport(transport).boxed())))
    }
}

fn connect_authority(
    target: &http::Uri,
    target_addrs: &ResolvedSocketAddrs,
    resolve_target: bool,
) -> Result<String, Error> {
    target.ensure_valid_url()?;

    if resolve_target {
        // In run() we do the resolution of the target (proxied) host, at this
        // point we should have at least one IP address.
        //
        // TODO(martin): On fail try more addresses
        let resolved = target_addrs.first().ok_or(Error::HostNotFound)?;
        // Drop any IPv6 interface scope_id; it is local to this host.
        let addr = SocketAddr::new(resolved.ip(), resolved.port());
        return Ok(addr.to_string());
    }

    // unwraps are ok because ensure_valid_url() checks it.
    let target_host = target.host().unwrap();
    let target_port = target
        .port_u16()
        .unwrap_or(target.scheme().unwrap().default_port().unwrap());
    Ok(format!("{target_host}:{target_port}"))
}

#[derive(Debug)]
struct TunnelTransport(Box<dyn Transport>);

impl Transport for TunnelTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        self.0.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        false
    }
}

impl fmt::Debug for ConnectProxyConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConnector").finish()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::config::Config;
    use crate::transport::LazyBuffers;
    use crate::transport::time::{Duration, Instant};
    use crate::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
    use crate::{Agent, Timeout};
    use std::collections::VecDeque;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Default)]
    struct State {
        elapsed: u64,
        dns: Vec<NextTimeout>,
        connects: Vec<NextTimeout>,
        writes: Vec<NextTimeout>,
        reads: Vec<NextTimeout>,
    }

    #[derive(Debug)]
    struct TimedResolver(Arc<Mutex<State>>, u64);

    impl Resolver for TimedResolver {
        fn resolve(
            &self,
            _: &http::Uri,
            _: &Config,
            timeout: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, Error> {
            let mut state = self.0.lock().unwrap();
            state.dns.push(timeout);
            state.elapsed += self.1;
            let mut addrs = self.empty();
            addrs.push(SocketAddr::from(([127, 0, 0, 1], 8080)));
            Ok(addrs)
        }
    }

    #[derive(Debug)]
    struct TimedTransport {
        state: Arc<Mutex<State>>,
        replies: VecDeque<&'static [u8]>,
        buffers: LazyBuffers,
    }

    impl Transport for TimedTransport {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }
        fn transmit_output(&mut self, _: usize, timeout: NextTimeout) -> Result<(), Error> {
            self.state
                .lock()
                .unwrap()
                .writes
                .push(timeout.for_write().check()?);
            Ok(())
        }
        fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
            let timeout = timeout.for_read().check()?;
            let mut state = self.state.lock().unwrap();
            state.reads.push(timeout);
            if timeout.after < Duration::from_millis(20) {
                state.elapsed += timeout.after.as_millis() as u64;
                return Err(Error::Timeout(timeout.reason));
            }
            state.elapsed += 20;
            let bytes = self.replies.pop_front().unwrap();
            self.buffers.input_append_buf()[..bytes.len()].copy_from_slice(bytes);
            self.buffers.input_appended(bytes.len());
            Ok(true)
        }
        fn is_open(&mut self) -> bool {
            true
        }
    }

    #[test]
    fn proxy_setup_and_fragmented_response_share_one_budget() {
        for reason in [Timeout::Global, Timeout::PerCall, Timeout::Connect] {
            for (budget, dns_time) in [(100, 20), (200, 20), (100, 100)] {
                let state = Arc::new(Mutex::new(State {
                    elapsed: 10,
                    ..State::default()
                }));
                let resolver = TimedResolver(state.clone(), dns_time);
                let config = Agent::config_builder()
                    .proxy(Some(
                        crate::Proxy::builder(crate::ProxyProtocol::Http)
                            .host("127.0.0.1")
                            .port(8080)
                            .force_tunnel(true)
                            .build()
                            .unwrap(),
                    ))
                    .build();
                let uri = "http://example.test/".parse().unwrap();
                let start = Instant::now();
                let clock = state.clone();
                let connection_state = state.clone();
                let details = ConnectionDetails {
                    uri: &uri,
                    addrs: resolver.empty(),
                    config: &config,
                    request_level: false,
                    resolver: &resolver,
                    now: start,
                    timeout: NextTimeout {
                        after: Duration::from_millis(budget),
                        reason,
                        per_read: Some(Duration::from_secs(2)),
                        per_write: Some(Duration::from_secs(3)),
                    },
                    current_time: Arc::new(move || {
                        start + Duration::from_millis(clock.lock().unwrap().elapsed)
                    }),
                    run_connector: Arc::new(move |details| {
                        let mut state = connection_state.lock().unwrap();
                        state.connects.push(details.timeout);
                        assert_eq!(details.now, start + Duration::from_millis(state.elapsed));
                        state.elapsed += 20;
                        Ok(TimedTransport {
                            state: connection_state.clone(),
                            buffers: LazyBuffers::new(1024, 1024),
                            replies: VecDeque::from([
                                b"HTTP/1.1 200".as_slice(),
                                b" Connection",
                                b" established\r\n\r\n",
                            ]),
                        }
                        .boxed())
                    }),
                    register_shutdown: Arc::new(|_| Ok(())),
                };
                let result = ConnectProxyConnector::default().connect(&details, None::<()>);
                let state = state.lock().unwrap();
                assert_eq!(state.dns[0].after, Duration::from_millis(budget - 10));
                if dns_time == 100 {
                    assert!(state.connects.is_empty());
                    assert!(state.writes.is_empty());
                } else {
                    assert_eq!(state.connects[0].after, Duration::from_millis(budget - 30));
                    assert!(!state.writes.is_empty());
                    for timeout in &state.writes {
                        assert_eq!(timeout.after, Duration::from_millis(budget - 50));
                        assert_eq!(timeout.per_write, Some(Duration::from_secs(3)));
                    }
                    assert_eq!(
                        state
                            .reads
                            .iter()
                            .map(|t| t.after.as_millis())
                            .collect::<Vec<_>>(),
                        vec![
                            (budget - 50) as u128,
                            (budget - 70) as u128,
                            (budget - 90) as u128
                        ]
                    );
                    assert_eq!(state.elapsed, budget.min(110));
                }
                if budget == 200 {
                    assert!(result.is_ok());
                } else {
                    assert!(matches!(result, Err(Error::Timeout(actual)) if actual == reason));
                }
            }
        }
    }

    #[test]
    fn resolve_target_without_addrs_returns_host_not_found() {
        let state = Arc::new(Mutex::new(State::default()));
        let resolver = TimedResolver(state.clone(), 0);
        let config = Agent::config_builder()
            .proxy(Some(
                crate::Proxy::builder(crate::ProxyProtocol::Http)
                    .host("127.0.0.1")
                    .port(8080)
                    .resolve_target(true)
                    .build()
                    .unwrap(),
            ))
            .build();
        let uri = "https://example.test/".parse().unwrap();
        let start = Instant::now();
        let details = ConnectionDetails {
            uri: &uri,
            addrs: resolver.empty(),
            config: &config,
            request_level: false,
            resolver: &resolver,
            now: start,
            timeout: NextTimeout::default(),
            current_time: Arc::new(move || start),
            run_connector: Arc::new(|_| unreachable!("proxy must not be contacted")),
            register_shutdown: Arc::new(|_| Ok(())),
        };
        let result = ConnectProxyConnector::default().connect(&details, None::<()>);
        assert!(matches!(result, Err(Error::HostNotFound)));
        assert!(state.lock().unwrap().dns.is_empty());
    }
}
