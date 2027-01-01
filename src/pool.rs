use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::{fmt, io, mem};

use http::Uri;
use http::uri::{Authority, Scheme};

use crate::Error;
use crate::config::Config;
use crate::http;
use crate::proxy::Proxy;
use crate::transport::time::{Duration, Instant};
use crate::transport::{Buffers, ConnectionDetails, Connector, NextTimeout};
use crate::transport::{RegisterShutdown, ShutdownHandle, Transport};
use crate::util::DebugAuthority;

pub(crate) struct ConnectionPool {
    connector: Box<dyn Connector<Out = Box<dyn Transport>>>,
    pool: Arc<Mutex<Pool>>,
}

impl ConnectionPool {
    pub fn new(connector: Box<dyn Connector<Out = Box<dyn Transport>>>, config: &Config) -> Self {
        ConnectionPool {
            connector,
            pool: Arc::new(Mutex::new(Pool::new(config))),
        }
    }

    /// An idle connection for the uri and config, if the pool has one.
    ///
    /// It needs no resolved addresses, so it is tried before resolving.
    pub fn get(
        &self,
        uri: &Uri,
        config: &Config,
        max_idle_age: Duration,
        now: Instant,
    ) -> Result<Option<Connection>, Error> {
        let key = PoolKey::new(uri, config);

        let conn = self.open_pool(now)?.get(&key, max_idle_age, now);
        let Some(conn) = conn else {
            return Ok(None);
        };

        if uri.scheme() == Some(&Scheme::HTTPS) && !conn.is_tls() {
            return Err(Error::TlsRequired);
        }

        debug!("Use pooled: {:?}", key);
        Ok(Some(conn))
    }

    /// A new connection, which goes back to the pool afterwards if `use_pool` is set.
    pub fn connect(
        &self,
        details: &ConnectionDetails,
        use_pool: bool,
    ) -> Result<Connection, Error> {
        let key = PoolKey::new(details.uri, details.config);

        drop(self.open_pool(details.now)?);

        let transport = self.run_connector(details)?;

        let conn = Connection {
            transport,
            key,
            last_use: details.now,
            pool: if use_pool {
                Arc::downgrade(&self.pool)
            } else {
                // An incompatible request must neither borrow from nor return
                // its newly established connection to the Agent's pool.
                Weak::new()
            },
        };

        Ok(conn)
    }

    fn open_pool(&self, now: Instant) -> Result<MutexGuard<'_, Pool>, Error> {
        let mut pool = self.pool.lock().unwrap();
        if pool.closed {
            let e = io::Error::new(io::ErrorKind::NotConnected, "Agent is shut down");
            return Err(e.into());
        }
        pool.purge(now);
        Ok(pool)
    }

    pub fn run_connector(&self, details: &ConnectionDetails) -> Result<Box<dyn Transport>, Error> {
        let transport = self
            .connector
            .connect(details, None)?
            .ok_or(Error::ConnectionFailed)?;

        Ok(transport)
    }

    /// The [`RegisterShutdown`] for [`ConnectionDetails`], which tracks transports
    /// in this pool until [`shutdown()`](Self::shutdown).
    pub fn make_register_shutdown(&self) -> Arc<RegisterShutdown> {
        let pool = Arc::downgrade(&self.pool);
        Arc::new(move |handle| match pool.upgrade() {
            Some(pool) => pool.lock().unwrap().register_shutdown(handle),
            // Without the pool there is no agent left to shut down.
            None => Ok(()),
        })
    }

    /// Close every connection, idle or in use, and refuse new ones.
    ///
    /// Connections in use are shut down through the handles their connectors
    /// registered. That interrupts calls blocked on them in other threads.
    pub fn shutdown(&self) {
        let (idle, handles) = {
            let mut pool = self.pool.lock().unwrap();
            pool.closed = true;
            (
                mem::take(&mut pool.lru),
                mem::take(&mut pool.shutdown_handles),
            )
        };

        // Drop idle connections outside the lock before upgrading the handles.
        // This closes their transports and lets their weak handles expire,
        // avoiding redundant shutdown calls. Weak::upgrade skips expired handles
        // without a separate purge.
        drop(idle);

        // Shut down the remaining live transports outside the lock.
        for handle in handles.iter().filter_map(Weak::upgrade) {
            handle.shutdown();
        }
    }

    #[cfg(test)]
    /// Exposed for testing the pool count.
    pub fn pool_count(&self) -> usize {
        let lock = self.pool.lock().unwrap();
        lock.lru.len()
    }
}

