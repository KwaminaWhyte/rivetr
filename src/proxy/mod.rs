// Reverse proxy module - Phase 1.8 implementation
//
// This module implements an HTTP reverse proxy that routes requests
// to containers based on the Host header.

pub mod acme;
pub mod analytics;
pub mod balancer;
pub mod certs;
mod handler;
mod health_checker;
#[cfg(test)]
mod http2_tests;
pub mod inflight;
mod service;
pub mod tls;

use arc_swap::ArcSwap;
use dashmap::DashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::net::TcpListener;
use tracing::{error, info};

pub use acme::{AcmeChallenges, AcmeClient, AcmeConfig, CertificateResult};
pub use balancer::{LbPolicy, Selection, UpstreamPool, STICKY_COOKIE};
pub use certs::CertStore;
pub use handler::ProxyHandler;
pub use health_checker::{HealthChecker, HealthCheckerConfig};
pub use service::ProxyService;
pub use tls::TlsConfig;

pub use crate::db::RedirectRule;

/// The address of the client that connected to the proxy. The handler attaches
/// it to each request so the forwarding code can report it to the backend in
/// `X-Forwarded-For`; the request itself carries no peer address.
#[derive(Debug, Clone, Copy)]
pub struct ClientAddr(pub SocketAddr);

/// HTTP Basic Auth configuration for a backend
#[derive(Debug, Clone, Default)]
pub struct BasicAuthConfig {
    /// Whether basic auth is enabled
    pub enabled: bool,
    /// Username for basic auth
    pub username: Option<String>,
    /// Password hash (Argon2) for basic auth
    pub password_hash: Option<String>,
}

impl BasicAuthConfig {
    /// Create a new enabled basic auth config
    pub fn new(username: String, password_hash: String) -> Self {
        Self {
            enabled: true,
            username: Some(username),
            password_hash: Some(password_hash),
        }
    }

    /// Create a disabled basic auth config
    pub fn disabled() -> Self {
        Self::default()
    }
}

/// Backend target for proxied requests
#[derive(Debug, Clone)]
pub struct Backend {
    /// Container ID for reference
    pub container_id: String,
    /// Host address (usually 127.0.0.1 or container IP)
    pub host: String,
    /// Port the container is listening on
    pub port: u16,
    /// Whether the backend is healthy
    pub healthy: bool,
    /// Health check endpoint path (from app config)
    pub healthcheck_path: Option<String>,
    /// Consecutive failure count for health checks
    pub failure_count: u32,
    /// HTTP Basic Auth configuration
    pub basic_auth: BasicAuthConfig,
    /// URL redirect rules (evaluated in sort_order before forwarding)
    pub redirect_rules: Vec<RedirectRule>,
    /// URL prefix to strip from incoming requests before forwarding (e.g. "/api")
    pub strip_prefix: Option<String>,
    /// If set, this backend is a www-redirect proxy: return 301 to this host instead of proxying
    pub www_redirect_target: Option<String>,
    /// Whether requests to this backend are written to the proxy access log
    pub access_logging: bool,
    /// Add `X-Robots-Tag: noindex, nofollow` to responses (search indexing off)
    pub noindex: bool,
    /// Use 301 for the www redirect; 302 when false
    pub permanent_redirect: bool,
}

impl Backend {
    pub fn new(container_id: String, host: String, port: u16) -> Self {
        Self {
            container_id,
            host,
            port,
            healthy: true,
            healthcheck_path: None,
            failure_count: 0,
            basic_auth: BasicAuthConfig::disabled(),
            redirect_rules: Vec::new(),
            strip_prefix: None,
            www_redirect_target: None,
            access_logging: true,
            noindex: false,
            permanent_redirect: true,
        }
    }

