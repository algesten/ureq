//! Agent configuration

use std::fmt;
use std::iter;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use http::Uri;
use http::uri::Scheme;

use crate::middleware::{Middleware, MiddlewareChain};
use crate::{Agent, AsSendBody, Proxy, RequestBuilder};
use crate::{Body, Error, http};

#[cfg(feature = "_tls")]
use crate::tls::TlsConfig;

pub use ureq_proto::client::RedirectAuthHeaders;

mod private {
    use super::Config;

    pub trait ConfigScope {
        fn config(&mut self) -> &mut Config;
    }
}

pub(crate) mod typestate {
    use super::*;
    use crate::request_ext::WithAgent;

    /// Typestate for [`Config`] when configured for an [`Agent`].
    pub struct AgentScope(pub(crate) Config);
    /// Typestate for [`Config`] when configured on the [`RequestBuilder`] level.
    pub struct RequestScope<Any>(pub(crate) RequestBuilder<Any>);
    /// Typestate for for [`Config`] when configured via [`Agent::configure_request`].
    pub struct HttpCrateScope<S: AsSendBody>(pub(crate) http::Request<S>);
    /// Typestate for for [`Config`] when configured via [`crate::RequestExt::with_agent`].
    pub struct RequestExtScope<'a, S: AsSendBody>(pub(crate) WithAgent<'a, S>);

    impl private::ConfigScope for AgentScope {
        fn config(&mut self) -> &mut Config {
            &mut self.0
        }
    }

    impl<Any> private::ConfigScope for RequestScope<Any> {
        fn config(&mut self) -> &mut Config {
            self.0.request_level_config()
        }
    }

    impl<S: AsSendBody> private::ConfigScope for HttpCrateScope<S> {
        fn config(&mut self) -> &mut Config {
            // This unwrap is OK, because we should not construct an
            // HttpCrateScope without first ensure it is there.
            let req_level: &mut RequestLevelConfig = self.0.extensions_mut().get_mut().unwrap();
            &mut req_level.0
        }
    }

    impl<S: AsSendBody> private::ConfigScope for RequestExtScope<'_, S> {
        fn config(&mut self) -> &mut Config {
            self.0.request_level_config()
        }
    }
}

use crate::config::typestate::RequestExtScope;
use crate::http::Response;
use crate::request_ext::WithAgent;
use typestate::AgentScope;
use typestate::HttpCrateScope;
use typestate::RequestScope;

/// Config primarily for the [`Agent`], but also per-request.
///
/// Config objects are cheap to clone and should not incur any heap allocations.
///
/// # Agent level config
///
/// ## Example
///
/// ```
/// use ureq::Agent;
/// use std::time::Duration;
///
/// let config = Agent::config_builder()
///     .timeout_global(Some(Duration::from_secs(10)))
///     .https_only(true)
///     .build();
///
/// let agent = Agent::new_with_config(config);
/// ```
///
///
/// # Request level config
///
/// The config can also be change per-request. Since every request ultimately executes
/// using an [`Agent`] (also the root-level `ureq::get(...)` have an implicit agent),
/// a request level config clones the agent level config.
///
/// There are two ways of getting a request level config.
///
/// ## Request builder example
///
/// The first way is via [`RequestBuilder::config()`][crate::RequestBuilder::config].
///
/// ```
/// use ureq::Agent;
///
/// let agent: Agent = Agent::config_builder()
///     .https_only(false)
///     .build()
///     .into();
///
/// let response = agent.get("http://httpbin.org/get")
///     .config()
///     // override agent level setting for this request
///     .https_only(true)
///     .build()
///     .call();
/// ```
///
/// ## HTTP request example
///
/// The second way is via [`Agent::configure_request()`][crate::Agent::configure_request].
/// This is used when working with the http crate [`http::Request`] type directly.
///
/// ```
/// use ureq::{http, Agent};
///
/// let agent: Agent = Agent::config_builder()
///     .https_only(false)
///     .build()
///     .into();
///
/// let request = http::Request::get("http://httpbin.org/get")
///     .body(()).unwrap();
///
/// let request = agent.configure_request(request)
///     // override agent level setting for this request
///     .https_only(true)
///     .build();
///
/// let response = agent.run(request);
/// ```
///
/// Request-level changes to connection settings (TLS, IP family, TCP_NODELAY,
/// buffer sizes, or the configured User-Agent used for proxy CONNECT) bypass
/// the Agent's pool when incompatible with its configuration. Such connections
/// are not returned to the pool. Proxy settings are distinguished by the pool key.
/// TLS credentials, explicit root sets, and custom crypto providers are compared
/// by shared identity: cloning retains compatibility, independently constructing
/// them may disable pooling even when their contents match.
#[derive(Clone)]
pub struct Config {
    http_status_as_error: bool,
    https_only: bool,
    ip_family: IpFamily,
    #[cfg(feature = "_tls")]
    tls_config: TlsConfig,
    proxy: Option<Proxy>,
    no_delay: bool,
    max_redirects: u32,
    max_redirects_will_error: bool,
    redirect_auth_headers: RedirectAuthHeaders,
    save_redirect_history: bool,
    user_agent: AutoHeaderValue,
    accept: AutoHeaderValue,
    accept_encoding: AutoHeaderValue,
    timeouts: Timeouts,
    timeout_per_read: Option<Duration>,
    timeout_per_write: Option<Duration>,
    max_response_header_size: usize,
    input_buffer_size: usize,
    output_buffer_size: usize,
    max_idle_connections: usize,
    max_idle_connections_per_host: usize,
    max_idle_age: Duration,
    allow_non_standard_methods: bool,