pub(crate) struct Connection {
    transport: Box<dyn Transport>,
    key: PoolKey,
    last_use: Instant,
    pool: Weak<Mutex<Pool>>,
}

impl Connection {
    pub fn buffers(&mut self) -> &mut dyn Buffers {
        self.transport.buffers()
    }

    pub fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        // An already expired budget must fail here. Transports can't set a zero
        // socket timeout and would instead grant a short grace period per call.
        if timeout.after.is_zero() {
            return Err(Error::Timeout(timeout.reason));
        }
        self.transport.transmit_output(amount, timeout)
    }

    pub fn maybe_await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        if timeout.after.is_zero() {
            return Err(Error::Timeout(timeout.reason));
        }
        self.transport.maybe_await_input(timeout)
    }

    pub fn consume_input(&mut self, amount: usize) {
        self.transport.buffers().input_consume(amount)
    }

    pub fn close(self) {
        debug!("Close: {:?}", self.key);
        // Just consume self.
    }

    pub fn reuse(mut self, now: Instant) {
        if !self.transport.buffers().input().is_empty() {
            // Unconsumed input means the server sent more bytes than the body
            // we read. Same condition as the probe below, only the bytes are
            // already in our buffer instead of still in the socket.
            debug!("Unconsumed input. Closing connection");
            return;
        }

        if !self.transport.is_open() {
            // The purpose of probing is that is_open() for tcp connector attempts
            // to read some more bytes. If that succeeds, the connection is considered
            // _NOT_ open, since that means we either failed to read the previous
            // body to end, or the server sent bogus data after the body. Either
            // is a condition where we mustn't reuse the connection.
            return;
        }
        self.last_use = now;

        let Some(arc) = self.pool.upgrade() else {
            debug!("Pool gone: {:?}", self.key);
            return;
        };

        debug!("Return to pool: {:?}", self.key);

        let mut pool = arc.lock().unwrap();

        if pool.closed {
            debug!("Pool shut down: {:?}", self.key);
            return;
        }

        pool.add(self);
    }

    pub fn is_tls(&self) -> bool {
        self.transport.is_tls()
    }

    fn age(&self, now: Instant) -> Duration {
        now.duration_since(self.last_use)
    }

    fn is_open(&mut self) -> bool {
        self.transport.is_open()
    }
}

/// Forwarded requests share connections by proxy. Other connections are keyed
/// by the destination scheme and authority and the proxy setting.
///
///
/// ```notrust
/// abc://username:password@example.com:123/path/data?key=value&key2=value2#fragid1
/// |-|   |-------------------------------||--------| |-------------------| |-----|
///  |                  |                       |               |              |
/// scheme          authority                 path            query         fragment
/// ```
///
/// It's correct to include username/password since connections with differing such and
/// the same host/port must not be mixed up.
///
#[derive(Clone, PartialEq, Eq)]
struct PoolKey(Arc<PoolKeyInner>);

impl PoolKey {
    fn new(uri: &Uri, config: &Config) -> Self {
        if let Some(proxy) = config.forward_proxy(uri) {
            return PoolKey(Arc::new(PoolKeyInner::ForwardProxy(proxy.clone())));
        }
        // Keep the configured proxy in the key even when the target bypasses it.
        // Custom connectors may use that configuration to choose a transport.
        PoolKey::for_destination(uri, config.proxy())
    }