    /// Apply per-domain settings: search indexing, redirect status and, when the
    /// domain targets another container port, that port's host binding from
    /// `port_map` (`(container_port, host_port)` pairs). An internal port that is not
    /// published keeps the default port.
    pub fn apply_domain_options(
        &mut self,
        options: &crate::db::DomainProxyOptions,
        port_map: &[(u16, u16)],
    ) {
        self.noindex = options.noindex;
        self.permanent_redirect = options.permanent_redirect;
        // a domain set to redirect to the primary reuses the www-redirect path
        // (same path and query on the target host, 301 or 302 per domain)
        if let Some(ref target) = options.redirect_to {
            self.www_redirect_target = Some(target.clone());
        }
        if let Some(internal) = options.internal_port {
            if let Some((_, host)) = port_map.iter().find(|(c, _)| *c == internal) {
                self.port = *host;
            }
        }
    }

    /// Set whether requests to this backend are access-logged
    pub fn with_access_logging(mut self, enabled: bool) -> Self {
        self.access_logging = enabled;
        self
    }

    /// Create a new backend with a health check path
    pub fn with_healthcheck(mut self, path: Option<String>) -> Self {
        self.healthcheck_path = path;
        self
    }

    /// Create a new backend with basic auth enabled
    pub fn with_basic_auth(mut self, username: String, password_hash: String) -> Self {
        self.basic_auth = BasicAuthConfig::new(username, password_hash);
        self
    }

    /// Set basic auth config
    pub fn set_basic_auth(&mut self, config: BasicAuthConfig) {
        self.basic_auth = config;
    }

    /// Set redirect rules for this backend
    pub fn with_redirect_rules(mut self, rules: Vec<RedirectRule>) -> Self {
        self.redirect_rules = rules;
        self
    }

    /// Set redirect rules (mutable reference version)
    pub fn set_redirect_rules(&mut self, rules: Vec<RedirectRule>) {
        self.redirect_rules = rules;
    }

    /// Set the URL prefix to strip from incoming requests before forwarding
    pub fn with_strip_prefix(mut self, prefix: Option<String>) -> Self {
        self.strip_prefix = prefix;
        self
    }

    /// Get the backend address as a URI authority
    pub fn addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Get the health check URL
    pub fn health_url(&self) -> String {
        let path = self.healthcheck_path.as_deref().unwrap_or("/");
        format!("http://{}:{}{}", self.host, self.port, path)
    }
}

/// Round-robin backend pool for load balancing across multiple container replicas
#[derive(Debug, Clone)]
pub struct RoundRobinBackend {
    /// List of "host:port" addresses for the backend pool
    pub backends: Vec<String>,
    /// Atomic counter for round-robin selection
    pub current: Arc<AtomicUsize>,
}