    // Chain built for middleware.
    pub(crate) middleware: MiddlewareChain,
}

impl Config {
    /// Whether this configuration can use the Agent's connection pool.
    ///
    /// Keep this pattern exhaustive: every new field needs a pooling decision.
    /// Custom connectors must still respect the Agent's connection-sharing boundary.
    pub(crate) fn can_share_pool_with(&self, agent: &Self) -> bool {
        let Self {
            ip_family,
            #[cfg(feature = "_tls")]
            tls_config,
            no_delay,
            input_buffer_size,
            output_buffer_size,
            user_agent,
            // Already separated by the pool key.
            proxy: _,
            // Applied to each request or response, independently of the transport.
            http_status_as_error: _,
            https_only: _,
            max_redirects: _,
            max_redirects_will_error: _,
            redirect_auth_headers: _,
            save_redirect_history: _,
            accept: _,
            accept_encoding: _,
            timeouts: _,
            timeout_per_read: _,
            timeout_per_write: _,
            max_response_header_size: _,
            allow_non_standard_methods: _,
            middleware: _,
            // Pool capacity is Agent-only; idle age is checked during lookup.
            max_idle_connections: _,
            max_idle_connections_per_host: _,
            max_idle_age: _,
        } = self;

        #[cfg(feature = "_tls")]
        if !tls_config.can_share_pool_with(&agent.tls_config) {
            return false;
        }

        *ip_family == agent.ip_family
            && *no_delay == agent.no_delay
            && *input_buffer_size == agent.input_buffer_size
            && *output_buffer_size == agent.output_buffer_size
            // User-Agent also participates in proxy CONNECT establishment.
            && user_agent.as_str(DEFAULT_USER_AGENT)
                == agent.user_agent.as_str(DEFAULT_USER_AGENT)
    }

    /// A builder to make a bespoke configuration.
    ///
    /// The default values are already set.
    pub fn builder() -> ConfigBuilder<AgentScope> {
        ConfigBuilder(AgentScope(Config::default()))
    }

    /// Creates a new agent by cloning this config.
    ///
    /// Cloning the config does not incur heap allocations.
    pub fn new_agent(&self) -> Agent {
        self.clone().into()
    }

    pub(crate) fn connect_proxy_uri(&self) -> Option<&Uri> {
        let proxy = self.proxy.as_ref()?;

        if !proxy.protocol().is_connect() {
            return None;
        }

        Some(proxy.uri())
    }

    /// The proxy to forward this request to in absolute-form, instead of tunnelling.
    ///
    /// This is the single decision point for forwarding plain HTTP via an http(s) proxy,
    /// unless the proxy has `force_tunnel` set.
    pub(crate) fn forward_proxy(&self, uri: &Uri) -> Option<&Proxy> {
        let proxy = self.proxy.as_ref()?;

        let forward = proxy.protocol().is_connect()
            && !proxy.force_tunnel()
            && uri.scheme() == Some(&Scheme::HTTP)
            && !proxy.is_no_proxy(uri);

        forward.then_some(proxy)
    }

    pub(crate) fn max_redirects_do_error(&self) -> bool {
        self.max_redirects > 0 && self.max_redirects_will_error
    }

    pub(crate) fn clone_without_proxy(&self) -> Self {
        let mut c = self.clone();
        c.proxy = None;
        c
    }
}

impl Config {
    /// Whether to treat 4xx and 5xx HTTP status codes as
    /// [`Err(Error::StatusCode))`](crate::Error::StatusCode).
    ///
    /// Defaults to `true`.
    pub fn http_status_as_error(&self) -> bool {
        self.http_status_as_error
    }

    /// Whether to limit requests (including redirects) to https only
    ///
    /// Defaults to `false`.
    pub fn https_only(&self) -> bool {
        self.https_only
    }

    /// Configuration of IPv4/IPv6.
    ///
    /// This affects the resolver.
    ///
    /// Defaults to `IpFamily::Any`.
    pub fn ip_family(&self) -> IpFamily {
        self.ip_family
    }

    /// Config for TLS.
    ///
    /// This config is generic for all TLS connectors.
    /// Request configurations incompatible with the Agent bypass its connection pool.
    #[cfg(feature = "_tls")]
    pub fn tls_config(&self) -> &TlsConfig {
        &self.tls_config
    }

    /// Proxy configuration.
    ///
    /// Picked up from environment when using [`Config::default()`] or
    pub fn proxy(&self) -> Option<&Proxy> {
        self.proxy.as_ref()
    }

    /// Disable Nagle's algorithm
    ///
    /// Set TCP_NODELAY. It's up to the transport whether this flag is honored.
    ///
    /// Defaults to `true`.
    pub fn no_delay(&self) -> bool {
        self.no_delay
    }

    /// The max number of redirects to follow before giving up.
    ///
    /// Whe max redirects are reached, the behavior is controlled by the
    /// `max_redirects_will_error` setting. Set to `true` (which
    /// is the default) the result is a `TooManyRedirects` error. Set
    /// to `false`, the response is returned as is.
    ///
    /// If `max_redirects` is 0, no redirects are followed and the response
    /// is always returned (never a `TooManyRedirects` error).
    ///
    /// Defaults to 10
    pub fn max_redirects(&self) -> u32 {
        self.max_redirects
    }

