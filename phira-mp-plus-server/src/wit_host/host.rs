//! Core host types and WIT host implementations.
//!
//! Decoupled from PlusServerState — the host depends only on
//! WitHostContext (an explicit bundle of the subsystems it needs)
//! and the generic ServerStateQuery from the api crate.

use phira_mp_plus_server_api as api;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// Explicit dependency bundle for the WIT host.
///
/// Instead of grabbing the entire PlusServerState, WitPluginHost
/// only sees the subsystems it actually uses.  This makes the
/// dependency boundary visible and simplifies testing.
pub struct WitHostContext {
    /// Generic query dispatch (wraps server_state_query_for_host).
    pub state_query: api::ServerStateQuery,
    /// Extension manager for user/room extra data.
    pub extensions: Arc<crate::extensions::ExtensionManager>,
    /// Room command gateway.
    ///
    /// NOTE(Phase2-WorkD): Currently unused by the WIT host implementation.
    /// Room mutations are dispatched through `state_query` →
    /// `server_state_query_dispatch` → `s.room_commands.*` (gateway).  The
    /// `room_commands` field is included here for future direct use when the
    /// gateway is refactored to not require PlusServerState as a parameter.
    pub room_commands: Arc<crate::room_actor::RoomCommandGateway>,
    /// Ban manager.
    pub ban_manager: Arc<crate::ban::BanManager>,
    /// Event bus (for dispatching PluginEvents).
    pub event_bus: Arc<crate::event_bus::EventBus>,
    /// Immutable capability grant bound to this plugin instance.
    pub capabilities: Arc<HashSet<String>>,
    /// Node key pair for crypto operations (derived from HSN_SECRET_KEY).
    pub node_key: Arc<crate::crypto::NodeKey>,
    /// Shared timer registry (plugin_name → timer map).
    pub timers: Arc<Mutex<HashMap<String, HashMap<String, tokio::task::JoinHandle<()>>>>>,
    /// Host messaging callback. uid=0 means broadcast.
    pub send_chat: Option<Arc<dyn Fn(i32, String) + Send + Sync>>,
    /// Timer fire callback: calls the plugin's on_api("timer:fired", ...).
    pub timer_callback: Option<Arc<dyn Fn(String, String) + Send + Sync>>,
    /// HTTP sandbox timeout (seconds).
    pub http_timeout_secs: u64,
    /// HTTP sandbox max response body (bytes).
    pub http_max_body: usize,
    /// Whether plugin HTTP calls may target private/reserved addresses.
    pub http_allow_private_network: bool,
    /// TCP actor sender for plugin-initiated connections.
    pub tcp: Option<tokio::sync::mpsc::Sender<crate::plugin_tcp::PluginTcpCommand>>,
    /// TCP event callback: forwards tcp:accept/data/disconnect events to plugin's on-api.
    /// Returns a boxed future that the event channel worker awaits directly.
    pub tcp_callback: Option<
        Arc<
            dyn Fn(String, serde_json::Value) -> Pin<Box<dyn Future<Output = ()> + Send>>
                + Send
                + Sync,
        >,
    >,
    /// Room state query access (for phira-room-state interface).
    pub room_state_query:
        Option<Arc<dyn Fn(String) -> Result<serde_json::Value, String> + Send + Sync>>,
    /// Plugin handler registry: method → owner + metadata.
    pub api_handlers: Arc<Mutex<HashMap<String, RegisteredHandler>>>,
    /// Shared handler registry (PluginManager/WasmPluginServices), same Arc as
    /// PluginManager.api_handlers.  Methods registered via register_handler are
    /// also inserted here so PluginManager can dispatch to them.
    pub services_handlers: Option<Arc<Mutex<HashMap<String, api::PluginApiHandler>>>>,
    /// Tracks method name ownership for the shared handler registry.
    /// Maps loaded instance id -> list of handler methods owned by that instance.
    /// Used by PluginManager::remove_plugin to clean up stale handlers.
    pub handler_owners: Option<Arc<Mutex<HashMap<String, Vec<String>>>>>,
    /// Async dispatch function that forwards an API call to this plugin via
    /// PluginManager::call_plugin_api.  Set in build_context_from_services.
    pub api_forward: Option<
        Arc<
            dyn Fn(
                    String,
                    Vec<serde_json::Value>,
                )
                    -> Pin<Box<dyn Future<Output = Result<serde_json::Value, String>> + Send>>
                + Send
                + Sync,
        >,
    >,
}