impl RoundRobinBackend {
    pub fn new(backends: Vec<String>) -> Self {
        Self {
            backends,
            current: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Get the next backend address using round-robin selection
    pub fn next(&self) -> Option<&str> {
        if self.backends.is_empty() {
            return None;
        }
        let idx = self.current.fetch_add(1, Ordering::Relaxed) % self.backends.len();
        Some(&self.backends[idx])
    }
}

/// Thread-safe route table for mapping domains to backends
#[derive(Debug, Default)]
pub struct RouteTable {
    routes: DashMap<String, Backend>,
    /// Multi-backend routes for round-robin load balancing
    multi_routes: DashMap<String, RoundRobinBackend>,
    /// Multi-server upstream pools (policy, passive health, sticky sessions)
    pools: DashMap<String, Arc<UpstreamPool>>,
}

/// A backend chosen for one request, plus the sticky cookie to set, if any.
#[derive(Debug, Clone)]
pub struct RoutedBackend {
    pub backend: Backend,
    /// Upstream address to pin the client to with the sticky cookie.
    pub sticky_addr: Option<String>,
}

impl RouteTable {
    pub fn new() -> Self {
        Self {
            routes: DashMap::new(),
            multi_routes: DashMap::new(),
            pools: DashMap::new(),
        }
    }

    /// Add or update a route for a domain
    pub fn add_route(&self, domain: String, backend: Backend) {
        info!(domain = %domain, backend = ?backend.addr(), "Adding proxy route");
        // Remove any multi-backend route for this domain (single takes precedence)
        self.multi_routes.remove(&domain);
        self.pools.remove(&domain);
        self.routes.insert(domain, backend);
    }

    /// Add multiple backends for a domain with round-robin load balancing.
    /// If only one backend is provided, falls back to single-backend route.
    pub fn add_backends(&self, domain: String, backends: Vec<String>, primary_backend: Backend) {
        self.pools.remove(&domain);
        if backends.len() <= 1 {
            // Single backend: use normal route
            self.routes.insert(domain, primary_backend);
        } else {
            info!(domain = %domain, count = backends.len(), "Adding round-robin backends for proxy route");
            // Store the primary backend in routes as the canonical backend (for health checks, etc.)
            self.routes.insert(domain.clone(), primary_backend);
            // Store round-robin pool
            self.multi_routes
                .insert(domain, RoundRobinBackend::new(backends));
        }
    }

    /// Remove a route for a domain
    pub fn remove_route(&self, domain: &str) {
        info!(domain = %domain, "Removing proxy route");
        self.routes.remove(domain);
        self.multi_routes.remove(domain);
        self.pools.remove(domain);
    }

    /// Route a domain to a multi-server upstream pool. `primary` carries the
    /// per-domain settings (auth, redirects, health path) shared by every upstream.
    pub fn add_pool(&self, domain: String, pool: Arc<UpstreamPool>, primary: Backend) {
        info!(domain = %domain, upstreams = pool.len(), policy = ?pool.policy(), sticky = pool.sticky(), "Adding upstream pool for proxy route");
        self.multi_routes.remove(&domain);
        self.routes.insert(domain.clone(), primary);
        self.pools.insert(domain, pool);
    }

    /// The upstream pool of a domain, if it has one.
    pub fn pool(&self, domain: &str) -> Option<Arc<UpstreamPool>> {
        self.pools.get(domain).map(|p| p.clone())
    }

    /// Passive health: take `addr` out of the domain's pool for a cool-down after a
    /// connection error. No-op for domains without a pool.
    pub fn mark_upstream_failed(&self, domain: &str, addr: &str) {
        let host = domain.split(':').next().unwrap_or(domain);
        for d in [domain, host] {
            if let Some(pool) = self.pools.get(d) {
                pool.mark_down(addr);
                return;
            }
        }
    }

    /// Pick the backend for a request. For pooled domains this applies the pool's
    /// policy, passive health and the sticky cookie value (`sticky_cookie`).
    pub fn select_backend(
        &self,
        domain: &str,
        sticky_cookie: Option<&str>,
    ) -> Option<RoutedBackend> {
        let lookup = |d: &str| -> Option<RoutedBackend> {
            if let Some(pool) = self.pools.get(d) {
                let primary = self.routes.get(d)?.clone();
                let primary_addr = primary.addr();
                let primary_healthy = primary.healthy;
                let picked = pool.select(
                    sticky_cookie,
                    |addr| primary_healthy || addr != primary_addr,
                    inflight::in_flight,
                );
                return Some(match picked {
                    Some(sel) => {
                        let mut backend = primary;
                        if let Some((host, port)) = sel.addr.rsplit_once(':') {
                            backend.host = host.to_string();
                            backend.port = port.parse().unwrap_or(backend.port);
                        }
                        backend.healthy = true;
                        RoutedBackend {
                            backend,
                            sticky_addr: sel.set_cookie.then_some(sel.addr),
                        }
                    }
                    // Every upstream is down: report the domain unhealthy (503).
                    None => {
                        let mut backend = primary;
                        backend.healthy = false;
                        RoutedBackend {
                            backend,
                            sticky_addr: None,
                        }
                    }
                });
            }
            self.get_backend_unpooled(d).map(|backend| RoutedBackend {
                backend,
                sticky_addr: None,
            })
        };
        if let Some(found) = lookup(domain) {
            return Some(found);
        }
        let host = domain.split(':').next()?;
        if host != domain {
            return lookup(host);
        }
        None
    }

    /// Get the backend for a domain, using the upstream pool or round-robin when
    /// several backends are registered
    pub fn get_backend(&self, domain: &str) -> Option<Backend> {
        self.select_backend(domain, None).map(|r| r.backend)
    }

    /// Backend lookup for domains without an upstream pool (single or round-robin).
    fn get_backend_unpooled(&self, domain: &str) -> Option<Backend> {
        // Check if there is a round-robin multi-backend route
        let lookup_domain = |d: &str| -> Option<Backend> {
            if let Some(rr) = self.multi_routes.get(d) {
                // Round-robin: pick next address and construct a temporary Backend
                if let Some(addr) = rr.next() {
                    let mut parts = addr.splitn(2, ':');
                    let host = parts.next().unwrap_or("127.0.0.1").to_string();
                    let port: u16 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(80);
                    // Use primary backend metadata (healthcheck, auth) from routes
                    if let Some(primary) = self.routes.get(d) {
                        let mut replica_backend =
                            Backend::new(primary.container_id.clone(), host, port);
                        replica_backend.healthy = primary.healthy;
                        replica_backend.healthcheck_path = primary.healthcheck_path.clone();
                        replica_backend.basic_auth = primary.basic_auth.clone();
                        replica_backend.redirect_rules = primary.redirect_rules.clone();
                        replica_backend.strip_prefix = primary.strip_prefix.clone();
                        replica_backend.access_logging = primary.access_logging;
                        return Some(replica_backend);
                    }
                }
            }
            // Fall back to single-backend route
            self.routes.get(d).map(|b| b.clone())
        };

        // Try exact match first
        if let Some(backend) = lookup_domain(domain) {
            return Some(backend);
        }

        // Try stripping port from domain (e.g., "example.com:8080" -> "example.com")
        if let Some(host) = domain.split(':').next() {
            if let Some(backend) = lookup_domain(host) {
                return Some(backend);
            }
        }

        None
    }

    /// Mark a backend as healthy or unhealthy
    pub fn set_health(&self, domain: &str, healthy: bool) {
        if let Some(mut backend) = self.routes.get_mut(domain) {
            backend.healthy = healthy;
        }
    }

    /// Update health status based on check result
    /// Returns true if health status changed
    pub fn update_health(&self, domain: &str, check_passed: bool, failure_threshold: u32) -> bool {
        if let Some(mut backend) = self.routes.get_mut(domain) {
            let was_healthy = backend.healthy;

            if check_passed {
                // Reset failure count on success
                backend.failure_count = 0;
                backend.healthy = true;
            } else {
                // Increment failure count
                backend.failure_count += 1;
                if backend.failure_count >= failure_threshold {
                    backend.healthy = false;
                }
            }

            return was_healthy != backend.healthy;
        }
        false
    }

    /// Get all registered domains
    pub fn domains(&self) -> Vec<String> {
        self.routes.iter().map(|r| r.key().clone()).collect()
    }

    /// Get all backends with their domains for health checking
    pub fn all_backends(&self) -> Vec<(String, Backend)> {
        self.routes
            .iter()
            .map(|r| (r.key().clone(), r.value().clone()))
            .collect()
    }

    /// Check if a domain is registered
    pub fn has_domain(&self, domain: &str) -> bool {
        self.routes.contains_key(domain)
    }

    /// Update redirect rules for a specific domain in-place.
    /// Returns true if the domain was found and updated.
    pub fn update_redirect_rules(&self, domain: &str, rules: Vec<RedirectRule>) -> bool {
        if let Some(mut backend) = self.routes.get_mut(domain) {
            backend.redirect_rules = rules;
            true
        } else {
            false
        }
    }
}

/// Proxy server that listens for incoming HTTP connections
pub struct ProxyServer {
    routes: Arc<ArcSwap<RouteTable>>,
    bind_addr: SocketAddr,
    /// Optional database pool for proxy access logging
    db: Option<sqlx::SqlitePool>,
    /// Certificates served on HTTPS; HTTP is redirected only for hosts it covers.
    cert_store: Option<Arc<CertStore>>,
}

impl ProxyServer {
    pub fn new(bind_addr: SocketAddr) -> Self {
        Self {
            routes: Arc::new(ArcSwap::new(Arc::new(RouteTable::new()))),
            bind_addr,
            db: None,
            cert_store: None,
        }
    }

    /// Enable proxy access logging by providing a database pool
    pub fn with_db(mut self, db: sqlx::SqlitePool) -> Self {
        self.db = Some(db);
        self
    }

    /// Only redirect HTTP to HTTPS for hosts this store has a certificate for.
    pub fn with_cert_store(mut self, store: Arc<CertStore>) -> Self {
        self.cert_store = Some(store);
        self
    }

    /// Get a reference to the route table for updates
    pub fn routes(&self) -> Arc<ArcSwap<RouteTable>> {
        self.routes.clone()
    }

    /// Start the proxy server (HTTP), with optional HTTPS redirect.
    /// `redirect_enabled` turns the redirect on; with a cert store it applies only to
    /// hosts that have a certificate.
    /// `listener` is an already-bound TcpListener; if None a fresh bind is performed.
    pub async fn run_with_options(
        self,
        listener: Option<TcpListener>,
        acme_challenges: Option<AcmeChallenges>,
        redirect_enabled: Option<Arc<std::sync::atomic::AtomicBool>>,
        https_port: u16,
    ) -> anyhow::Result<()> {
        let listener = match listener {
            Some(l) => l,
            None => TcpListener::bind(self.bind_addr).await?,
        };
        info!("Proxy server listening on http://{}", self.bind_addr);

        let mut handler = ProxyHandler::new(self.routes.clone());
        if let Some(db) = self.db {
            handler = handler.with_db(db);
        }
        if let Some(challenges) = acme_challenges {
            handler = handler.with_acme(challenges);
        }
        if let Some(flag) = redirect_enabled {
            handler = handler.with_https_redirect(https_port, flag);
        }
        if let Some(store) = self.cert_store {
            handler = handler.with_cert_store(store);
        }

        loop {
            match listener.accept().await {
                Ok((stream, remote_addr)) => {
                    let handler = handler.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handler.handle_connection(stream, remote_addr).await {
                            error!(error = %e, "Error handling proxy connection");
                        }
                    });
                }
                Err(e) => {
                    error!(error = %e, "Error accepting connection");
                }
            }
        }
    }