    /// If we should error when max redirects are reached.
    ///
    /// This has no meaning if `max_redirects` is 0.
    ///
    /// Defaults to true
    pub fn max_redirects_will_error(&self) -> bool {
        self.max_redirects_will_error
    }

    /// How to handle `Authorization` headers when following redirects
    ///
    /// * `Never` (the default) means the authorization header is never attached to a redirected call.
    /// * `SameHost` will keep the header when the redirect is to the same host and under https.
    ///
    /// Defaults to `None`.
    pub fn redirect_auth_headers(&self) -> RedirectAuthHeaders {
        self.redirect_auth_headers
    }

    /// If we should record a history of every redirect location,
    /// including the request and final locations.
    ///
    /// Comes at the cost of allocating/retaining the `Uri` for
    /// every redirect loop.
    ///
    /// See [`ResponseExt::get_redirect_history()`][crate::ResponseExt::get_redirect_history].
    ///
    /// Defaults to `false`.
    pub fn save_redirect_history(&self) -> bool {
        self.save_redirect_history
    }

    /// Value to use for the `User-Agent` header.
    ///
    /// This can be overridden by setting a `user-agent` header on the request
    /// object. The one difference is that a connection to a HTTP proxy server
    /// will receive this value, not the request-level one.
    ///
    /// Setting a value of `""` on the request or agent level will also not send a header.
    ///
    /// Defaults to `Default`, which results in `ureq/<version>`
    pub fn user_agent(&self) -> &AutoHeaderValue {
        &self.user_agent
    }

    /// Value to use for the `Accept` header.
    ///
    /// This agent configured value can be overriden per request by setting the header.
    //
    /// Setting a value of `""` on the request or agent level will also not send a header.
    ///
    /// Defaults to `Default`, which results in `*/*`
    pub fn accept(&self) -> &AutoHeaderValue {
        &self.accept
    }

    /// Value to use for the `Accept-Encoding` header.
    ///
    /// Defaults to `Default`, which will add `gz` and `brotli` depending on
    /// the feature flags **gzip** and **brotli** respectively. If neither
    /// feature is enabled, the header is not added.
    ///
    /// This agent configured value can be overriden per request by setting the header.
    ///
    /// Setting a value of `""` on the request or agent level will also not send a header.
    ///
    /// This communicates capability to the server, however the triggering the
    /// automatic decompression behavior is not affected since that only looks
    /// at the `Content-Encoding` response header.
    pub fn accept_encoding(&self) -> &AutoHeaderValue {
        &self.accept_encoding
    }

    /// Max duration for each transport read
    ///
    /// See [`timeout_per_read`] for details.
    ///
    /// Defaults to `None`.
    ///
    /// [`timeout_per_read`]: ConfigBuilder::timeout_per_read
    pub fn timeout_per_read(&self) -> Option<Duration> {
        self.timeout_per_read
    }

    /// Max duration for each transport write
    ///
    /// See [`timeout_per_write`] for details.
    ///
    /// Defaults to `None`.
    ///
    /// [`timeout_per_write`]: ConfigBuilder::timeout_per_write
    pub fn timeout_per_write(&self) -> Option<Duration> {
        self.timeout_per_write
    }

    /// Total and phase timeout budgets. See [`Timeouts`] for how these limits combine.
    ///
    /// Per-operation limits are available via [`Self::timeout_per_read`] and
    /// [`Self::timeout_per_write`].
    pub fn timeouts(&self) -> Timeouts {
        self.timeouts
    }

    /// Max size of the HTTP response header.
    ///
    /// From the status, including all headers up until the body.
    ///
    /// Defaults to 64kb.
    pub fn max_response_header_size(&self) -> usize {
        self.max_response_header_size
    }

    /// Default size of the input buffer
    ///
    /// The default connectors use this setting.
    ///
    /// Defaults to 128kb.
    pub fn input_buffer_size(&self) -> usize {
        self.input_buffer_size
    }

    /// Default size of the output buffer.
    ///
    /// The default connectors use this setting.
    ///
    /// Defaults to 128kb.
    pub fn output_buffer_size(&self) -> usize {
        self.output_buffer_size
    }

    /// Max number of idle pooled connections overall.
    ///
    /// This setting has no effect when used per-request.
    ///
    /// Defaults to 10
    pub fn max_idle_connections(&self) -> usize {
        self.max_idle_connections
    }

    /// Max number of idle pooled connections per host/port combo.
    ///
    /// Forwarded HTTP connections count toward the limit for their proxy.
    ///
    /// This setting has no effect when used per-request.
    ///
    /// Defaults to 3
    pub fn max_idle_connections_per_host(&self) -> usize {
        self.max_idle_connections_per_host
    }

    /// Max duration to keep an idle connection in the pool
    ///
    /// This can also be configured per-request to be shorter than the pool.
    /// For example: if the pool is configured to 15 seconds and we have a
    /// connection with an age of 10 seconds, a request setting this config
    /// property to 3 seconds, would ignore the pooled connection (but still
    /// leave it in the pool).
    ///
    /// Defaults to 15 seconds
    pub fn max_idle_age(&self) -> Duration {
        self.max_idle_age
    }

    /// Whether to allow non-standard HTTP methods.
    ///
    /// By default the methods are limited by the HTTP version.
    ///
    /// Defaults to false
    pub fn allow_non_standard_methods(&self) -> bool {
        self.allow_non_standard_methods
    }
}

/// Builder of [`Config`]
pub struct ConfigBuilder<Scope: private::ConfigScope>(pub(crate) Scope);

