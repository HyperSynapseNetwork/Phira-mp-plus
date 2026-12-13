//! HTTP extension routes and the canonical Runtime SSE stream.

mod router;
mod sse;
mod websocket;

use crate::persistence::PersistenceHealth;
use crate::plugin::PluginManager;
use crate::server::PlusServerState;
use axum::{
    extract::Extension,
    http::{header, HeaderName, HeaderValue, Method, StatusCode, Uri},
    response::{
        sse::{Event as AxumSseEvent, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{any, get},
    Json, Router,
};
use futures::{stream, Stream, StreamExt};
use phira_mp_plus_server_api as api;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, RwLock};
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_stream::wrappers::BroadcastStream;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{error, info};

pub use router::HttpHandler;
use router::{normalize_route_path, validate_route_path, DynamicRouter};
use sse::{LaggedLog, LAGGED_LOG_INTERVAL};
pub use sse::{SseEvent, SseHub};

pub struct PluginHttpServer {
    router: Arc<StdRwLock<DynamicRouter>>,
    events: Arc<SseHub>,
    /// SSE streams registered by plugins: path → (plugin_name, event_types).
    sse_streams: Arc<RwLock<HashMap<String, SseStreamConfig>>>,
    /// Per-plugin revocation epoch. A registration captures the epoch before
    /// waiting for the SSE registry lock and is discarded if the plugin was
    /// unregistered in the meantime, so a queued registration cannot revive a
    /// stream that an unload already removed.
    sse_epochs: Arc<StdMutex<HashMap<String, u64>>>,
    port: u16,
    bind_address: String,
    trusted_forwarded_http_port: u16,
}

/// Configuration for a plugin-registered SSE stream.
#[derive(Clone, Debug)]
pub struct SseStreamConfig {
    pub plugin: String,
    pub event_types: Vec<String>,
}

impl PluginHttpServer {
    pub fn new(
        port: u16,
        bind_address: impl Into<String>,
        trusted_forwarded_http_port: u16,
        events: Arc<SseHub>,
    ) -> Self {
        Self {
            router: Arc::new(StdRwLock::new(DynamicRouter::default())),
            events,
            sse_streams: Arc::new(RwLock::new(HashMap::new())),
            sse_epochs: Arc::new(StdMutex::new(HashMap::new())),
            port,
            bind_address: bind_address.into(),
            trusted_forwarded_http_port,
        }
    }

    pub fn sse_sender(&self) -> broadcast::Sender<SseEvent> {
        self.events.general_sender()
    }

    pub async fn register_route(&self, path: &str, handler: HttpHandler) -> Result<(), String> {
        self.register_route_sync(path, handler)
    }

    /// Register a route owned by `plugin`. `method` limits the route to a
    /// single HTTP method (`None` matches every method). The route is removed
    /// when the plugin is unloaded.
    pub async fn register_route_for_plugin(
        &self,
        plugin: &str,
        path: &str,
        method: Option<&str>,
        handler: HttpHandler,
    ) -> Result<(), String> {
        self.register_route_sync_for_plugin(plugin, path, method, handler)
    }

    /// Register an SSE stream endpoint backed by a plugin.
    /// The host manages the SSE connection; the plugin translates events
    /// via on_api("sse:translate", &[json!(event)]) callbacks.
    pub async fn register_sse_stream(
        &self,
        path: &str,
        config: SseStreamConfig,
    ) -> Result<(), String> {
        if config.plugin.trim().is_empty() {
            return Err("SSE stream plugin name must not be empty".to_string());
        }
        let path = validate_plugin_registration(path, "SSE stream")?;
        let plugin = config.plugin.clone();
        let epoch = self.sse_epoch(&plugin);
        let mut streams = self.sse_streams.write().await;
        self.insert_sse_stream_locked(&mut streams, path.clone(), config, epoch)?;
        drop(streams);
        info!(path = %path, "SSE stream registered (plugin-backed)");
        Ok(())
    }

    fn sse_epoch(&self, plugin: &str) -> u64 {
        self.sse_epochs
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(plugin)
            .copied()
            .unwrap_or(0)
    }

    fn bump_sse_epoch(&self, plugin: &str) {
        let mut epochs = self
            .sse_epochs
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let epoch = epochs.entry(plugin.to_string()).or_insert(0);
        *epoch = epoch.wrapping_add(1);
    }

    /// Insert an SSE registration captured at `epoch` while holding the
    /// registry lock. Rejects stale registrations (plugin unloaded in the
    /// meantime) and paths already owned by another plugin.
    fn insert_sse_stream_locked(
        &self,
        streams: &mut HashMap<String, SseStreamConfig>,
        path: String,
        config: SseStreamConfig,
        epoch: u64,
    ) -> Result<(), String> {
        if self.sse_epoch(&config.plugin) != epoch {
            return Err(format!(
                "SSE stream '{path}' registration discarded: plugin '{}' was unregistered",
                config.plugin
            ));
        }
        if let Some(existing) = streams.get(&path) {
            if existing.plugin != config.plugin {
                return Err(format!(
                    "SSE stream '{path}' is already registered by plugin '{}'",
                    existing.plugin
                ));
            }
        }
        streams.insert(path, config);
        Ok(())
    }

    /// Try an SSE registration without waiting for the registry lock. Returns
    /// `None` when the lock is contended; callers must report that as a
    /// failure instead of pretending the stream was registered.
    fn try_insert_sse_stream(
        &self,
        path: String,
        config: SseStreamConfig,
        epoch: u64,
    ) -> Option<Result<(), String>> {
        let mut streams = self.sse_streams.try_write().ok()?;
        Some(self.insert_sse_stream_locked(&mut streams, path, config, epoch))
    }

    fn try_register_sse_stream(
        &self,
        path: &str,
        config: SseStreamConfig,
    ) -> Option<Result<(), String>> {
        if config.plugin.trim().is_empty() {
            return Some(Err("SSE stream plugin name must not be empty".to_string()));
        }
        let path = match validate_plugin_registration(path, "SSE stream") {
            Ok(path) => path,
            Err(err) => return Some(Err(err)),
        };
        let epoch = self.sse_epoch(&config.plugin);
        self.try_insert_sse_stream(path, config, epoch)
    }

    /// Whether a plugin-registered SSE endpoint currently exists at `path`.
    /// Unloading the owning plugin removes it, so clients can no longer attach.
    pub async fn sse_stream_registered(&self, path: &str) -> bool {
        let path = normalize_route_path(path);
        self.sse_streams.read().await.contains_key(&path)
    }

    #[cfg(test)]
    pub(crate) fn route_count(&self) -> usize {
        self.router
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .len()
    }

    #[cfg(test)]
    pub(crate) async fn sse_stream_count(&self) -> usize {
        self.sse_streams.read().await.len()
    }

    pub fn register_route_sync(&self, path: &str, handler: HttpHandler) -> Result<(), String> {
        let path = validate_route_path(path)?;
        let mut router = self.router.write().unwrap_or_else(|err| err.into_inner());
        let registered_path = router.add(&path, handler)?;
        info!(path = %registered_path, "HTTP route registered");
        Ok(())
    }

    pub fn register_route_sync_for_plugin(
        &self,
        plugin: &str,
        path: &str,
        method: Option<&str>,
        handler: HttpHandler,
    ) -> Result<(), String> {
        if plugin.trim().is_empty() {
            return Err("HTTP route plugin name must not be empty".to_string());
        }
        let path = validate_plugin_registration(path, "HTTP route")?;
        let method = parse_http_method(method)?;
        let mut router = self.router.write().unwrap_or_else(|err| err.into_inner());
        let registered_path = router.add_with_meta(&path, Some(plugin), method.clone(), handler)?;
        info!(
            path = %registered_path,
            plugin = %plugin,
            method = method.as_ref().map_or("*", |method| method.as_str()),
            "HTTP route registered"
        );
        Ok(())
    }

    /// Remove every HTTP route and SSE stream registered by `plugin`.
    ///
    /// HTTP routes are removed synchronously. SSE entries are removed in
    /// place when possible; under lock contention the removal is queued so an
    /// in-flight SSE handler cannot lose the cleanup.
    pub fn unregister_plugin(&self, plugin: &str) {
        // Bump the epoch before removing streams so a registration that is
        // already waiting for the registry lock is discarded instead of
        // inserting after this cleanup.
        self.bump_sse_epoch(plugin);
        let removed_routes = {
            let mut router = self.router.write().unwrap_or_else(|err| err.into_inner());
            router.remove_plugin(plugin)
        };
        let removed_sse = match self.sse_streams.try_write() {
            Ok(mut streams) => {
                let before = streams.len();
                streams.retain(|_, config| config.plugin != plugin);
                before - streams.len()
            }
            Err(_) => {
                defer_sse_unregister(Arc::clone(&self.sse_streams), plugin.to_string());
                0
            }
        };
        info!(
            plugin = %plugin,
            removed_routes, removed_sse, "plugin HTTP routes unregistered"
        );
    }

    pub fn broadcast(&self, event_type: &str, data: &str) {
        self.events.publish(SseEvent::new(event_type, data));
    }

    pub async fn start(&self, server: Arc<PlusServerState>) -> Result<(), String> {
        let state = Arc::new(HttpAppState {
            router: Arc::clone(&self.router),
            events: Arc::clone(&self.events),
            plugin_manager: Arc::clone(&server.plugin_manager),
            sse_streams: Arc::clone(&self.sse_streams),
            server_state: Arc::clone(&server),
            ws_gate: Arc::new(tokio::sync::Semaphore::new(64)),
            sse_gate: Arc::new(tokio::sync::Semaphore::new(128)),
            readiness_cache: ReadinessProbeCache::default(),
        });

        // Build Router<()> with all routes. Health endpoints are registered
        // before the catch-all so they always respond regardless of plugin routes.
        let mut app = Router::new()
            .route("/health/live", get(health_live))
            .route("/health/ready", get(health_ready))
            .route("/metrics", get(metrics))
            .route("/api/version", get(api_version))
            .route("/api/events", get(general_sse_handler))
            .route("/api/ws", get(websocket::handler))
            .route("/{*path}", any(dynamic_handler))
            .layer(cors_layer(&server.config.cors_allow_origins));

        // Dynamically add SSE stream routes from plugin registrations.
        for (path, _) in self.sse_streams.read().await.iter() {
            info!(path, "adding SSE stream route (plugin-backed)");
            app = app.route(path, get(plugin_sse_handler));
        }

        // Wrap entire router with state so handlers can access HttpAppState via Extension.
        app = app.layer(Extension(state));

        // Direct internal HTTP port (does not trust forwarded client headers)
        let address = format!("{}:{}", self.bind_address, self.port);
        let listener = tokio::net::TcpListener::bind(&address)
            .await
            .map_err(|e| format!("failed to bind HTTP server on {address}: {e}"))?;
        info!(%address, "HTTP server started (direct)");

        // Trusted-forwarded-header compatibility port. This is not HAProxy
        // PROXY v1/v2; it trusts X-Forwarded-For only behind a trusted proxy.
        if self.trusted_forwarded_http_port > 0 && self.trusted_forwarded_http_port != self.port {
            let proxy_addr = format!("{}:{}", self.bind_address, self.trusted_forwarded_http_port);
            let proxy_listener = tokio::net::TcpListener::bind(&proxy_addr)
                .await
                .map_err(|e| {
                    format!(
                        "failed to bind trusted-forwarded-header HTTP server on {proxy_addr}: {e}"
                    )
                })?;
            let proxy_app =
                app.clone()
                    .layer(crate::trusted_forwarded_http::TrustForwardedForLayer::new(
                        server.config.proxy_allow_cidr.clone(),
                    ));
            crate::supervisor_actor::spawn_with_order(
                "trusted-forwarded-http",
                crate::supervisor_actor::ShutdownOrder::Listeners,
                async move {
                    info!(%proxy_addr, "HTTP server started (trusted X-Forwarded-For compatibility port)");
                    if let Err(err) = axum::serve(
                        proxy_listener,
                        proxy_app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                    )
                    .await
                    {
                        error!(?err, "trusted-forwarded-header HTTP server stopped");
                    }
                },
            );
        }

        axum::serve(listener, app.into_make_service())
            .await
            .map_err(|e| format!("HTTP server error: {e}"))?;
        Ok(())
    }
}

pub struct HttpHandleBridge(pub Arc<PluginHttpServer>);

impl api::HttpHandleInner for HttpHandleBridge {
    fn register(&self, path: &str, handler: api::HttpHandler) -> Result<(), String> {
        self.0.register_route_sync(path, handler)
    }

    fn register_with_plugin(
        &self,
        plugin: &str,
        path: &str,
        method: Option<&str>,
        handler: api::HttpHandler,
    ) -> Result<(), String> {
        self.0
            .register_route_sync_for_plugin(plugin, path, method, handler)
    }

    fn register_sse(&self, path: &str, plugin: &str, event_types: &[String]) -> Result<(), String> {
        let config = SseStreamConfig {
            plugin: plugin.to_string(),
            event_types: event_types.to_vec(),
        };
        match self.0.try_register_sse_stream(path, config) {
            Some(result) => {
                if result.is_ok() {
                    tracing::info!(path = %path, "SSE stream registered (plugin-backed)");
                }
                result
            }
            None => Err(format!(
                "SSE stream registry is busy; retry registration for '{path}'"
            )),
        }
    }

    fn unregister_plugin(&self, plugin: &str) {
        self.0.unregister_plugin(plugin);
    }
}

/// Host-owned endpoints. A plugin route for one of these would never be
/// reached (or would panic when the SSE router is built), so registration is
/// rejected instead of silently shadowed.
const RESERVED_HOST_PATHS: &[&str] = &[
    "/health/live",
    "/health/ready",
    "/metrics",
    "/api/version",
    "/api/events",
    "/api/ws",
];

fn is_reserved_host_path(path: &str) -> bool {
    RESERVED_HOST_PATHS.contains(&path)
}

fn validate_plugin_registration(path: &str, kind: &str) -> Result<String, String> {
    let path = validate_route_path(path)?;
    if is_reserved_host_path(&path) {
        return Err(format!("{kind} path '{path}' is reserved by the host"));
    }
    Ok(path)
}

/// Parse a plugin-supplied HTTP method restriction. Empty values mean "any
/// method"; invalid tokens are rejected instead of silently widening a route
/// to every method.
fn parse_http_method(raw: Option<&str>) -> Result<Option<Method>, String> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    Method::from_bytes(raw.to_ascii_uppercase().as_bytes())
        .map(Some)
        .map_err(|_| format!("invalid HTTP method '{raw}'"))
}