    /// Start the proxy server (HTTP)
    pub async fn run(self) -> anyhow::Result<()> {
        self.run_with_options(None, None, None, 443).await
    }
}

/// HTTPS proxy server that listens for TLS connections
pub struct HttpsProxyServer {
    routes: Arc<ArcSwap<RouteTable>>,
    bind_addr: SocketAddr,
    /// Certificates, resolved per connection from the SNI name.
    cert_store: Arc<CertStore>,
    /// Optional database pool for proxy access logging
    db: Option<sqlx::SqlitePool>,
}

impl HttpsProxyServer {
    pub fn new(
        bind_addr: SocketAddr,
        routes: Arc<ArcSwap<RouteTable>>,
        cert_store: Arc<CertStore>,
    ) -> Self {
        Self {
            routes,
            bind_addr,
            cert_store,
            db: None,
        }
    }

    /// Enable proxy access logging by providing a database pool
    pub fn with_db(mut self, db: sqlx::SqlitePool) -> Self {
        self.db = Some(db);
        self
    }

    /// Start the HTTPS proxy server.
    /// `listener` is an already-bound TcpListener; if None a fresh bind is performed.
    pub async fn run(self, listener: Option<TcpListener>) -> anyhow::Result<()> {
        let listener = match listener {
            Some(l) => l,
            None => TcpListener::bind(self.bind_addr).await?,
        };
        info!("Proxy server listening on https://{}", self.bind_addr);

        let mut handler = ProxyHandler::new(self.routes.clone()).with_tls();
        if let Some(db) = self.db {
            handler = handler.with_db(db);
        }
        // The resolver reads the store on every handshake, so new and renewed
        // certificates apply to the next connection without a restart.
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(self.cert_store.server_config()?));