impl<Scope: private::ConfigScope> ConfigBuilder<Scope> {
    fn config(&mut self) -> &mut Config {
        self.0.config()
    }

    /// Whether to treat 4xx and 5xx HTTP status codes as
    /// [`Err(Error::StatusCode))`](crate::Error::StatusCode).
    ///
    /// Defaults to `true`.
    pub fn http_status_as_error(mut self, v: bool) -> Self {
        self.config().http_status_as_error = v;
        self
    }

    /// Whether to limit requests (including redirects) to https only
    ///
    /// Defaults to `false`.
    pub fn https_only(mut self, v: bool) -> Self {
        self.config().https_only = v;
        self
    }

    /// Configuration of IPv4/IPv6.
    ///
    /// This affects the resolver.
    ///
    /// Defaults to `IpFamily::Any`.
    pub fn ip_family(mut self, v: IpFamily) -> Self {
        self.config().ip_family = v;
        self
    }

    /// Config for TLS.
    ///
    /// This config is generic for all TLS connectors.
    /// Request configurations incompatible with the Agent bypass its connection pool.
    #[cfg(feature = "_tls")]
    pub fn tls_config(mut self, v: TlsConfig) -> Self {
        self.config().tls_config = v;
        self
    }

    /// Proxy configuration.
    ///
    /// Picked up from environment when using [`Config::default()`] or
    /// [`Agent::new_with_defaults()`][crate::Agent::new_with_defaults].
    pub fn proxy(mut self, v: Option<Proxy>) -> Self {
        self.config().proxy = v;
        self
    }

    /// Disable Nagle's algorithm
    ///
    /// Set TCP_NODELAY. It's up to the transport whether this flag is honored.
    ///
    /// Defaults to `true`.
    pub fn no_delay(mut self, v: bool) -> Self {
        self.config().no_delay = v;
        self
    }

    /// The max number of redirects to follow before giving up.
    ///
    /// Whe max redirects are reached, the behavior is controlled by the
    /// `max_redirects_will_error` setting. Set to `true` (which
    /// is the default) the result is a `TooManyRedirects` error. Set
    /// to `false`, the response is returned as is.
    ///
    /// If `max_redirects` is 0, no redirects are followed and the response
    /// is always returned (never a `TooManyRedirects` error).
    ///
    /// Defaults to 10
    pub fn max_redirects(mut self, v: u32) -> Self {
        self.config().max_redirects = v;
        self
    }

    /// If we should error when max redirects are reached.
    ///
    /// This has no meaning if `max_redirects` is 0.
    ///
    /// Defaults to true
    pub fn max_redirects_will_error(mut self, v: bool) -> Self {
        self.config().max_redirects_will_error = v;
        self
    }

    /// How to handle `Authorization` headers when following redirects
    ///
    /// * `Never` (the default) means the authorization header is never attached to a redirected call.
    /// * `SameHost` will keep the header when the redirect is to the same host and under https.
    ///
    /// Defaults to `None`.
    pub fn redirect_auth_headers(mut self, v: RedirectAuthHeaders) -> Self {
        self.config().redirect_auth_headers = v;
        self
    }

    /// If we should record a history of every redirect location,
    /// including the request and final locations.
    ///
    /// Comes at the cost of allocating/retaining the `Uri` for
    /// every redirect loop.
    ///
    /// See [`ResponseExt::get_redirect_history()`][crate::ResponseExt::get_redirect_history].
    ///
    /// Defaults to `false`.
    pub fn save_redirect_history(mut self, v: bool) -> Self {
        self.config().save_redirect_history = v;
        self
    }

    /// Value to use for the `User-Agent` header.
    ///
    /// This can be overridden by setting a `user-agent` header on the request
    /// object. The one difference is that a connection to a HTTP proxy server
    /// will receive this value, not the request-level one.
    ///
    /// Setting a value of `""` on the request or agent level will also not send a header.
    ///
    /// Defaults to `Default`, which results in `ureq/<version>`
    pub fn user_agent(mut self, v: impl Into<AutoHeaderValue>) -> Self {
        self.config().user_agent = v.into();
        self
    }

    /// Value to use for the `Accept` header.
    ///
    /// This agent configured value can be overriden per request by setting the header.
    //
    /// Setting a value of `""` on the request or agent level will also not send a header.
    ///
    /// Defaults to `Default`, which results in `*/*`
    pub fn accept(mut self, v: impl Into<AutoHeaderValue>) -> Self {
        self.config().accept = v.into();
        self
    }

    /// Value to use for the `Accept-Encoding` header.
    ///
    /// Defaults to `Default`, which will add `gz` and `brotli` depending on
    /// the feature flags **gzip** and **brotli** respectively. If neither
    /// feature is enabled, the header is not added.
    ///
    /// This agent configured value can be overriden per request by setting the header.
    ///
    /// Setting a value of `""` on the request or agent level will also not send a header.
    ///
    /// This communicates capability to the server, however the triggering the
    /// automatic decompression behavior is not affected since that only looks
    /// at the `Content-Encoding` response header.
    pub fn accept_encoding(mut self, v: impl Into<AutoHeaderValue>) -> Self {
        self.config().accept_encoding = v.into();
        self
    }

    /// Max size of the HTTP response header.
    ///
    /// From the status, including all headers up until the body.
    ///
    /// Defaults to 64kb.
    pub fn max_response_header_size(mut self, v: usize) -> Self {
        self.config().max_response_header_size = v;
        self
    }