/// Remove a plugin's SSE streams after the registry lock becomes available.
/// Runs on the current runtime when there is one; otherwise a dedicated
/// thread waits for the lock so the removal is never dropped.
fn defer_sse_unregister(streams: Arc<RwLock<HashMap<String, SseStreamConfig>>>, plugin: String) {
    let cleanup = async move {
        let mut streams = streams.write().await;
        let before = streams.len();
        streams.retain(|_, config| config.plugin != plugin);
        tracing::info!(
            plugin = %plugin,
            removed = before - streams.len(),
            "SSE streams unregistered (deferred after lock contention)"
        );
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(cleanup);
        }
        Err(_) => {
            std::thread::spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(cleanup),
                    Err(err) => {
                        tracing::error!(?err, "failed to start runtime for deferred SSE cleanup")
                    }
                }
            });
        }
    }
}

pub(super) struct HttpAppState {
    router: Arc<StdRwLock<DynamicRouter>>,
    events: Arc<SseHub>,
    plugin_manager: Arc<PluginManager>,
    sse_streams: Arc<RwLock<HashMap<String, SseStreamConfig>>>,
    /// Server state for health checks and diagnostics.
    #[allow(dead_code)]
    server_state: Arc<PlusServerState>,
    /// Bounds concurrent WebSocket streams so one client cannot exhaust memory.
    ws_gate: Arc<tokio::sync::Semaphore>,
    /// Bounds concurrent SSE streams.
    sse_gate: Arc<tokio::sync::Semaphore>,
    /// Short-TTL cache for the PostgreSQL dependency probe. Only
    /// `/health/ready` reads it; business queries never do.
    readiness_cache: ReadinessProbeCache,
}