    fn for_destination(uri: &Uri, proxy: Option<&Proxy>) -> Self {
        let inner = PoolKeyInner::Destination {
            scheme: uri.scheme().expect("uri with scheme").clone(),
            authority: uri.authority().expect("uri with authority").clone(),
            proxy: proxy.cloned(),
        };

        PoolKey(Arc::new(inner))
    }
}

#[derive(PartialEq, Eq)]
enum PoolKeyInner {
    Destination {
        scheme: Scheme,
        authority: Authority,
        proxy: Option<Proxy>,
    },
    ForwardProxy(Proxy),
}

#[derive(Debug)]
struct Pool {
    lru: VecDeque<Connection>,
    max_idle_connections: usize,
    max_idle_connections_per_host: usize,
    max_idle_age: Duration,
    /// Every transport the connectors created, idle or in use, until dropped.
    /// Weak, so that dropping a transport closes it as before.
    shutdown_handles: Vec<Weak<dyn ShutdownHandle>>,
    /// Set by [`ConnectionPool::shutdown()`]. No connections are made after that.
    closed: bool,
}

impl Pool {
    fn new(config: &Config) -> Self {
        Pool {
            lru: VecDeque::new(),
            max_idle_connections: config.max_idle_connections(),
            max_idle_connections_per_host: config.max_idle_connections_per_host(),
            max_idle_age: config.max_idle_age().into(),
            shutdown_handles: Vec::new(),
            closed: false,
        }
    }

    fn register_shutdown(&mut self, handle: Weak<dyn ShutdownHandle>) -> Result<(), Error> {
        // Checked under the same lock as shutdown(), so that a connection made
        // while the shutdown runs cannot escape it.
        if self.closed {
            let e = io::Error::new(io::ErrorKind::NotConnected, "Agent is shut down");
            return Err(e.into());
        }

        self.shutdown_handles.push(handle);

        Ok(())
    }

    fn purge(&mut self, now: Instant) {
        while self.lru.len() > self.max_idle_connections || self.front_is_too_old(now) {
            self.lru.pop_front();
        }

        // Evicting idle connections can expire their shutdown handles.
        self.shutdown_handles.retain(|h| h.strong_count() > 0);
    }

    fn front_is_too_old(&self, now: Instant) -> bool {
        self.lru.front().map(|c| c.age(now)) > Some(self.max_idle_age)
    }

    fn add(&mut self, conn: Connection) {
        let key = conn.key.clone();
        let now = conn.last_use;
        self.lru.push_back(conn);
        self.purge(now);

        // Only the host of the added connection can have gone over the per host
        // limit, and only by this one connection. Checking that here, for this
        // host alone, keeps purge() from comparing the keys of all idle
        // connections with each other on every request. The keys hold the uri
        // authority, which a redirect can make very long.
        let same_host = self.lru.iter().filter(|c| c.key == key).count();

        if same_host > self.max_idle_connections_per_host {
            // Drop the oldest connection of this host.
            // unwrap is ok because we just added one with this key.
            let oldest = self.lru.iter().position(|c| c.key == key).unwrap();
            self.lru.remove(oldest);
        }
    }

    fn get(&mut self, key: &PoolKey, max_idle_age: Duration, now: Instant) -> Option<Connection> {
        while let Some(i) = self.lru.iter().position(|c| c.key == *key) {
            let mut conn = self.lru.remove(i).unwrap(); // unwrap ok since we just got the position

            // Before we release the connection, we probe that it appears to still work.
            if !conn.is_open() {
                // This connection is broken. Try find another one.
                continue;
            }

            if conn.age(now) >= max_idle_age {
                // A max_duration that is shorter in the request than the pool.
                // This connection survives in the pool, but is not used for this
                // specific connection.
                continue;
            }

            return Some(conn);
        }
        None
    }
}

impl fmt::Debug for ConnectionPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionPool")
            .field("connector", &self.connector)
            .finish()
    }
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("key", &self.key)
            .field("conn", &self.transport)
            .finish()
    }
}