    /// Default size of the input buffer
    ///
    /// The default connectors use this setting.
    ///
    /// Defaults to 128kb.
    pub fn input_buffer_size(mut self, v: usize) -> Self {
        self.config().input_buffer_size = v;
        self
    }

    /// Default size of the output buffer.
    ///
    /// The default connectors use this setting.
    ///
    /// Defaults to 128kb.
    pub fn output_buffer_size(mut self, v: usize) -> Self {
        self.config().output_buffer_size = v;
        self
    }

    /// Max number of idle pooled connections overall.
    ///
    /// This setting has no effect when used per-request.
    ///
    /// Defaults to 10
    pub fn max_idle_connections(mut self, v: usize) -> Self {
        self.config().max_idle_connections = v;
        self
    }

    /// Max number of idle pooled connections per host/port combo.
    ///
    /// Forwarded HTTP connections count toward the limit for their proxy.
    ///
    /// This setting has no effect when used per-request.
    ///
    /// Defaults to 3
    pub fn max_idle_connections_per_host(mut self, v: usize) -> Self {
        self.config().max_idle_connections_per_host = v;
        self
    }

    /// Max duration to keep an idle connection in the pool
    ///
    /// This can also be configured per-request to be shorter than the pool.
    /// For example: if the pool is configured to 15 seconds and we have a
    /// connection with an age of 10 seconds, a request setting this config
    /// property to 3 seconds, would ignore the pooled connection (but still
    /// leave it in the pool).
    ///
    /// Defaults to 15 seconds
    pub fn max_idle_age(mut self, v: Duration) -> Self {
        self.config().max_idle_age = v;
        self
    }

    /// Whether to allow non-standard HTTP methods.
    ///
    /// By default the methods are limited by the HTTP version.
    ///
    /// Defaults to false
    pub fn allow_non_standard_methods(mut self, v: bool) -> Self {
        self.config().allow_non_standard_methods = v;
        self
    }

    /// Add middleware to use for each request in this agent.
    ///
    /// Defaults to no middleware.
    pub fn middleware(mut self, v: impl Middleware) -> Self {
        self.config().middleware.add(v);
        self
    }

    /// Max total duration for the entire operation.
    ///
    /// This is end-to-end, from DNS lookup to finishing reading the response body.
    /// The same budget applies across all phases and redirects. It is not restarted
    /// for each connection attempt, handshake, read, or write.
    ///
    /// The budget continues after the response is returned, while its body is read.
    /// Time between application reads counts toward this limit. Timeouts are checked
    /// when ureq performs network I/O; they do not interrupt application code or a
    /// user-provided request body reader.
    ///
    /// Defaults to `None`.
    pub fn timeout_global(mut self, v: Option<Duration>) -> Self {
        self.config().timeouts.global = v;
        self
    }

    /// Max total duration for a single HTTP exchange.
    ///
    /// This covers DNS lookup, connection setup, sending the request, and receiving
    /// the response headers and body. It is reset when ureq follows a redirect.
    /// The [`timeout_global`] budget continues across redirects.
    ///
    /// Defaults to `None`.
    ///
    /// [`timeout_global`]: ConfigBuilder::timeout_global
    pub fn timeout_per_call(mut self, v: Option<Duration>) -> Self {
        self.config().timeouts.per_call = v;
        self
    }

    /// Max duration for each transport read
    ///
    /// This covers headers, body, TLS handshakes, HTTP CONNECT responses, and
    /// SOCKS handshakes.
    /// The timeout restarts for each read. Phase, per-call and global timeouts
    /// still apply, including the total body timeout set by [`timeout_recv_body`].
    ///
    /// This applies to transport I/O, not time spent between application reads
    /// or reading buffered data. DNS and TCP connection establishment are not covered.
    ///
    /// Defaults to `None`.
    ///
    /// [`timeout_recv_body`]: ConfigBuilder::timeout_recv_body
    pub fn timeout_per_read(mut self, v: Option<Duration>) -> Self {
        self.config().timeout_per_read = v;
        self
    }

    /// Max duration for each transport write
    ///
    /// This covers headers, body, TLS handshakes, HTTP CONNECT requests, and
    /// SOCKS handshakes.
    /// The timeout restarts for each write. Phase, per-call and global timeouts
    /// still apply, including the total body timeout set by [`timeout_send_body`].
    ///
    /// Socket buffering and partial writes mean this is not a total duration
    /// for an application write. Reading from the request body, DNS, TCP
    /// connection establishment are not covered.
    ///
    /// Defaults to `None`.
    ///
    /// [`timeout_send_body`]: ConfigBuilder::timeout_send_body
    pub fn timeout_per_write(mut self, v: Option<Duration>) -> Self {
        self.config().timeout_per_write = v;
        self
    }

    /// Max total duration for resolving the target hostname locally.
    ///
    /// This phase is skipped when a proxy resolves the target hostname. Resolving
    /// the proxy's own hostname is part of [`timeout_connect`]. The global and
    /// per-call budgets also apply to both kinds of lookup.
    ///
    /// Because most platforms do not have an async syscall for looking up a host
    /// name, setting a timeout may cause ureq to spawn a thread for the lookup.
    /// The timeout ends the wait, not the lookup. The thread stays around until
    /// the system resolver gives up, which can be much later than the timeout.
    /// If the thread cannot be started, the call fails with [`Error::Io`].
    ///
    /// Defaults to `None`.
    ///
    /// [`timeout_connect`]: ConfigBuilder::timeout_connect
    /// [`Error::Io`]: crate::Error::Io
    pub fn timeout_resolve(mut self, v: Option<Duration>) -> Self {
        self.config().timeouts.resolve = v;
        self
    }