/// Maximum wait for the PostgreSQL readiness probe before reporting not-ready.
const READINESS_PG_PROBE_TIMEOUT: Duration = Duration::from_millis(750);
/// How long a PostgreSQL readiness result is reused. This bounds both probe
/// load on the pool and the delay before a recovered database looks ready.
const READINESS_PG_CACHE_TTL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy)]
struct PostgresProbeResult {
    checked_at: Instant,
    healthy: bool,
}

/// Serialized probe cache: concurrent readiness checks share one in-flight
/// probe and reuse its result for the TTL instead of each hitting PostgreSQL.
#[derive(Debug, Default)]
struct ReadinessProbeCache {
    postgres: tokio::sync::Mutex<Option<PostgresProbeResult>>,
}

/// Whether a probe result may still be reused at `now`.
fn cache_is_fresh(checked_at: Instant, now: Instant, ttl: Duration) -> bool {
    now.saturating_duration_since(checked_at) < ttl
}

impl ReadinessProbeCache {
    /// Return a cached result when it is younger than `ttl`, otherwise run the
    /// probe once and cache its outcome (success or failure).
    async fn postgres_ready<F, Fut>(&self, ttl: Duration, probe: F) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let mut cached = self.postgres.lock().await;
        let now = Instant::now();
        if let Some(result) = *cached {
            if cache_is_fresh(result.checked_at, now, ttl) {
                return result.healthy;
            }
        }
        let healthy = probe().await;
        *cached = Some(PostgresProbeResult {
            checked_at: Instant::now(),
            healthy,
        });
        healthy
    }
}