impl WitHostContext {
    /// Cancel every pending timer owned by `plugin`.
    ///
    /// Called when a plugin is unloaded or its Wasmtime instance is replaced,
    /// so callbacks cannot fire into a plugin that no longer exists.
    /// Returns the number of timers that were cancelled.
    pub fn abort_plugin_timers(&self, plugin: &str) -> usize {
        let mut registry = self
            .timers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(timers) = registry.remove(plugin) else {
            return 0;
        };
        let count = timers.len();
        for (_, handle) in timers {
            handle.abort();
        }
        count
    }
}

/// A registered plugin handler.
#[derive(Debug, Clone)]
pub struct RegisteredHandler {
    pub plugin_name: String,
    pub method: String,
    pub description: String,
    pub request_schema: Option<String>,
    pub response_schema: Option<String>,
}

/// Wraps server capabilities to implement WIT host traits.
pub struct WitPluginHost {
    pub(crate) ctx: Arc<WitHostContext>,
    pub(crate) plugin_name: String,
    /// Stable loaded-instance identity used for resource ownership/cleanup.
    pub(crate) instance_id: String,
}

impl WitPluginHost {
    pub fn new(ctx: Arc<WitHostContext>, plugin_name: String, instance_id: String) -> Self {
        Self {
            ctx,
            plugin_name,
            instance_id,
        }
    }

    pub fn name(&self) -> &str {
        &self.plugin_name
    }

    /// Remove registrations owned by this exact loaded instance. This is used
    /// during Wasmtime instance recovery so a fresh init can recreate handlers
    /// without colliding with stale registrations from the discarded instance.
    pub(crate) fn clear_instance_registrations(&self) {
        let Some(ref owners) = self.ctx.handler_owners else {
            return;
        };
        let methods = owners
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&self.instance_id));
        let Some(methods) = methods else {
            return;
        };
        if let Some(ref shared) = self.ctx.services_handlers {
            if let Ok(mut shared) = shared.lock() {
                for method in methods {
                    shared.remove(&format!("{}.{}", self.plugin_name, method));
                }
            }
        }
    }

    pub fn require_capability(&self, capability: &str) -> Result<(), String> {
        if self.ctx.capabilities.contains(capability) {
            Ok(())
        } else {
            Err(format!(
                "plugin '{}' lacks capability '{}'",
                self.plugin_name, capability
            ))
        }
    }

    #[cfg(feature = "wit-bindgen")]
    pub(crate) fn require_api_capability(
        &self,
        capability: &str,
    ) -> Result<(), crate::plugin_abi::wit_abi::phira::plugin::phira_types::ApiResult> {
        self.require_capability(capability)
            .map_err(crate::plugin_abi::wit_abi::phira::plugin::phira_types::ApiResult::Error)
    }

    /// Run an async fn synchronously with panic protection.
    ///
    /// Every WIT host method is sync, but most server operations are async.
    /// This helper takes an async closure that receives an `Arc<WitHostContext>`
    /// and blocks on it inside `catch_unwind`, so a panicking plugin call never
    /// takes down the host thread. Unlike the old `block_on_sync`, this does
    /// not require additional `futures::executor::block_on` inside the closure.
    pub(crate) fn block_on_async<T, F, Fut>(&self, f: F) -> Result<T, String>
    where
        F: FnOnce(Arc<WitHostContext>) -> Fut + Send,
        Fut: std::future::Future<Output = T> + Send,
        T: Send,
    {
        let ctx = Arc::clone(&self.ctx);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => handle.block_on(f(ctx)),
                Err(_) => futures::executor::block_on(f(ctx)),
            }
        }))
        .map_err(|_| "WIT host operation panicked — plugin disabled".to_string())
    }
}

/// Convert a serde_json::Value to a WIT JsonValue. Only available with wit-bindgen.
#[cfg(feature = "wit-bindgen")]
pub fn json_value_to_wit(
    value: &serde_json::Value,
) -> crate::plugin_abi::wit_abi::phira::plugin::phira_types::JsonValue {
    use crate::plugin_abi::wit_abi::phira::plugin::phira_types::JsonValue;
    match value {
        serde_json::Value::Null => JsonValue::Null,
        serde_json::Value::Bool(b) => JsonValue::Flag(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                JsonValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                JsonValue::Float(f)
            } else {
                JsonValue::Text(n.to_string())
            }
        }
        serde_json::Value::String(s) => JsonValue::Text(s.clone()),
        serde_json::Value::Array(arr) => {
            JsonValue::Array(serde_json::to_string(arr).unwrap_or_default())
        }
        serde_json::Value::Object(obj) => {
            JsonValue::Object(serde_json::to_string(obj).unwrap_or_default())
        }
    }
}