    /// Max total duration for establishing the connection.
    ///
    /// This starts after local target hostname resolution. One budget covers
    /// resolving a proxy's hostname, trying the resolved socket addresses,
    /// negotiating with any proxy, and completing any TLS handshakes. It is not
    /// restarted for each address, proxy step, or handshake read or write.
    ///
    /// The global and per-call budgets continue throughout connection setup.
    /// TLS handshakes are part of connecting, so they are not covered by
    /// [`timeout_send_request`].
    ///
    /// Defaults to `None`.
    ///
    /// [`timeout_send_request`]: ConfigBuilder::timeout_send_request
    pub fn timeout_connect(mut self, v: Option<Duration>) -> Self {
        self.config().timeouts.connect = v;
        self
    }

    /// Max total duration for sending the request headers, excluding the request body.
    ///
    /// This starts after the connection (including any TLS handshake) is
    /// established, see [`timeout_connect`]. The budget is not restarted for
    /// each write and stops applying once all request headers have been sent.
    ///
    /// Defaults to `None`.
    ///
    /// [`timeout_connect`]: ConfigBuilder::timeout_connect
    pub fn timeout_send_request(mut self, v: Option<Duration>) -> Self {
        self.config().timeouts.send_request = v;
        self
    }

    /// Max duration for awaiting a 100-continue response.
    ///
    /// Only used if there is a request body and we sent the `Expect: 100-continue`
    /// header to indicate we want the server to respond with 100.
    ///
    /// When this budget expires, ureq proceeds to send the request body. This
    /// expiry does not return [`Error::Timeout`]. Other applicable timeouts,
    /// including the global, per-call, and per-read limits, still return an error
    /// if they expire first.
    ///
    /// This defaults to 1 second.
    pub fn timeout_await_100(mut self, v: Option<Duration>) -> Self {
        self.config().timeouts.await_100 = v;
        self
    }

    /// Max total duration for sending a request body (if there is one).
    ///
    /// This starts after the request headers have been sent, or after the
    /// 100-continue wait when used. The budget is not restarted for each write.
    /// Time spent reading a user-provided request body counts toward this limit,
    /// but ureq cannot interrupt the body reader itself.
    ///
    /// Defaults to `None`.
    pub fn timeout_send_body(mut self, v: Option<Duration>) -> Self {
        self.config().timeouts.send_body = v;
        self
    }

    /// Max total duration for receiving the response headers, excluding the body.
    ///
    /// This starts after sending the request, including its body when present.
    /// It includes the wait for the first response byte and is not restarted
    /// when only part of the headers has been received.
    ///
    /// This stops applying once the response headers have been received.
    /// Reading the body is covered separately by [`timeout_recv_body`].
    ///
    /// Defaults to `None`.
    ///
    /// [`timeout_recv_body`]: ConfigBuilder::timeout_recv_body
    pub fn timeout_recv_response(mut self, v: Option<Duration>) -> Self {
        self.config().timeouts.recv_response = v;
        self
    }

    /// Max total duration for receiving the response body.
    ///
    /// This starts when the response headers have been received, see
    /// [`timeout_recv_response`]. The budget is not restarted for each read.
    ///
    /// The budget keeps running after the response is returned and between
    /// application reads. Further network I/O is limited by the remaining budget.
    ///
    /// Defaults to `None`.
    ///
    /// [`timeout_recv_response`]: ConfigBuilder::timeout_recv_response
    pub fn timeout_recv_body(mut self, v: Option<Duration>) -> Self {
        self.config().timeouts.recv_body = v;
        self
    }
}

/// Possible config values for headers.
///
/// * `None` no automatic header
/// * `Default` default behavior. I.e. for user-agent something like `ureq/3.1.2`
/// * `Provided` is a user provided header
#[derive(Debug, Clone, Default)]
pub enum AutoHeaderValue {
    /// No automatic header.
    None,

    /// Default behavior.
    ///
    /// I.e. for user-agent something like `ureq/3.1.2`.
    #[default]
    Default,

    /// User provided header value.
    Provided(Arc<String>),
}

impl AutoHeaderValue {
    pub(crate) fn as_str(&self, default: &'static str) -> Option<&str> {
        let x = match self {
            AutoHeaderValue::None => "",
            AutoHeaderValue::Default => default,
            AutoHeaderValue::Provided(v) => v.as_str(),
        };

        if x.is_empty() { None } else { Some(x) }
    }
}

impl<S: AsRef<str>> From<S> for AutoHeaderValue {
    fn from(value: S) -> Self {
        match value.as_ref() {
            "" => Self::None,
            _ => Self::Provided(Arc::new(value.as_ref().to_owned())),
        }
    }
}

impl ConfigBuilder<AgentScope> {
    /// Finalize the config
    pub fn build(self) -> Config {
        self.0.0
    }
}

impl<Any> ConfigBuilder<RequestScope<Any>> {
    /// Finalize the config
    pub fn build(self) -> RequestBuilder<Any> {
        self.0.0
    }
}

impl<S: AsSendBody> ConfigBuilder<HttpCrateScope<S>> {
    /// Finalize the config
    pub fn build(self) -> http::Request<S> {
        self.0.0
    }
}