impl HttpAppState {
    /// Readiness-only PostgreSQL check with a short TTL.
    async fn postgres_ready(&self) -> bool {
        let db_manager = &self.server_state.db_manager;
        self.readiness_cache
            .postgres_ready(READINESS_PG_CACHE_TTL, || async {
                let crate::db::DbManager::Pg(pool) = db_manager;
                matches!(
                    tokio::time::timeout(
                        READINESS_PG_PROBE_TIMEOUT,
                        sqlx::query_scalar::<_, i32>("select 1").fetch_one(pool),
                    )
                    .await,
                    Ok(Ok(_))
                )
            })
            .await
    }
}

/// CORS is restricted to explicitly configured origins; an empty list keeps the
/// API same-origin only.
fn cors_layer(origins: &[String]) -> CorsLayer {
    if origins.is_empty() {
        return CorsLayer::new();
    }
    let allowed: Vec<HeaderValue> = origins
        .iter()
        .filter_map(|origin| HeaderValue::from_str(origin).ok())
        .collect();
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(allowed))
        .allow_methods(tower_http::cors::Any)
        .allow_headers(tower_http::cors::Any)
}

/// GET /health/live — lightweight process aliveness check.
async fn health_live() -> Response {
    (StatusCode::OK, "live").into_response()
}

/// GET /health/ready — true readiness check with dependency verification.
async fn health_ready(Extension(state): Extension<Arc<HttpAppState>>) -> Response {
    let shutting_down = state
        .server_state
        .shutting_down
        .load(std::sync::atomic::Ordering::Acquire);
    // Skip the database probe during shutdown: readiness is already failing and
    // the pool should not be touched while the process drains.
    let postgres_ready = if shutting_down {
        None
    } else {
        Some(state.postgres_ready().await)
    };
    let issues = readiness_issues(
        crate::supervisor_actor::is_degraded(),
        shutting_down,
        &state.server_state.persistence_worker.health(),
        postgres_ready,
    );

    if issues.is_empty() {
        (StatusCode::OK, Json(serde_json::json!({"status": "ready"}))).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "not ready",
                "issues": issues,
            })),
        )
            .into_response()
    }
}

/// Combine dependency state into the readiness issue list.
///
/// `postgres_ready` is `None` when the probe was intentionally skipped (for
/// example during shutdown); `Some(false)` adds a PostgreSQL issue.
pub(crate) fn readiness_issues(
    supervisor_degraded: bool,
    shutting_down: bool,
    persistence: &PersistenceHealth,
    postgres_ready: Option<bool>,
) -> Vec<String> {
    let mut issues: Vec<String> = Vec::new();

    if supervisor_degraded {
        issues.push("supervisor is degraded".to_string());
    }
    if shutting_down {
        issues.push("server is shutting down".to_string());
    }
    if persistence.degraded {
        issues.push("persistence worker is degraded".to_string());
    }
    if persistence.wal_fatal {
        issues.push("persistence WAL is in a fatal state".to_string());
    } else if persistence.wal_degraded {
        let reasons = if persistence.wal_degraded_reasons.is_empty() {
            "unknown".to_string()
        } else {
            persistence.wal_degraded_reasons.join(", ")
        };
        issues.push(format!("persistence WAL is degraded ({reasons})"));
    }
    if !persistence.replay_drained {
        issues.push("persistence WAL replay has not drained".to_string());
    }
    if persistence.closed {
        issues.push("persistence worker is closed".to_string());
    }
    if persistence.pending_acks > persistence.pending_acks_limit {
        issues.push(format!(
            "persistence ACK backlog is {} (limit {})",
            persistence.pending_acks, persistence.pending_acks_limit
        ));
    }
    if postgres_ready == Some(false) {
        issues.push("postgres is unavailable".to_string());
    }

    issues
}

/// Loopback-only Prometheus metrics. The HTTP server binds loopback by
/// default; when an operator exposes it publicly the endpoint stays 404 so
/// low-cardinality internals are not published by accident.
fn is_loopback_bind(bind: &str) -> bool {
    matches!(bind.trim(), "127.0.0.1" | "::1" | "localhost" | "[::1]")
}

async fn api_version() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        crate::version_info::VERSIONING_JSON,
    )
        .into_response()
}