/// Convert a WIT JsonValue back to serde_json::Value. Only available with wit-bindgen.
#[cfg(feature = "wit-bindgen")]
pub fn wit_json_value_to_serde(
    value: &crate::plugin_abi::wit_abi::phira::plugin::phira_types::JsonValue,
) -> serde_json::Value {
    use crate::plugin_abi::wit_abi::phira::plugin::phira_types::JsonValue;
    match value {
        JsonValue::Null => serde_json::Value::Null,
        JsonValue::Flag(b) => serde_json::Value::Bool(*b),
        JsonValue::Integer(i) => serde_json::json!(*i),
        JsonValue::Float(f) => serde_json::json!(*f),
        JsonValue::Text(s) => serde_json::Value::String(s.clone()),
        JsonValue::Array(s) | JsonValue::Object(s) => {
            serde_json::from_str(s).unwrap_or(serde_json::Value::String(s.clone()))
        }
    }
}

/// Read an optional HTTP method argument while rejecting non-string values.
#[cfg(feature = "wit-bindgen")]
fn optional_method_arg(value: Option<&serde_json::Value>) -> Result<Option<String>, String> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(method)) => Ok(Some(method.clone())),
        Some(_) => Err("http.register_route method must be a string".to_string()),
    }
}

/// Normalize API arguments for plugin-scoped methods.
///
/// Both route registration methods accept a plugin name in their arguments. The
/// host overwrites it with the calling plugin's real identity so a plugin
/// cannot register a route or SSE stream under another plugin's name.
/// Only available with wit-bindgen.
#[cfg(feature = "wit-bindgen")]
pub(crate) fn normalize_plugin_scoped_api_args(
    method: &str,
    plugin_name: &str,
    args: Vec<serde_json::Value>,
) -> Result<Vec<serde_json::Value>, String> {
    match method {
        "http.register_route" => {
            let (path, method) = match args.first() {
                Some(serde_json::Value::Object(config)) => {
                    let path = config
                        .get("path")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| "path required".to_string())?;
                    let method = optional_method_arg(config.get("method"))?;
                    (path.to_string(), method)
                }
                Some(value) => {
                    let path = value.as_str().ok_or_else(|| "path required".to_string())?;
                    let method = optional_method_arg(args.get(2))?;
                    (path.to_string(), method)
                }
                None => return Err("path required".to_string()),
            };

            let mut normalized = vec![
                serde_json::Value::String(path),
                serde_json::Value::String(plugin_name.to_string()),
            ];
            if let Some(method) = method {
                normalized.push(serde_json::Value::String(method));
            }
            Ok(normalized)
        }
        "sse.register_stream" => {
            let config = args
                .first()
                .and_then(serde_json::Value::as_object)
                .ok_or_else(|| {
                    "sse.register_stream requires a json object with path/event_types".to_string()
                })?;
            let path = config
                .get("path")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "path required".to_string())?;
            let event_types = config
                .get("event_types")
                .cloned()
                .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
            Ok(vec![serde_json::json!({
                "path": path,
                "plugin": plugin_name,
                "event_types": event_types,
            })])
        }
        _ => Ok(args),
    }
}

#[cfg(all(test, feature = "wit-bindgen"))]
mod normalize_tests {
    use super::normalize_plugin_scoped_api_args;
    use serde_json::json;

    #[test]
    fn sse_registration_cannot_impersonate_another_plugin() {
        let args = normalize_plugin_scoped_api_args(
            "sse.register_stream",
            "real-plugin",
            vec![json!({
                "path": "/api/events",
                "plugin": "someone-else",
                "event_types": ["create_room"],
            })],
        )
        .expect("sse registration args should normalize");

        assert_eq!(args[0]["plugin"], json!("real-plugin"));
        assert_eq!(args[0]["path"], json!("/api/events"));
        assert_eq!(args[0]["event_types"], json!(["create_room"]));
    }

    #[test]
    fn http_registration_forces_the_caller_identity() {
        let args = normalize_plugin_scoped_api_args(
            "http.register_route",
            "real-plugin",
            vec![json!({"path": "/api/x", "plugin": "someone-else"})],
        )
        .expect("http registration args should normalize");

        assert_eq!(args[0], json!("/api/x"));
        assert_eq!(args[1], json!("real-plugin"));
    }

    #[test]
    fn http_registration_preserves_the_requested_method() {
        let args = normalize_plugin_scoped_api_args(
            "http.register_route",
            "real-plugin",
            vec![json!({
                "path": "/api/x",
                "method": "post",
                "plugin": "someone-else",
            })],
        )
        .expect("http registration args should normalize");

        assert_eq!(args[0], json!("/api/x"));
        assert_eq!(args[1], json!("real-plugin"));
        assert_eq!(args[2], json!("post"));
    }