impl<'a, S: AsSendBody> ConfigBuilder<RequestExtScope<'a, S>> {
    /// Finalize the config
    pub fn build(self) -> WithAgent<'a, S> {
        self.0.0
    }

    /// Run the request with the agent in the ConfigBuilder
    pub fn run(self) -> Result<Response<Body>, Error> {
        self.0.0.run()
    }
}

/// Request timeout configuration.
///
/// This can be configured both on Agent level as well as per request.
/// Agent settings provide defaults for each operation; request settings override them.
///
/// Global and per-call budgets apply throughout an operation. Each phase has its
/// own total budget, which stops applying when that phase finishes. A redirect
/// starts new per-call and phase budgets while preserving the global budget.
/// Network operations use the shortest applicable remaining budget.
///
/// Per-operation read and write limits are configured separately through
/// [`ConfigBuilder::timeout_per_read`] and [`ConfigBuilder::timeout_per_write`].
/// Those limits restart for each transport read or write; total budgets do not.
/// `None` disables only the corresponding limit. All limits default to `None`
/// except [`await_100`](Self::await_100), which defaults to one second and allows
/// the upload to proceed when that wait expires.
#[derive(Clone, Copy)]
pub struct Timeouts {
    /// Total operation budget, including redirects and the response body.
    /// See [`ConfigBuilder::timeout_global`].
    pub global: Option<Duration>,

    /// Total budget for one HTTP exchange, reset for each redirect.
    /// See [`ConfigBuilder::timeout_per_call`].
    pub per_call: Option<Duration>,

    /// Total local target hostname resolution budget.
    /// See [`ConfigBuilder::timeout_resolve`].
    pub resolve: Option<Duration>,

    /// Total connection setup budget, including proxy DNS, negotiation, and TLS.
    /// See [`ConfigBuilder::timeout_connect`].
    pub connect: Option<Duration>,

    /// Total request header sending budget.
    /// See [`ConfigBuilder::timeout_send_request`].
    pub send_request: Option<Duration>,

    /// Wait for a 100-continue response before proceeding with the upload.
    /// See [`ConfigBuilder::timeout_await_100`].
    pub await_100: Option<Duration>,

    /// Total request body sending budget.
    /// See [`ConfigBuilder::timeout_send_body`].
    pub send_body: Option<Duration>,

    /// Total response header receiving budget.
    /// See [`ConfigBuilder::timeout_recv_response`].
    pub recv_response: Option<Duration>,

    /// Total response body receiving budget, starting after complete response headers.
    /// See [`ConfigBuilder::timeout_recv_body`].
    pub recv_body: Option<Duration>,
}

#[derive(Debug, Clone)]
pub(crate) struct RequestLevelConfig(pub Config);

pub(crate) static DEFAULT_USER_AGENT: &str =
    concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

impl Default for Config {
    fn default() -> Self {
        Self {
            http_status_as_error: true,
            https_only: false,
            ip_family: IpFamily::Any,
            #[cfg(feature = "_tls")]
            tls_config: TlsConfig::default(),
            proxy: Proxy::try_from_env(),
            no_delay: true,
            max_redirects: 10,
            max_redirects_will_error: true,
            redirect_auth_headers: RedirectAuthHeaders::Never,
            save_redirect_history: false,
            user_agent: AutoHeaderValue::default(),
            accept: AutoHeaderValue::default(),
            accept_encoding: AutoHeaderValue::default(),
            timeouts: Timeouts::default(),
            timeout_per_read: None,
            timeout_per_write: None,
            max_response_header_size: 64 * 1024,
            input_buffer_size: 128 * 1024,
            output_buffer_size: 128 * 1024,
            max_idle_connections: 10,
            max_idle_connections_per_host: 3,
            max_idle_age: Duration::from_secs(15),
            allow_non_standard_methods: false,
            middleware: MiddlewareChain::default(),
        }
    }
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            global: None,
            per_call: None,
            resolve: None,
            connect: None,
            send_request: None,
            await_100: Some(Duration::from_secs(1)),
            send_body: None,
            recv_response: None,
            recv_body: None,
        }
    }
}

/// Configuration of IP family to use.
///
/// Used to limit the IP to either IPv4, IPv6 or any.
// TODO(martin): make this configurable
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpFamily {
    /// Both Ipv4 and Ipv6
    Any,
    /// Just Ipv4
    Ipv4Only,
    /// Just Ipv6
    ///
    /// IPv4-mapped addresses (`::ffff:a.b.c.d`) are not considered Ipv6,
    /// since the OS connects to them over Ipv4.
    Ipv6Only,
}