impl fmt::Debug for PoolKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.as_ref() {
            PoolKeyInner::Destination {
                scheme,
                authority,
                proxy,
            } => f
                .debug_struct("PoolKey")
                .field("scheme", scheme)
                .field("authority", &DebugAuthority(authority))
                .field("proxy", proxy)
                .finish(),
            PoolKeyInner::ForwardProxy(proxy) => {
                f.debug_tuple("PoolKey::ForwardProxy").field(proxy).finish()
            }
        }
    }
}

#[cfg(all(test, feature = "_test"))]
mod test {
    use super::*;

    #[test]
    fn destination_pool_key_accepts_unrecognized_schemes() {
        PoolKey::for_destination(&Uri::from_static("zzz://example.com"), None);
    }

    #[test]
    fn no_reuse_with_unconsumed_input() {
        use crate::test::init_test_log;
        use crate::transport::set_handler;

        init_test_log();

        // The body is 5 bytes, but the server sends 9. The 4 extra bytes end
        // up in the input buffer. A connection with unconsumed input must not
        // go back into the pool.
        set_handler("/trailing", 200, &[("content-length", "5")], b"hellojunk");

        let agent = crate::Agent::new_with_defaults();
        let mut res = agent.get("https://example.test/trailing").call().unwrap();
        assert_eq!(res.body_mut().read_to_string().unwrap(), "hello");

        assert_eq!(agent.pool_count(), 0);
    }

    #[test]
    fn reuse_after_reading_exactly_content_length() {
        use crate::test::init_test_log;
        use crate::transport::set_handler;
        use std::io::Read;

        init_test_log();

        // A reader that knows the length and stops at the last byte never
        // asks for the end of the body. The connection is still complete.
        set_handler("/exact", 200, &[("content-length", "5")], b"hello");

        let agent = crate::Agent::new_with_defaults();
        let mut res = agent.get("https://example.test/exact").call().unwrap();
        let mut buf = [0; 5];
        res.body_mut().as_reader().read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");

        assert_eq!(agent.pool_count(), 1);
    }

    #[test]
    fn no_reuse_before_the_whole_body_is_read() {
        use crate::test::init_test_log;
        use crate::transport::set_handler;
        use std::io::Read;

        init_test_log();

        set_handler("/partial", 200, &[("content-length", "5")], b"hello");

        let agent = crate::Agent::new_with_defaults();
        let mut res = agent.get("https://example.test/partial").call().unwrap();
        let mut buf = [0; 3];
        res.body_mut().as_reader().read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hel");
        assert_eq!(agent.pool_count(), 0);

        drop(res);
        assert_eq!(agent.pool_count(), 0);
    }

    #[test]
    fn close_delimited_body_survives_partial_read() {
        use crate::transport::set_handler;
        use std::io::Read;

        set_handler("/until-close", 200, &[("connection", "close")], b"hello");
        let agent = crate::Agent::new_with_defaults();
        let mut res = agent
            .get("https://example.test/until-close")
            .call()
            .unwrap();
        let mut reader = res.body_mut().as_reader();
        let mut first = [0; 1];
        reader.read_exact(&mut first).unwrap();
        let mut rest = [0; 4];
        reader.read_exact(&mut rest).unwrap();
        assert_eq!(&first, b"h");
        assert_eq!(&rest, b"ello");
    }
}