async fn metrics(Extension(state): Extension<Arc<HttpAppState>>) -> Response {
    if !is_loopback_bind(&state.server_state.config.http_bind_address) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let users = state
        .server_state
        .users
        .try_read()
        .map(|guard| guard.len())
        .unwrap_or(0);
    let rooms = state
        .server_state
        .rooms
        .try_read()
        .map(|guard| guard.len())
        .unwrap_or(0);
    let sessions = state
        .server_state
        .sessions
        .try_read()
        .map(|guard| guard.len())
        .unwrap_or(0);
    let shutting_down = state
        .server_state
        .shutting_down
        .load(std::sync::atomic::Ordering::Relaxed) as u8;
    let body = format!(
        "# HELP pmp_users_online Registered users\n         # TYPE pmp_users_online gauge\n         pmp_users_online {users}\n         # HELP pmp_rooms_active Active rooms\n         # TYPE pmp_rooms_active gauge\n         pmp_rooms_active {rooms}\n         # HELP pmp_sessions_active Active sessions\n         # TYPE pmp_sessions_active gauge\n         pmp_sessions_active {sessions}\n         # HELP pmp_shutting_down 1 while the server drains\n         # TYPE pmp_shutting_down gauge\n         pmp_shutting_down {shutting_down}\n"
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        body,
    )
        .into_response()
}

/// Browser requests must be same-origin (or loopback); native clients that do
/// not send Origin are allowed. This blocks drive-by cross-site reads of the
/// event streams without breaking CLI/UDS-style consumers.
fn origin_allowed(headers: &axum::http::HeaderMap) -> bool {
    let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return true;
    };
    let Ok(url) = reqwest::Url::parse(origin) else {
        return false;
    };
    let Some(origin_host) = url.host_str() else {
        return false;
    };
    if matches!(origin_host, "localhost" | "127.0.0.1" | "::1") {
        return true;
    }
    let Some(host) = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let host_name = host.rsplit_once(':').map(|(name, _)| name).unwrap_or(host);
    origin_host.eq_ignore_ascii_case(host_name)
}

/// Holds an SSE concurrency permit for the lifetime of the response stream.
struct GatedEventStream {
    inner: sse::EventStream,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl futures::Stream for GatedEventStream {
    type Item = Result<axum::response::sse::Event, std::convert::Infallible>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        futures::Stream::poll_next(self.inner.as_mut(), cx)
    }
}

async fn general_sse_handler(
    headers: axum::http::HeaderMap,
    Extension(state): Extension<Arc<HttpAppState>>,
) -> Response {
    if !origin_allowed(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(permit) = state.sse_gate.clone().try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let stream: sse::EventStream = Box::pin(GatedEventStream {
        inner: sse::general_stream(state.events.subscribe_general()),
        _permit: permit,
    });
    sse_response(stream, Duration::from_secs(15))
}

fn sse_response(stream: sse::EventStream, interval: Duration) -> Response {
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(interval).text("keep-alive"))
        .into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}

/// SSE handler for plugin-registered event streams.
/// Each incoming SseEvent is forwarded to the plugin's on_api("sse:translate", …)
/// so the plugin can transform it into the HSNPhira v1/v2 format.
/// Each registered SSE stream has its own route; the path is read from the request URI.
async fn plugin_sse_handler(Extension(state): Extension<Arc<HttpAppState>>, uri: Uri) -> Response {
    plugin_sse_response(state, uri).await
}

async fn plugin_sse_response(state: Arc<HttpAppState>, uri: Uri) -> Response {
    let path = normalize_route_path(uri.path());
    let Some(config) = state.sse_streams.read().await.get(&path).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("SSE stream not found: {path}")})),
        )
            .into_response();
    };
    let pm = Arc::clone(&state.plugin_manager);
    let rx = state.events.subscribe_general();

    let stream_name = path.trim_start_matches('/');
    let ready = SseEvent::new(
        "ready",
        serde_json::json!({"stream": stream_name, "version": env!("CARGO_PKG_VERSION")})
            .to_string(),
    );

    let stream: sse::EventStream = Box::pin(
        stream::once(async move { Ok(ready.into_axum()) })
            .chain(plugin_sse_translate(rx, pm, config)),
    );

    sse_response(stream, Duration::from_secs(15))
}

/// Translate matching SseHub events through the plugin's
/// on_api("sse:translate", …) callback.
fn plugin_sse_translate(
    rx: broadcast::Receiver<SseEvent>,
    pm: Arc<PluginManager>,
    config: SseStreamConfig,
) -> impl Stream<Item = Result<AxumSseEvent, Infallible>> {
    let plugin = config.plugin;
    let event_types = config.event_types;
    let lagged = Arc::new(LaggedLog::new(LAGGED_LOG_INTERVAL));

    BroadcastStream::new(rx).filter_map(move |message| {
        let plugin = plugin.clone();
        let event_types = event_types.clone();
        let pm = Arc::clone(&pm);
        let lagged = Arc::clone(&lagged);
        async move {
            let event = match message {
                Ok(e) => e,
                Err(BroadcastStreamRecvError::Lagged(skipped)) => {
                    if let Some(report) = lagged.observe(skipped) {
                        tracing::debug!(
                            plugin = %plugin,
                            occurrences = report.occurrences,
                            skipped = report.skipped,
                            skipped_total = report.skipped_total,
                            "plugin SSE client lagged behind event stream"
                        );
                    }
                    return Some(Ok(AxumSseEvent::default()
                        .event("stream_lagged")
                        .data(json!({"skipped": skipped}).to_string())));
                }
            };
            if !event_types.is_empty()
                && !event_types
                    .iter()
                    .any(|allowed| event_type_matches(allowed, &event.event_type))
            {
                return None;
            }

            let payload = json!({"event_type": event.event_type, "data": event.data});
            match pm
                .call_plugin_api(&plugin, "sse:translate", vec![payload])
                .await
            {
                Ok(result) if result.is_null() => None,
                Ok(result) => {
                    let event_type = result
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("event")
                        .to_owned();
                    let data_str = serde_json::to_string(&result).unwrap_or_default();
                    Some(Ok(AxumSseEvent::default().event(event_type).data(data_str)))
                }
                Err(err) => {
                    error!(plugin = %plugin, ?err, "plugin SSE translation failed");
                    None
                }
            }
        }
    })
}