        loop {
            match listener.accept().await {
                Ok((stream, remote_addr)) => {
                    let handler = handler.clone();
                    let acceptor = acceptor.clone();

                    tokio::spawn(async move {
                        // Perform TLS handshake
                        match acceptor.accept(stream).await {
                            Ok(tls_stream) => {
                                if let Err(e) =
                                    handler.handle_tls_connection(tls_stream, remote_addr).await
                                {
                                    error!(error = %e, "Error handling HTTPS proxy connection");
                                }
                            }
                            Err(e) => {
                                tracing::debug!(error = %e, remote = %remote_addr, "TLS handshake failed");
                            }
                        }
                    });
                }
                Err(e) => {
                    error!(error = %e, "Error accepting HTTPS connection");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_route_table_add_get() {
        let table = RouteTable::new();
        let backend = Backend::new("container-123".into(), "127.0.0.1".into(), 3000);

        table.add_route("example.com".into(), backend);

        let result = table.get_backend("example.com");
        assert!(result.is_some());
        let backend = result.unwrap();
        assert_eq!(backend.port, 3000);
    }

    #[test]
    fn test_route_table_strip_port() {
        let table = RouteTable::new();
        let backend = Backend::new("container-123".into(), "127.0.0.1".into(), 3000);

        table.add_route("example.com".into(), backend);

        // Should match even with port in the query
        let result = table.get_backend("example.com:8080");
        assert!(result.is_some());
    }

    #[test]
    fn test_route_table_remove() {
        let table = RouteTable::new();
        let backend = Backend::new("container-123".into(), "127.0.0.1".into(), 3000);

        table.add_route("example.com".into(), backend);
        table.remove_route("example.com");

        assert!(table.get_backend("example.com").is_none());
    }

    #[test]
    fn test_backend_health_url_default() {
        let backend = Backend::new("container-123".into(), "127.0.0.1".into(), 3000);
        assert_eq!(backend.health_url(), "http://127.0.0.1:3000/");
    }

    #[test]
    fn test_backend_health_url_with_path() {
        let backend = Backend::new("container-123".into(), "127.0.0.1".into(), 3000)
            .with_healthcheck(Some("/health".to_string()));
        assert_eq!(backend.health_url(), "http://127.0.0.1:3000/health");
    }

    #[test]
    fn test_route_table_update_health_threshold() {
        let table = RouteTable::new();
        let backend = Backend::new("container-123".into(), "127.0.0.1".into(), 3000);
        table.add_route("example.com".into(), backend);

        // Initial state: healthy
        let b = table.get_backend("example.com").unwrap();
        assert!(b.healthy);
        assert_eq!(b.failure_count, 0);

        // First failure: still healthy (threshold is 3)
        let changed = table.update_health("example.com", false, 3);
        assert!(!changed);
        let b = table.get_backend("example.com").unwrap();
        assert!(b.healthy);
        assert_eq!(b.failure_count, 1);

        // Second failure: still healthy
        let changed = table.update_health("example.com", false, 3);
        assert!(!changed);
        let b = table.get_backend("example.com").unwrap();
        assert!(b.healthy);
        assert_eq!(b.failure_count, 2);

        // Third failure: now unhealthy
        let changed = table.update_health("example.com", false, 3);
        assert!(changed);
        let b = table.get_backend("example.com").unwrap();
        assert!(!b.healthy);
        assert_eq!(b.failure_count, 3);
    }

    #[test]
    fn test_route_table_health_recovery() {
        let table = RouteTable::new();
        let backend = Backend::new("container-123".into(), "127.0.0.1".into(), 3000);
        table.add_route("example.com".into(), backend);

        // Make it unhealthy first
        table.update_health("example.com", false, 1);
        let b = table.get_backend("example.com").unwrap();
        assert!(!b.healthy);

        // Recovery: single success makes it healthy again
        let changed = table.update_health("example.com", true, 1);
        assert!(changed);
        let b = table.get_backend("example.com").unwrap();
        assert!(b.healthy);
        assert_eq!(b.failure_count, 0);
    }

    #[test]
    fn test_route_table_all_backends() {
        let table = RouteTable::new();

        let backend1 = Backend::new("container-1".into(), "127.0.0.1".into(), 3000);
        let backend2 = Backend::new("container-2".into(), "127.0.0.1".into(), 3001);

        table.add_route("app1.example.com".into(), backend1);
        table.add_route("app2.example.com".into(), backend2);

        let backends = table.all_backends();
        assert_eq!(backends.len(), 2);
    }

    #[test]
    fn test_round_robin_backend_cycles() {
        let rr = RoundRobinBackend::new(vec![
            "127.0.0.1:3000".into(),
            "127.0.0.1:3001".into(),
            "127.0.0.1:3002".into(),
        ]);

        assert_eq!(rr.next(), Some("127.0.0.1:3000"));
        assert_eq!(rr.next(), Some("127.0.0.1:3001"));
        assert_eq!(rr.next(), Some("127.0.0.1:3002"));
        // wraps back to start
        assert_eq!(rr.next(), Some("127.0.0.1:3000"));
    }

    #[test]
    fn test_round_robin_backend_empty() {
        let rr = RoundRobinBackend::new(vec![]);
        assert_eq!(rr.next(), None);
    }

    #[test]
    fn test_route_table_add_backends_round_robin() {
        let table = RouteTable::new();
        let primary = Backend::new("container-1".into(), "127.0.0.1".into(), 3000)
            .with_healthcheck(Some("/health".into()));
        let backends = vec![
            "127.0.0.1:3000".into(),
            "127.0.0.1:3001".into(),
            "127.0.0.1:3002".into(),
        ];

        table.add_backends("app.example.com".into(), backends, primary);

        // Each successive call should cycle through the three replicas
        let ports: Vec<u16> = (0..6)
            .map(|_| table.get_backend("app.example.com").unwrap().port)
            .collect();

        assert_eq!(ports, vec![3000, 3001, 3002, 3000, 3001, 3002]);
    }

    #[test]
    fn test_route_table_add_backends_single_falls_back() {
        let table = RouteTable::new();
        let primary = Backend::new("container-1".into(), "127.0.0.1".into(), 3000);

        // Only one backend: should use the normal single-backend path, not round-robin
        table.add_backends(
            "app.example.com".into(),
            vec!["127.0.0.1:3000".into()],
            primary,
        );

        // multi_routes should be empty; every call returns the same backend
        for _ in 0..3 {
            assert_eq!(table.get_backend("app.example.com").unwrap().port, 3000);
        }
    }

    #[test]
    fn test_route_table_add_backends_inherits_primary_metadata() {
        let table = RouteTable::new();
        let primary = Backend::new("container-1".into(), "127.0.0.1".into(), 3000)
            .with_healthcheck(Some("/health".into()))
            .with_basic_auth("user".into(), "hash".into());

        table.add_backends(
            "app.example.com".into(),
            vec!["127.0.0.1:3000".into(), "127.0.0.1:3001".into()],
            primary,
        );

        // Replica backends should carry the primary's healthcheck and auth config
        let b = table.get_backend("app.example.com").unwrap();
        assert_eq!(b.healthcheck_path, Some("/health".into()));
        assert!(b.basic_auth.enabled);
    }

    #[test]
    fn test_route_table_remove_clears_multi_routes() {
        let table = RouteTable::new();
        let primary = Backend::new("container-1".into(), "127.0.0.1".into(), 3000);
        table.add_backends(
            "app.example.com".into(),
            vec!["127.0.0.1:3000".into(), "127.0.0.1:3001".into()],
            primary,
        );

        table.remove_route("app.example.com");

        assert!(table.get_backend("app.example.com").is_none());
    }

    fn pooled_table(policy: LbPolicy, sticky: bool) -> RouteTable {
        let table = RouteTable::new();
        let primary = Backend::new("app".into(), "127.0.0.1".into(), 3000)
            .with_healthcheck(Some("/health".into()))
            .with_basic_auth("u".into(), "hash".into());
        let pool = Arc::new(UpstreamPool::new(
            vec![
                "127.0.0.1:3000".into(),
                "10.0.0.2:41000".into(),
                "100.64.0.3:41001".into(),
            ],
            policy,
            sticky,
        ));
        table.add_pool("app.example.com".into(), pool, primary);
        table
    }

    #[test]
    fn pool_round_robins_across_servers_and_keeps_primary_settings() {
        let table = pooled_table(LbPolicy::RoundRobin, false);
        let addrs: Vec<String> = (0..3)
            .map(|_| table.get_backend("app.example.com").unwrap().addr())
            .collect();
        assert_eq!(
            addrs,
            ["127.0.0.1:3000", "10.0.0.2:41000", "100.64.0.3:41001"]
        );
        let b = table.get_backend("app.example.com:443").unwrap();
        assert!(b.basic_auth.enabled);
        assert_eq!(b.healthcheck_path.as_deref(), Some("/health"));
    }

    #[test]
    fn pool_passive_failure_skips_upstream() {
        let table = pooled_table(LbPolicy::RoundRobin, false);
        table.mark_upstream_failed("app.example.com", "10.0.0.2:41000");
        for _ in 0..6 {
            assert_ne!(
                table.get_backend("app.example.com").unwrap().addr(),
                "10.0.0.2:41000"
            );
        }
    }

    #[test]
    fn pool_excludes_actively_unhealthy_primary_and_503s_when_all_down() {
        let table = pooled_table(LbPolicy::RoundRobin, false);
        table.set_health("app.example.com", false);
        for _ in 0..6 {
            let b = table.get_backend("app.example.com").unwrap();
            assert!(b.healthy);
            assert_ne!(b.addr(), "127.0.0.1:3000");
        }
        table.mark_upstream_failed("app.example.com", "10.0.0.2:41000");
        table.mark_upstream_failed("app.example.com", "100.64.0.3:41001");
        assert!(!table.get_backend("app.example.com").unwrap().healthy);
    }

    #[test]
    fn pool_sticky_cookie_is_reported_and_honoured() {
        let table = pooled_table(LbPolicy::LeastConn, true);
        let first = table.select_backend("app.example.com", None).unwrap();
        let addr = first
            .sticky_addr
            .clone()
            .expect("sticky pool sets a cookie");
        let token = balancer::sticky_token(&addr);
        for _ in 0..4 {
            let r = table
                .select_backend("app.example.com", Some(&token))
                .unwrap();
            assert_eq!(r.backend.addr(), addr);
            assert!(r.sticky_addr.is_none());
        }
    }

    #[test]
    fn single_route_replaces_pool() {
        let table = pooled_table(LbPolicy::RoundRobin, false);
        assert!(table.pool("app.example.com").is_some());
        table.add_route(
            "app.example.com".into(),
            Backend::new("c".into(), "127.0.0.1".into(), 4000),
        );
        assert!(table.pool("app.example.com").is_none());
        assert_eq!(table.get_backend("app.example.com").unwrap().port, 4000);
    }
}