impl IpFamily {
    /// Like [`keep_wanted`](Self::keep_wanted), but alternates between IPv6 and IPv4.
    ///
    /// Starts with the family of the first wanted address. The order within each family
    /// is preserved.
    ///
    /// Addresses are tried in order, with less time for each. Without this, a host with
    /// several IPv6 addresses on a network without IPv6 uses up most of the connect timeout
    /// before the first IPv4 address is tried (#1266). See also RFC 8305, section 4.
    pub(crate) fn alternate_wanted<'a>(
        &'a self,
        addrs: &'a [SocketAddr],
    ) -> impl Iterator<Item = SocketAddr> + 'a {
        let is_ipv6 = |addr: &SocketAddr| IpFamily::Ipv6Only.is_wanted(addr);
        let wanted = || self.keep_wanted(addrs.iter().copied());
        let first_is_ipv6 = wanted().next().is_some_and(|a| is_ipv6(&a));

        // Two passes over the same slice, to not allocate.
        let mut first = wanted().filter(move |a| is_ipv6(a) == first_is_ipv6);
        let mut second = wanted().filter(move |a| is_ipv6(a) != first_is_ipv6);

        let mut use_first = false;
        iter::from_fn(move || {
            use_first = !use_first;
            if use_first {
                first.next().or_else(|| second.next())
            } else {
                second.next().or_else(|| first.next())
            }
        })
    }

    /// Filter the socket addresses to the family of IP.
    pub fn keep_wanted<'a>(
        &'a self,
        iter: impl Iterator<Item = SocketAddr> + 'a,
    ) -> impl Iterator<Item = SocketAddr> + 'a {
        iter.filter(move |a| self.is_wanted(a))
    }

    fn is_wanted(&self, addr: &SocketAddr) -> bool {
        match self {
            IpFamily::Any => true,
            IpFamily::Ipv4Only => addr.is_ipv4(),
            // An IPv4-mapped address (::ffff:a.b.c.d) is a SocketAddr::V6,
            // but the OS connects to it over IPv4.
            IpFamily::Ipv6Only => match addr {
                SocketAddr::V4(_) => false,
                SocketAddr::V6(a) => a.ip().to_ipv4_mapped().is_none(),
            },
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut dbg = f.debug_struct("Config");

        dbg.field("http_status_as_error", &self.http_status_as_error)
            .field("https_only", &self.https_only)
            .field("ip_family", &self.ip_family)
            .field("proxy", &self.proxy)
            .field("no_delay", &self.no_delay)
            .field("max_redirects", &self.max_redirects)
            .field("redirect_auth_headers", &self.redirect_auth_headers)
            .field("save_redirect_history", &self.save_redirect_history)
            .field("user_agent", &self.user_agent)
            .field("timeouts", &self.timeouts)
            .field("timeout_per_read", &self.timeout_per_read)
            .field("timeout_per_write", &self.timeout_per_write)
            .field("max_response_header_size", &self.max_response_header_size)
            .field("input_buffer_size", &self.input_buffer_size)
            .field("output_buffer_size", &self.output_buffer_size)
            .field("max_idle_connections", &self.max_idle_connections)
            .field(
                "max_idle_connections_per_host",
                &self.max_idle_connections_per_host,
            )
            .field("max_idle_age", &self.max_idle_age)
            .field("middleware", &self.middleware);

        #[cfg(feature = "_tls")]
        {
            dbg.field("tls_config", &self.tls_config);
        }

        dbg.finish()
    }
}

impl fmt::Debug for Timeouts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Timeouts")
            .field("global", &self.global)
            .field("per_call", &self.per_call)
            .field("resolve", &self.resolve)
            .field("connect", &self.connect)
            .field("send_request", &self.send_request)
            .field("await_100", &self.await_100)
            .field("send_body", &self.send_body)
            .field("recv_response", &self.recv_response)
            .field("recv_body", &self.recv_body)
            .finish()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use assert_no_alloc::*;

    #[test]
    fn default_config_clone_does_not_allocate() {
        let c = Config::default();
        assert_no_alloc(|| c.clone());
    }

    #[test]
    fn ip_family_keep_wanted() {
        let addrs: Vec<SocketAddr> = ["127.0.0.1:80", "[::1]:80", "[::ffff:127.0.0.1]:80"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        let keep = |f: IpFamily| f.keep_wanted(addrs.iter().copied()).collect::<Vec<_>>();

        assert_eq!(keep(IpFamily::Any), addrs);
        assert_eq!(keep(IpFamily::Ipv4Only), [addrs[0]]);
        // The IPv4-mapped address is reached over IPv4, so it is not wanted.
        assert_eq!(keep(IpFamily::Ipv6Only), [addrs[1]]);
    }

    #[test]
    fn ip_family_alternate_wanted() {
        for (resolved, expected) in [
            // IPv6 first
            (
                &["[::1]:1", "[::2]:1", "[::3]:1", "1.0.0.1:1", "1.0.0.2:1"][..],
                &["[::1]:1", "1.0.0.1:1", "[::2]:1", "1.0.0.2:1", "[::3]:1"][..],
            ),
            // IPv4 first
            (
                &["1.0.0.1:1", "1.0.0.2:1", "1.0.0.3:1", "[::1]:1"],
                &["1.0.0.1:1", "[::1]:1", "1.0.0.2:1", "1.0.0.3:1"],
            ),
            // A single family
            (&["[::2]:1", "[::1]:1"], &["[::2]:1", "[::1]:1"]),
            // An IPv4-mapped address is reached over IPv4
            (
                &["[::ffff:1.0.0.1]:1", "1.0.0.2:1", "[::1]:1"],
                &["[::ffff:1.0.0.1]:1", "[::1]:1", "1.0.0.2:1"],
            ),
            (&[], &[]),
        ] {
            let addrs: Vec<SocketAddr> = resolved.iter().map(|a| a.parse().unwrap()).collect();
            let alternated: Vec<_> = IpFamily::Any
                .alternate_wanted(&addrs)
                .map(|a| a.to_string())
                .collect();

            assert_eq!(alternated, expected);

            // Unwanted addresses are left out
            for family in [IpFamily::Ipv4Only, IpFamily::Ipv6Only] {
                let kept = family.keep_wanted(addrs.iter().copied());
                assert!(family.alternate_wanted(&addrs).eq(kept));
            }

            assert_no_alloc(|| IpFamily::Any.alternate_wanted(&addrs).count());
        }
    }
}