fn event_type_matches(configured: &str, actual: &str) -> bool {
    fn compact(value: &str) -> String {
        value
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    }

    let configured = compact(configured);
    let actual_compact = compact(actual);
    if configured == actual_compact {
        return true;
    }

    // Compatibility with the historical documentation names RoomCreate,
    // RoomJoin, RoomLeave and RoomUpdate.
    let legacy_room_alias = actual
        .strip_suffix("_room")
        .map(|verb| format!("room{}", compact(verb)));
    legacy_room_alias.as_deref() == Some(configured.as_str())
}

async fn dynamic_handler(
    Extension(state): Extension<Arc<HttpAppState>>,
    method: Method,
    uri: Uri,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    // SSE registrations may be added after the Axum router has started (for
    // example after a plugin reload). Resolve them from the live registry.
    if method == Method::GET
        && state
            .sse_streams
            .read()
            .await
            .contains_key(&normalize_route_path(uri.path()))
    {
        return plugin_sse_response(Arc::clone(&state), uri).await;
    }

    let route = state
        .router
        .read()
        .unwrap_or_else(|err| err.into_inner())
        .resolve(&method, &uri);
    let Some((handler, params)) = route else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("route not found: {}", uri.path())})),
        )
            .into_response();
    };

    match tokio::task::spawn_blocking(move || handler(body.map(|body| body.0), params)).await {
        Ok(Ok(value)) => (StatusCode::OK, Json(value)).into_response(),
        Ok(Err((status, message))) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(serde_json::json!({"error": message})),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("handler failed: {err}")})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_server() -> PluginHttpServer {
        PluginHttpServer::new(0, "127.0.0.1", 0, Arc::new(super::SseHub::new()))
    }

    #[test]
    fn metrics_are_loopback_only() {
        assert!(is_loopback_bind("127.0.0.1"));
        assert!(is_loopback_bind("::1"));
        assert!(!is_loopback_bind("0.0.0.0"));
        assert!(!is_loopback_bind("10.0.0.5"));
    }

    #[test]
    fn sse_stream_registration() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = make_server();
            let config = SseStreamConfig {
                plugin: "test-plugin".to_string(),
                event_types: vec!["RoomCreate".to_string(), "RoomJoin".to_string()],
            };
            server
                .register_sse_stream("/test/stream", config)
                .await
                .unwrap();
            let streams = server.sse_streams.read().await;
            let entry = streams.get("/test/stream").unwrap();
            assert_eq!(entry.plugin, "test-plugin");
            assert_eq!(entry.event_types, vec!["RoomCreate", "RoomJoin"]);
        });
    }

    #[test]
    fn sse_stream_normalizes_missing_leading_slash() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = make_server();
            let config = SseStreamConfig {
                plugin: "test-plugin".to_string(),
                event_types: vec![],
            };
            server
                .register_sse_stream("test/stream", config)
                .await
                .unwrap();
            assert!(server.sse_streams.read().await.contains_key("/test/stream"));
        });
    }

    #[test]
    fn sse_stream_can_be_replaced_by_its_owner() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = make_server();
            let c1 = SseStreamConfig {
                plugin: "plugin-a".to_string(),
                event_types: vec![],
            };
            let c2 = SseStreamConfig {
                plugin: "plugin-a".to_string(),
                event_types: vec!["create_room".to_string()],
            };
            server.register_sse_stream("/test", c1).await.unwrap();
            server.register_sse_stream("/test", c2).await.unwrap();
            let streams = server.sse_streams.read().await;
            let entry = streams.get("/test").unwrap();
            assert_eq!(entry.plugin, "plugin-a");
            assert_eq!(entry.event_types, vec!["create_room"]);
        });
    }

    #[test]
    fn sse_stream_cannot_be_hijacked_by_another_plugin() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = make_server();
            let c1 = SseStreamConfig {
                plugin: "plugin-a".to_string(),
                event_types: vec![],
            };
            let c2 = SseStreamConfig {
                plugin: "plugin-b".to_string(),
                event_types: vec![],
            };
            server.register_sse_stream("/test", c1).await.unwrap();
            let error = server.register_sse_stream("/test", c2).await.unwrap_err();
            assert!(error.contains("plugin-a"), "unexpected error: {error}");
            let streams = server.sse_streams.read().await;
            assert_eq!(streams.get("/test").unwrap().plugin, "plugin-a");
        });
    }

    #[test]
    fn sse_stream_rejects_reserved_and_malformed_paths() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = make_server();
            for path in ["/api/events", "/api/ws", "   ", "/bad?query=1"] {
                let result = server
                    .register_sse_stream(path, plugin_stream("plugin-a"))
                    .await;
                assert!(result.is_err(), "path {path:?} should be rejected");
            }
            assert!(server.sse_streams.read().await.is_empty());
        });
    }

    #[test]
    fn sse_event_type_filter_accepts_wire_and_legacy_names() {
        assert!(event_type_matches("create_room", "create_room"));
        assert!(event_type_matches("CreateRoom", "create_room"));
        assert!(event_type_matches("RoomCreate", "create_room"));
        assert!(!event_type_matches("join_room", "create_room"));
    }

    #[test]
    fn sse_stream_empty_registry() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = make_server();
            assert!(server.sse_streams.read().await.is_empty());
        });
    }

    fn plugin_stream(plugin: &str) -> SseStreamConfig {
        SseStreamConfig {
            plugin: plugin.to_string(),
            event_types: vec!["create_room".to_string()],
        }
    }

    #[test]
    fn unregister_plugin_removes_routes_and_sse_streams() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = make_server();
            server
                .register_route_sync_for_plugin(
                    "plugin-a",
                    "/api/a",
                    Some("GET"),
                    Arc::new(|_, _| Ok(json!({"owner": "a"}))),
                )
                .unwrap();
            server
                .register_route_sync_for_plugin(
                    "plugin-b",
                    "/api/b",
                    None,
                    Arc::new(|_, _| Ok(json!({"owner": "b"}))),
                )
                .unwrap();
            server
                .register_sse_stream("/api/a/stream", plugin_stream("plugin-a"))
                .await
                .unwrap();
            server
                .register_sse_stream("/api/b/stream", plugin_stream("plugin-b"))
                .await
                .unwrap();

            let own_uri: Uri = "/api/a".parse().unwrap();
            let other_uri: Uri = "/api/b".parse().unwrap();
            assert!(server
                .router
                .read()
                .unwrap()
                .resolve(&Method::GET, &own_uri)
                .is_some());

            server.unregister_plugin("plugin-a");

            // plugin-a's HTTP route no longer resolves; plugin-b is untouched.
            assert!(server
                .router
                .read()
                .unwrap()
                .resolve(&Method::GET, &own_uri)
                .is_none());
            assert!(server
                .router
                .read()
                .unwrap()
                .resolve(&Method::GET, &other_uri)
                .is_some());

            let streams = server.sse_streams.read().await;
            assert!(!streams.contains_key("/api/a/stream"));
            assert!(streams.contains_key("/api/b/stream"));
        });
    }

    #[test]
    fn unregister_plugin_defers_sse_cleanup_under_contention() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = make_server();
            server
                .register_sse_stream("/api/a/stream", plugin_stream("plugin-a"))
                .await
                .unwrap();

            // Hold the registry read lock so the immediate removal cannot run.
            let guard = server.sse_streams.read().await;
            server.unregister_plugin("plugin-a");
            drop(guard);

            for _ in 0..100 {
                if !server
                    .sse_streams
                    .read()
                    .await
                    .contains_key("/api/a/stream")
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("deferred SSE cleanup did not complete");
        });
    }

    #[test]
    fn stale_sse_registration_is_discarded_after_unregister() {
        let server = make_server();
        let stale_epoch = server.sse_epoch("plugin-a");
        server.bump_sse_epoch("plugin-a");

        assert!(matches!(
            server.try_insert_sse_stream(
                "/api/a/stream".to_string(),
                plugin_stream("plugin-a"),
                stale_epoch,
            ),
            Some(Err(_))
        ));
        assert!(!server
            .sse_streams
            .try_read()
            .unwrap()
            .contains_key("/api/a/stream"));
    }

    #[test]
    fn invalid_method_is_rejected() {
        let server = make_server();
        let result = server.register_route_sync_for_plugin(
            "plugin-a",
            "/api/x",
            Some("BAD METHOD"),
            Arc::new(|_, _| Ok(json!({}))),
        );
        assert!(result.is_err());
        let uri: Uri = "/api/x".parse().unwrap();
        assert!(server
            .router
            .read()
            .unwrap()
            .resolve(&Method::GET, &uri)
            .is_none());
    }

    #[test]
    fn handle_bridge_returns_invalid_method_error_and_installs_no_route() {
        let server = Arc::new(make_server());
        let handle =
            phira_mp_plus_server_api::HttpHandle::new(super::HttpHandleBridge(Arc::clone(&server)));

        let result = handle.register_route_for_plugin(
            "plugin-a",
            "/api/x",
            Some("BAD METHOD"),
            Arc::new(|_, _| Ok(json!({}))),
        );

        assert!(result.is_err());
        assert_eq!(server.route_count(), 0);
    }

    #[test]
    fn reserved_and_malformed_http_paths_are_rejected_without_routes() {
        let server = make_server();
        for path in ["/api/events", "/api/ws", "  ", "/api/x?debug=1"] {
            let result = server.register_route_sync_for_plugin(
                "plugin-a",
                path,
                Some("GET"),
                Arc::new(|_, _| Ok(json!({}))),
            );
            assert!(result.is_err(), "path {path:?} should be rejected");
        }
        assert_eq!(server.route_count(), 0);
    }

    #[test]
    fn handle_bridge_reports_rejected_sse_stream() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = Arc::new(make_server());
            let handle = phira_mp_plus_server_api::HttpHandle::new(super::HttpHandleBridge(
                Arc::clone(&server),
            ));

            let result = handle.register_sse_stream("/api/events", "plugin-a", &[]);

            assert!(result.is_err());
            assert_eq!(server.sse_stream_count().await, 0);
        });
    }

    #[test]
    fn handle_bridge_attributes_and_revokes_routes() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = Arc::new(make_server());
            let handle = phira_mp_plus_server_api::HttpHandle::new(super::HttpHandleBridge(
                Arc::clone(&server),
            ));
            handle
                .register_route_for_plugin(
                    "plugin-a",
                    "/api/bridge",
                    Some("POST"),
                    Arc::new(|_, _| Ok(json!({"ok": true}))),
                )
                .unwrap();

            let uri: Uri = "/api/bridge".parse().unwrap();
            assert!(server
                .router
                .read()
                .unwrap()
                .resolve(&Method::POST, &uri)
                .is_some());
            assert!(server
                .router
                .read()
                .unwrap()
                .resolve(&Method::GET, &uri)
                .is_none());

            handle.unregister_plugin("plugin-a");
            assert!(server
                .router
                .read()
                .unwrap()
                .resolve(&Method::POST, &uri)
                .is_none());
        });
    }

    #[test]
    fn handle_bridge_can_reregister_after_unregister() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let server = Arc::new(make_server());
            let handle = phira_mp_plus_server_api::HttpHandle::new(super::HttpHandleBridge(
                Arc::clone(&server),
            ));
            let uri: Uri = "/api/bridge".parse().unwrap();

            handle
                .register_route_for_plugin(
                    "plugin-a",
                    "/api/bridge",
                    Some("POST"),
                    Arc::new(|_, _| Ok(json!({"owner": "a"}))),
                )
                .unwrap();
            handle.unregister_plugin("plugin-a");
            assert!(server
                .router
                .read()
                .unwrap()
                .resolve(&Method::POST, &uri)
                .is_none());

            handle
                .register_route_for_plugin(
                    "plugin-a",
                    "/api/bridge",
                    Some("POST"),
                    Arc::new(|_, _| Ok(json!({"owner": "a2"}))),
                )
                .unwrap();
            assert!(server
                .router
                .read()
                .unwrap()
                .resolve(&Method::POST, &uri)
                .is_some());

            // Re-registration restored ownership, so unload still revokes it.
            handle.unregister_plugin("plugin-a");
            assert!(server
                .router
                .read()
                .unwrap()
                .resolve(&Method::POST, &uri)
                .is_none());
        });
    }

    fn ready_persistence() -> PersistenceHealth {
        PersistenceHealth {
            degraded: false,
            wal_degraded: false,
            wal_fatal: false,
            wal_degraded_reasons: Vec::new(),
            pending_acks: 0,
            pending_acks_limit: 1024,
            replay_drained: true,
            closed: false,
        }
    }

    #[test]
    fn readiness_accepts_healthy_dependencies() {
        assert!(readiness_issues(false, false, &ready_persistence(), Some(true)).is_empty());
    }

    /// P2-3: the readiness probe is a pure function of the degradation flag,
    /// so clearing the recoverable heartbeat degradation (tested in
    /// `server::init::tests`) restores a 200 response without any reset logic
    /// hidden in the endpoint.
    #[test]
    fn readiness_tracks_supervisor_degradation_and_recovers() {
        let health = ready_persistence();
        assert_eq!(
            readiness_issues(true, false, &health, Some(true)),
            vec!["supervisor is degraded".to_string()]
        );
        assert!(readiness_issues(false, false, &health, Some(true)).is_empty());
    }

    #[test]
    fn readiness_reports_persistence_degradation_and_ack_backlog() {
        let mut health = ready_persistence();
        health.degraded = true;
        health.wal_degraded = true;
        health.wal_degraded_reasons = vec!["ack"];
        health.pending_acks = 1025;

        let issues = readiness_issues(false, false, &health, Some(true));
        assert!(issues
            .iter()
            .any(|issue| issue.contains("worker is degraded")));
        assert!(issues
            .iter()
            .any(|issue| issue.contains("WAL is degraded (ack)")));
        assert!(issues
            .iter()
            .any(|issue| issue.contains("ACK backlog is 1025 (limit 1024)")));
    }

    #[test]
    fn readiness_ack_threshold_is_exclusive() {
        let mut health = ready_persistence();
        health.pending_acks = health.pending_acks_limit;
        assert!(readiness_issues(false, false, &health, Some(true)).is_empty());

        health.pending_acks += 1;
        let issues = readiness_issues(false, false, &health, Some(true));
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("ACK backlog"));
    }

    #[test]
    fn readiness_reports_fatal_wal_postgres_and_shutdown() {
        let mut health = ready_persistence();
        health.wal_fatal = true;

        let issues = readiness_issues(false, false, &health, Some(false));
        assert!(issues.iter().any(|issue| issue.contains("fatal")));
        assert!(issues.iter().any(|issue| issue.contains("postgres")));

        // Shutdown skips the PG probe but must still report not-ready.
        let issues = readiness_issues(false, true, &health, None);
        assert!(issues.iter().any(|issue| issue.contains("shutting down")));
        assert!(!issues.iter().any(|issue| issue.contains("postgres")));
    }

    #[test]
    fn readiness_requires_replay_to_drain() {
        let mut health = ready_persistence();
        health.replay_drained = false;
        let issues = readiness_issues(false, false, &health, Some(true));
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("replay has not drained"));
    }

    #[test]
    fn cache_freshness_uses_ttl_boundary() {
        let now = Instant::now();
        let ttl = Duration::from_secs(1);
        assert!(cache_is_fresh(now, now, ttl));
        assert!(cache_is_fresh(now, now + Duration::from_millis(999), ttl));
        assert!(!cache_is_fresh(now, now + ttl, ttl));
        assert!(!cache_is_fresh(now, now, Duration::ZERO));
    }

    #[test]
    fn postgres_probe_cache_reuses_results_within_ttl() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let cache = ReadinessProbeCache::default();
            let calls = std::sync::atomic::AtomicUsize::new(0);

            assert!(
                cache
                    .postgres_ready(Duration::from_secs(60), || async {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        true
                    })
                    .await
            );
            assert!(
                cache
                    .postgres_ready(Duration::from_secs(60), || async {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        true
                    })
                    .await
            );
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

            // TTL 0 forces a fresh probe even though a result is cached.
            assert!(
                cache
                    .postgres_ready(Duration::ZERO, || async {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        true
                    })
                    .await
            );
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn postgres_probe_cache_reuses_failures_too() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let cache = ReadinessProbeCache::default();
            let calls = std::sync::atomic::AtomicUsize::new(0);

            assert!(
                !cache
                    .postgres_ready(Duration::from_secs(60), || async {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        false
                    })
                    .await
            );
            assert!(
                !cache
                    .postgres_ready(Duration::from_secs(60), || async {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        false
                    })
                    .await
            );
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        });
    }
}