#[cfg(test)]
mod config_pooling_tests {
    use super::*;
    use crate::Agent;
    use crate::transport::LazyBuffers;
    use crate::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Debug, Default)]
    struct CountingConnector {
        count: AtomicUsize,
        unsecured: Arc<AtomicBool>,
    }

    impl Connector for CountingConnector {
        type Out = TestTransport;

        fn connect(
            &self,
            _: &ConnectionDetails,
            _: Option<()>,
        ) -> Result<Option<Self::Out>, Error> {
            let id = self.count.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Some(TestTransport {
                id,
                unsecured: self.unsecured.clone(),
                buffers: LazyBuffers::new(1024, 1024),
            }))
        }
    }

    #[derive(Debug)]
    struct TestTransport {
        id: usize,
        unsecured: Arc<AtomicBool>,
        buffers: LazyBuffers,
    }

    impl Transport for TestTransport {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }
        fn transmit_output(&mut self, _: usize, _: NextTimeout) -> Result<(), Error> {
            Ok(())
        }
        fn await_input(&mut self, _: NextTimeout) -> Result<bool, Error> {
            let body = self.id.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            self.buffers.input_append_buf()[..response.len()].copy_from_slice(response.as_bytes());
            self.buffers.input_appended(response.len());
            Ok(true)
        }
        fn is_open(&mut self) -> bool {
            true
        }
        fn is_tls(&self) -> bool {
            !self.unsecured.load(Ordering::SeqCst)
        }
    }

    #[derive(Debug)]
    struct CountingResolver(Arc<AtomicUsize>);

    impl Resolver for CountingResolver {
        fn resolve(
            &self,
            uri: &Uri,
            config: &Config,
            timeout: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, Error> {
            self.0.fetch_add(1, Ordering::SeqCst);
            DefaultResolver::default().resolve(uri, config, timeout)
        }
    }

    #[test]
    fn pooled_connection_is_not_resolved_again() {
        let resolves = Arc::new(AtomicUsize::new(0));
        let agent = Agent::with_parts(
            Agent::config_builder().proxy(None).build(),
            CountingConnector::default(),
            CountingResolver(resolves.clone()),
        );

        for _ in 0..3 {
            let mut res = agent.get("https://127.0.0.1/").call().unwrap();
            assert_eq!(res.body_mut().read_to_string().unwrap(), "1");
        }

        assert_eq!(resolves.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pooled_https_rechecks_transport_tls() {
        let connector = CountingConnector::default();
        let unsecured = connector.unsecured.clone();
        let config = Agent::config_builder().proxy(None).build();
        let agent = Agent::with_parts(config.clone(), connector, DefaultResolver::default());
        assert_eq!(request(&agent, config), "1");

        // A bespoke transport can remain open but no longer report TLS.
        unsecured.store(true, Ordering::SeqCst);
        let result = agent.get("https://127.0.0.1/").call();
        assert!(matches!(result, Err(Error::TlsRequired)), "{result:?}");
    }

    fn agent(config: Config) -> Agent {
        Agent::with_parts(
            config,
            CountingConnector::default(),
            DefaultResolver::default(),
        )
    }

    fn request(agent: &Agent, config: Config) -> String {
        let mut req = http::Request::get("https://127.0.0.1/").body(()).unwrap();
        req.extensions_mut()
            .insert(crate::config::RequestLevelConfig(config));
        agent.run(req).unwrap().body_mut().read_to_string().unwrap()
    }

    fn check_override(config: Config) {
        let base = Agent::config_builder().proxy(None).build();
        check_configs(base, config);
    }

    fn check_configs(base: Config, config: Config) {
        let agent = agent(base.clone());
        assert_eq!(request(&agent, base.clone()), "1");
        assert_eq!(
            request(&agent, config.clone()),
            "2",
            "override must bypass existing connection"
        );
        assert_eq!(request(&agent, config), "3", "override must not enter pool");
        assert_eq!(
            request(&agent, base),
            "1",
            "Agent connection must remain reusable"
        );
    }

    #[test]
    fn connection_overrides_bypass_pool() {
        check_override(Agent::config_builder().proxy(None).no_delay(false).build());
        check_override(
            Agent::config_builder()
                .proxy(None)
                .ip_family(crate::config::IpFamily::Ipv4Only)
                .build(),
        );
        check_override(
            Agent::config_builder()
                .proxy(None)
                .input_buffer_size(4096)
                .build(),
        );
        check_override(
            Agent::config_builder()
                .proxy(None)
                .output_buffer_size(4096)
                .build(),
        );
        check_override(
            Agent::config_builder()
                .proxy(None)
                .user_agent("custom")
                .build(),
        );
    }

    #[test]
    fn forwarded_and_direct_connections_to_same_authority_do_not_share_pool() {
        let proxy = crate::Proxy::builder(crate::ProxyProtocol::Http)
            .host("127.0.0.1")
            .port(8080)
            .no_proxy("127.0.0.1")
            .build()
            .unwrap();
        let config = Agent::config_builder().proxy(Some(proxy)).build();
        let agent = agent(config);

        let request = |uri| {
            agent
                .get(uri)
                .call()
                .unwrap()
                .body_mut()
                .read_to_string()
                .unwrap()
        };
        let forwarded = "http://forwarded.test/";
        let direct = "http://127.0.0.1:8080/";
        assert_eq!(request(forwarded), "1");
        assert_eq!(request(direct), "2");
        assert_eq!(request(forwarded), "1");
        assert_eq!(request(direct), "2");
    }

    #[test]
    fn request_settings_preserve_pooling() {
        let base = Agent::config_builder().proxy(None).build();
        let agent = agent(base.clone());
        assert_eq!(request(&agent, base), "1");
        let config = Agent::config_builder()
            .proxy(None)
            .https_only(true)
            .http_status_as_error(false)
            .timeout_global(Some(std::time::Duration::from_secs(10)))
            .max_response_header_size(4096)
            .build();
        assert_eq!(request(&agent, config), "1");
    }

    #[test]
    #[cfg(feature = "_tls")]
    fn client_identity_isolation() {
        use crate::tls::{Certificate, ClientCert, PrivateKey, TlsConfig};
        // The transport is synthetic: these bytes identify credentials without
        // performing a handshake. Response bodies identify actual connections.
        let identity = |bytes: &'static [u8]| {
            ClientCert::new_with_certs(
                &[Certificate::from_der(bytes)],
                PrivateKey::from_pem(
                    b"-----BEGIN PRIVATE KEY-----\nQQ==\n-----END PRIVATE KEY-----\n",
                )
                .unwrap(),
            )
        };
        let config = |cert| {
            Agent::config_builder()
                .proxy(None)
                .tls_config(TlsConfig::builder().client_cert(cert).build())
                .build()
        };
        let a = config(Some(identity(b"A")));
        let b = config(Some(identity(b"B")));
        let none = config(None);
        check_configs(a.clone(), b);
        check_configs(a.clone(), none.clone());
        check_configs(none, a.clone());
        let agent = agent(a.clone());
        assert_eq!(request(&agent, a.clone()), "1");
        assert_eq!(
            request(&agent, a),
            "1",
            "cloned credentials can reuse connections"
        );
    }

    #[test]
    #[cfg(feature = "_tls")]
    fn tls_overrides_bypass_pool() {
        use crate::tls::{RootCerts, TlsConfig, TlsProvider};
        for tls in [
            TlsConfig::builder().disable_verification(true).build(),
            TlsConfig::builder().use_sni(false).build(),
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .build(),
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        ] {
            check_override(Agent::config_builder().proxy(None).tls_config(tls).build());
        }
    }
}

#[cfg(test)]
mod shutdown_registry_tests {
    use super::*;
    use crate::Agent;
    use crate::config::RequestLevelConfig;
    use crate::transport::{TcpConnector, boxed_connector};
    use crate::unversioned::resolver::DefaultResolver;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug, Default)]
    struct Flag(AtomicBool);

    impl ShutdownHandle for Flag {
        fn shutdown(&self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn weak(flag: &Arc<Flag>) -> Weak<dyn ShutdownHandle> {
        Arc::downgrade(flag) as Weak<dyn ShutdownHandle>
    }

    fn handle_count(pool: &ConnectionPool) -> usize {
        pool.pool.lock().unwrap().shutdown_handles.len()
    }

    #[derive(Debug)]
    struct IdleTransport {
        _handle: Arc<Flag>,
    }

    impl Transport for IdleTransport {
        fn buffers(&mut self) -> &mut dyn Buffers {
            unreachable!("only used for idle eviction")
        }

        fn transmit_output(&mut self, _: usize, _: NextTimeout) -> Result<(), Error> {
            unreachable!("only used for idle eviction")
        }

        fn await_input(&mut self, _: NextTimeout) -> Result<bool, Error> {
            unreachable!("only used for idle eviction")
        }

        fn is_open(&mut self) -> bool {
            unreachable!("only used for idle eviction")
        }
    }

    #[test]
    fn purge_removes_handles_of_evicted_connections() {
        for config in [
            Agent::config_builder().max_idle_connections(0).build(),
            Agent::config_builder()
                .max_idle_connections_per_host(0)
                .build(),
        ] {
            let mut pool = Pool::new(&config);
            let now = Instant::now();
            let handle = Arc::new(Flag::default());
            pool.register_shutdown(weak(&handle)).unwrap();
            pool.add(Connection {
                transport: Box::new(IdleTransport { _handle: handle }),
                key: PoolKey::for_destination(&Uri::from_static("http://example.test/"), None),
                last_use: now,
                pool: Weak::new(),
            });

            pool.purge(now);

            assert!(pool.lru.is_empty());
            assert!(pool.shutdown_handles.is_empty());
        }
    }

    #[test]
    fn add_drops_oldest_connection_over_per_host_limit() {
        let config = Agent::config_builder()
            .max_idle_connections_per_host(3)
            .build();
        let mut pool = Pool::new(&config);
        let now = Instant::now();

        let key = |uri| PoolKey::for_destination(&Uri::from_static(uri), None);
        let (a, b) = ("http://a.test/", "http://b.test/");

        // The fourth connection to a is one too many. Its oldest must go.
        for uri in [a, b, a, a, a] {
            pool.add(Connection {
                transport: Box::new(IdleTransport {
                    _handle: Arc::new(Flag::default()),
                }),
                key: key(uri),
                last_use: now,
                pool: Weak::new(),
            });
        }

        let keys: Vec<_> = pool.lru.iter().map(|c| c.key.clone()).collect();
        assert_eq!(keys, [b, a, a, a].map(key));
    }

    #[test]
    fn bypassing_pool_purges_expired_shutdown_handles() {
        let config = Agent::config_builder().proxy(None).build();
        // This connector returns no transport, so registration cannot hide a
        // missing purge when the request bypasses connection reuse.
        let agent = Agent::with_parts(config, (), DefaultResolver::default());
        let handle = Arc::new(Flag::default());
        agent.pool.make_register_shutdown()(weak(&handle)).unwrap();
        drop(handle);

        let config = Agent::config_builder().proxy(None).no_delay(false).build();
        let mut request = http::Request::get("http://127.0.0.1/").body(()).unwrap();
        request.extensions_mut().insert(RequestLevelConfig(config));

        assert!(matches!(agent.run(request), Err(Error::ConnectionFailed)));
        assert_eq!(handle_count(&agent.pool), 0);
    }

    #[test]
    fn shutdown_reaches_live_handles_and_refuses_new_ones() {
        let connector = boxed_connector(TcpConnector::default());
        let pool = ConnectionPool::new(connector, &Config::default());
        let register = pool.make_register_shutdown();

        let live = Arc::new(Flag::default());
        let dropped = Arc::new(Flag::default());
        register(weak(&live)).unwrap();
        register(weak(&dropped)).unwrap();
        assert_eq!(handle_count(&pool), 2);

        // The pool only holds a Weak. Purging removes a dropped transport's entry.
        drop(dropped);
        pool.pool.lock().unwrap().purge(Instant::now());
        let other = Arc::new(Flag::default());
        register(weak(&other)).unwrap();
        assert_eq!(handle_count(&pool), 2);

        pool.shutdown();
        assert!(live.0.load(Ordering::SeqCst));
        assert!(other.0.load(Ordering::SeqCst));

        // Registration takes the same lock as the shutdown, so a transport
        // created while the shutdown runs cannot escape it.
        let late = Arc::new(Flag::default());
        let err = register(weak(&late)).unwrap_err();
        assert!(
            matches!(&err, Error::Io(e) if e.kind() == io::ErrorKind::NotConnected),
            "{err:?}"
        );
        assert!(!late.0.load(Ordering::SeqCst));
    }
}