    #[test]
    fn http_registration_keeps_legacy_array_method() {
        let args = normalize_plugin_scoped_api_args(
            "http.register_route",
            "real-plugin",
            vec![json!("/api/y"), json!("someone-else"), json!("GET")],
        )
        .expect("legacy array registration should normalize");

        assert_eq!(
            args,
            vec![json!("/api/y"), json!("real-plugin"), json!("GET")]
        );
    }

    #[test]
    fn http_registration_rejects_non_string_method() {
        assert!(normalize_plugin_scoped_api_args(
            "http.register_route",
            "p",
            vec![json!({"path": "/api/x", "method": 42})],
        )
        .is_err());
    }

    #[test]
    fn sse_registration_requires_an_object() {
        assert!(normalize_plugin_scoped_api_args(
            "sse.register_stream",
            "p",
            vec![json!("not-an-object")],
        )
        .is_err());
    }
}

#[cfg(all(test, feature = "wit-bindgen"))]
mod timer_tests {
    use super::*;
    use crate::plugin_abi::wit_abi::phira::plugin::phira_timer::Host as TimerHost;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn context(fired: Arc<AtomicUsize>) -> Arc<WitHostContext> {
        let extensions = Arc::new(crate::extensions::ExtensionManager::new_in_memory());
        Arc::new(WitHostContext {
            state_query: api::ServerStateQuery::new(|_, _| Err("unused in timer test".into())),
            extensions: Arc::clone(&extensions),
            room_commands: Arc::new(crate::room_actor::RoomCommandGateway::new()),
            ban_manager: Arc::new(crate::ban::BanManager::new(extensions)),
            event_bus: Arc::new(crate::event_bus::EventBus::new(64)),
            capabilities: Arc::new(crate::wasm_host_helpers::default_capabilities()),
            node_key: Arc::new(crate::crypto::NodeKey::from_secret(b"timer-test")),
            timers: Arc::new(Mutex::new(HashMap::new())),
            send_chat: None,
            timer_callback: Some(Arc::new(move |_plugin, _timer| {
                fired.fetch_add(1, Ordering::SeqCst);
            })),
            http_timeout_secs: 5,
            http_max_body: 1024,
            http_allow_private_network: false,
            tcp: None,
            tcp_callback: None,
            room_state_query: None,
            api_handlers: Arc::new(Mutex::new(HashMap::new())),
            services_handlers: None,
            handler_owners: None,
            api_forward: None,
        })
    }

    fn set_timer(host: &mut WitPluginHost, delay_ms: u64, timer_id: &str) {
        TimerHost::set_timer(host, delay_ms, timer_id.to_string()).expect("set_timer");
    }

    #[tokio::test]
    async fn timer_fires_when_not_aborted() {
        let fired = Arc::new(AtomicUsize::new(0));
        let ctx = context(Arc::clone(&fired));
        let mut host = WitPluginHost::new(ctx, "timer-plugin".into(), "timer-plugin@1".into());

        set_timer(&mut host, 20, "quick");
        tokio::time::sleep(Duration::from_millis(400)).await;

        assert_eq!(
            fired.load(Ordering::SeqCst),
            1,
            "positive control: an unaborted timer must still fire"
        );
    }

    #[tokio::test]
    async fn unload_aborts_pending_timers() {
        let fired = Arc::new(AtomicUsize::new(0));
        let ctx = context(Arc::clone(&fired));
        let mut host =
            WitPluginHost::new(ctx.clone(), "timer-plugin".into(), "timer-plugin@1".into());

        set_timer(&mut host, 50, "pending");
        assert_eq!(
            ctx.timers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get("timer-plugin")
                .map(HashMap::len),
            Some(1),
            "timer must be registered before the unload"
        );

        assert_eq!(ctx.abort_plugin_timers("timer-plugin"), 1);
        tokio::time::sleep(Duration::from_millis(250)).await;

        assert_eq!(
            fired.load(Ordering::SeqCst),
            0,
            "a timer cancelled during unload must not call back"
        );
    }

    #[tokio::test]
    async fn abort_only_targets_the_named_plugin() {
        let fired = Arc::new(AtomicUsize::new(0));
        let ctx = context(Arc::clone(&fired));
        let mut host =
            WitPluginHost::new(ctx.clone(), "timer-plugin".into(), "timer-plugin@1".into());

        set_timer(&mut host, 20, "other-plugin-timer");
        // Simulate a registry entry owned by another plugin.
        ctx.timers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert("other-plugin".to_string(), HashMap::new());

        assert_eq!(ctx.abort_plugin_timers("timer-plugin"), 1);
        assert_eq!(ctx.abort_plugin_timers("other-plugin"), 0);
        tokio::time::sleep(Duration::from_millis(250)).await;

        assert_eq!(
            fired.load(Ordering::SeqCst),
            0,
            "the cancelled timer must stay cancelled"
        );
    }
}
