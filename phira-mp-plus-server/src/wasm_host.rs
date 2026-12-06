//! WASM plugin host runtime — WIT/component-model only.
//!
//! JSON bridge ABI (phira_init, phira_get_info, phira_cleanup, phira_on_event,
//! phira_on_api) has been removed. All plugins must be WIT components targeting
//! the phira-plugin-v3 world.
//!
//! Guest exports (expected from every WIT plugin):
//! - `init() -> result<_, string>`
//! - `get-info() -> plugin-info`
//! - `cleanup()`
//! - `on-event(event: plugin-event) -> result<bool, string>`
//! - `on-api(method: string, args: list<json-value>) -> api-result`

#![allow(clippy::type_complexity)]

use crate::extensions::ExtensionManager;
use crate::plugin::{CliCommand, PluginEvent, PluginInfo, WasmRuntimeConfig};
use phira_mp_plus_server_api as api;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

// ── Shared host services (used by WitPluginComponent) ──

pub struct WasmPluginServices {
    pub capabilities: Mutex<HashMap<String, Vec<String>>>,
    pub extensions: Arc<ExtensionManager>,
    pub server_state: Mutex<Option<Weak<crate::server::PlusServerState>>>,
    /// Shared with PluginManager — do not write separately.
    pub api_handlers: Arc<Mutex<HashMap<String, api::PluginApiHandler>>>,
    /// Shared with PluginManager — do not write separately.
    pub cli_commands: Arc<Mutex<HashMap<String, CliCommand>>>,
    /// HTTP handle set by PluginManager::set_http_handle. Used by WIT host API.
    pub http_handle: Mutex<Option<api::HttpHandle>>,
    /// WASM-only: state query set by PluginManager::set_default_state.
    pub state_query: Mutex<Option<api::ServerStateQuery>>,
    /// WASM-only: chat callback set by PluginManager::set_send_chat.
    pub send_chat: Mutex<Option<Arc<dyn Fn(i32, String) + Send + Sync>>>,
    /// TCP event callback shared with PluginTcpActor. Dispatches
    /// tcp:accept / tcp:receive / tcp:disconnect / tcp:error events
    /// to the owning plugin via call_plugin_api.
    pub tcp_callback: Mutex<
        Option<
            Arc<
                dyn Fn(String, serde_json::Value) -> Pin<Box<dyn Future<Output = ()> + Send>>
                    + Send
                    + Sync,
            >,
        >,
    >,
    /// Tracks which handler methods each plugin has registered.
    /// Shared with PluginManager — do not write separately.
    pub handler_owners: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// Plugin-owned timers (plugin name → timer id → task).
    ///
    /// Shared across loaded instances so `PluginManager::remove_plugin` can
    /// cancel timers even when the plugin host lock is busy (for example while
    /// a timed-out guest call is still unwinding).
    timers: Arc<Mutex<HashMap<String, HashMap<String, tokio::task::JoinHandle<()>>>>>,
}

impl WasmPluginServices {
    pub fn new(
        extensions: Arc<ExtensionManager>,
        cli_commands: Arc<Mutex<HashMap<String, CliCommand>>>,
        api_handlers: Arc<Mutex<HashMap<String, api::PluginApiHandler>>>,
        handler_owners: Arc<Mutex<HashMap<String, Vec<String>>>>,
    ) -> Self {
        Self {
            capabilities: Mutex::new(HashMap::new()),
            extensions,
            server_state: Mutex::new(None),
            api_handlers,
            cli_commands,
            http_handle: Mutex::new(None),
            state_query: Mutex::new(None),
            send_chat: Mutex::new(None),
            tcp_callback: Mutex::new(None),
            handler_owners,
            timers: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Cancel every pending timer owned by `plugin`.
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

    /// Cancel every pending plugin timer (full cleanup / reload).
    pub fn abort_all_timers(&self) -> usize {
        let mut registry = self
            .timers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count: usize = registry.values().map(HashMap::len).sum();
        for (_, timers) in registry.drain() {
            for (_, handle) in timers {
                handle.abort();
            }
        }
        count
    }

    pub fn set_capabilities(&self, plugin: &str, caps: Vec<String>) {
        if let Ok(mut map) = self.capabilities.lock() {
            map.insert(plugin.to_string(), caps);
        }
    }

    pub fn remove_capabilities(&self, plugin: &str) {
        if let Ok(mut map) = self.capabilities.lock() {
            map.remove(plugin);
        }
    }

    pub fn clear_dynamic_registrations(&self) {
        if let Ok(mut cmds) = self.cli_commands.lock() {
            cmds.clear();
        }
        if let Ok(mut api) = self.api_handlers.lock() {
            api.clear();
        }
        self.abort_all_timers();
    }

    pub fn register_plugin_runtime(&self, _name: &str) {
        // Runtime diagnostics automatically available via WIT host.
    }

    pub fn set_server_state(&self, state: &Weak<crate::server::PlusServerState>) {
        if let Ok(mut s) = self.server_state.lock() {
            *s = Some(state.clone());
        }
    }

    pub fn set_tcp_callback(
        &self,
        cb: Arc<
            dyn Fn(String, serde_json::Value) -> Pin<Box<dyn Future<Output = ()> + Send>>
                + Send
                + Sync,
        >,
    ) {
        if let Ok(mut guard) = self.tcp_callback.lock() {
            *guard = Some(cb);
        }
    }
}

// ════════════════════════════════════════════════════════════════════
// WIT / Component-model host types
// ════════════════════════════════════════════════════════════════════

/// Per-instance state carried in the wasmtime Store for WIT components.
#[cfg(feature = "wit-bindgen")]
pub struct WitHostState {
    pub host: crate::wit_host::WitPluginHost,
    pub limits: wasmtime::StoreLimits,
}

/// WIT component model plugin instance.
/// Wraps a compiled component and its store, providing lifecycle API.
#[cfg(feature = "wit-bindgen")]
pub struct WitPluginComponent {
    engine: wasmtime::Engine,
    component_definition: wasmtime::component::Component,
    linker: wasmtime::component::Linker<WitHostState>,
    context: Arc<crate::wit_host::WitHostContext>,
    max_memory_bytes: usize,
    instance_id: String,
    store: wasmtime::Store<WitHostState>,
    component: crate::plugin_abi::wit_abi::PhiraPluginV3,
    pub info: PluginInfo,
    pub plugin_name: String,
    pub initialized: bool,
    fuel_per_call: u64,
}

#[cfg(feature = "wit-bindgen")]
impl WitPluginComponent {
    /// Create a WitHostContext from services that have server_state set.
    fn build_context_from_services(
        services: &Arc<WasmPluginServices>,
        plugin_name: &str,
        instance_id: &str,
    ) -> Result<Arc<crate::wit_host::WitHostContext>, String> {
        let state_ref = services
            .server_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let server = state_ref
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or_else(|| {
                "server state not available — set via PluginManager::set_server_state".to_string()
            })?;
        drop(state_ref);

        let capabilities = services
            .capabilities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance_id)
            .cloned()
            .unwrap_or_else(|| {
                crate::wasm_host_helpers::default_capabilities()
                    .into_iter()
                    .collect()
            });
        let capabilities = Arc::new(
            capabilities
                .into_iter()
                .collect::<std::collections::HashSet<_>>(),
        );
        let query_capabilities = Arc::clone(&capabilities);
        let query_state = Arc::clone(&server);
        let plugin = plugin_name.to_string();
        let state_query = api::ServerStateQuery::new(
            move |method: &str, args: &[serde_json::Value]| {
                if let Some(required) = crate::wasm_host_helpers::required_capability(method) {
                    if !query_capabilities.contains(required) {
                        return Err(format!(
                        "plugin '{plugin}' lacks capability '{required}' required by method '{method}'"
                    ));
                    }
                }
                crate::server::query::server_state_query_inner(&query_state, method, args)
            },
        );
        let send_chat = services
            .send_chat
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let tcp_callback = services
            .tcp_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let plugin_manager = Arc::clone(&server.plugin_manager);
        let forward_plugin = plugin_name.to_string();
        let api_forward: Arc<
            dyn Fn(
                    String,
                    Vec<serde_json::Value>,
                )
                    -> Pin<Box<dyn Future<Output = Result<serde_json::Value, String>> + Send>>
                + Send
                + Sync,
        > = Arc::new(move |method, args| {
            let pm = Arc::clone(&plugin_manager);
            let fp = forward_plugin.clone();
            Box::pin(async move { pm.call_plugin_api(&fp, &method, args).await })
        });

        Ok(Arc::new(crate::wit_host::WitHostContext {
            state_query,
            extensions: Arc::clone(&services.extensions),
            ban_manager: Arc::clone(&server.ban_manager),
            event_bus: Arc::clone(&server.event_bus),
            capabilities,
            send_chat,
            http_timeout_secs: server.config.wasm_runtime.http_timeout_secs,
            http_max_body: server.config.wasm_runtime.max_http_response_bytes,
            http_allow_private_network: server.config.wasm_runtime.allow_private_network,
            node_key: Arc::new(crate::crypto::NodeKey::from_secret(
                &phira_mp_common::generate_secret_key("node_key", 32)
                    .map_err(|e| format!("node key derivation: {e}"))?,
            )),
            timers: Arc::clone(&services.timers),
            timer_callback: Some({
                // Production wiring: a fired timer becomes an async
                // `on_api("timer:fired", timer_id)` call into the owning
                // plugin. Previously the callback was `None`, so `set_timer`
                // spawned tasks that could never deliver anything.
                let pm = Arc::clone(&server.plugin_manager);
                Arc::new(move |plugin: String, timer_id: String| {
                    let pm = Arc::clone(&pm);
                    tokio::spawn(async move {
                        if let Err(error) = pm
                            .call_plugin_api(
                                &plugin,
                                "timer:fired",
                                vec![serde_json::json!(timer_id)],
                            )
                            .await
                        {
                            tracing::debug!(plugin = %plugin, %error, "timer dispatch failed");
                        }
                    });
                })
            }),
            tcp: server.plugin_tcp_tx.clone(),
            tcp_callback,
            room_state_query: None, // Replaced by direct state_query.call() in phira-room-state
            api_handlers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            services_handlers: Some(Arc::clone(&services.api_handlers)),
            handler_owners: Some(Arc::clone(&services.handler_owners)),
            api_forward: Some(api_forward),
        }))
    }

    /// Create a new WIT component plugin from raw WASM bytes.
    ///
    /// Requires `WasmPluginServices` with `server_state` set. The state-query
    /// closure is built per plugin and enforces that plugin's capability set.
    /// Tests should use `new_with_ctx` instead.
    pub fn new(
        wasm_bytes: &[u8],
        plugin_name: String,
        services: Arc<WasmPluginServices>,
        runtime: WasmRuntimeConfig,
        instance_id: String,
    ) -> Result<Self, String> {
        use crate::plugin_abi::wit_abi;
        let mut engine_config = wasmtime::Config::new();
        engine_config.wasm_component_model(true);
        engine_config.wasm_bulk_memory(true);
        engine_config.wasm_multi_value(true);
        engine_config.wasm_backtrace(true);
        // The wall-clock deadline is enforced by incrementing the engine
        // epoch from the async timeout path. Without this flag Wasmtime does
        // not emit epoch checks, so a timed-out call would keep running.
        engine_config.epoch_interruption(true);
        engine_config.consume_fuel(runtime.fuel_per_call > 0);
        engine_config.max_wasm_stack(runtime.max_stack_bytes.max(64 * 1024));
        let engine =
            wasmtime::Engine::new(&engine_config).map_err(|e| format!("engine creation: {e}"))?;
        let component = wasmtime::component::Component::new(&engine, wasm_bytes)
            .map_err(|e| format!("component compile: {e}"))?;
        let mut linker = wasmtime::component::Linker::<WitHostState>::new(&engine);
        wit_abi::PhiraPluginV3::add_to_linker::<
            WitHostState,
            wasmtime::component::HasSelf<crate::wit_host::WitPluginHost>,
        >(&mut linker, |state: &mut WitHostState| &mut state.host)
        .map_err(|e| format!("linker setup: {e}"))?;
        let ctx = Self::build_context_from_services(&services, &plugin_name, &instance_id)?;
        Self::new_with_context(
            engine,
            component,
            linker,
            ctx,
            plugin_name,
            runtime,
            instance_id,
        )
    }

    /// Create a WIT component from raw bytes with a pre-built host context.
    ///
    /// Tests that don't have a running server can construct a
    /// `WitHostContext` directly (or use a mock `ServerStateQuery`)
    /// and pass it here.  The engine and linker are set up internally.
    pub fn from_bytes_ctx(
        wasm_bytes: &[u8],
        plugin_name: String,
        ctx: Arc<crate::wit_host::WitHostContext>,
        runtime: WasmRuntimeConfig,
    ) -> Result<Self, String> {
        use crate::plugin_abi::wit_abi;
        let mut engine_config = wasmtime::Config::new();
        engine_config.wasm_component_model(true);
        engine_config.wasm_bulk_memory(true);
        engine_config.wasm_multi_value(true);
        engine_config.wasm_backtrace(true);
        // The wall-clock deadline is enforced by incrementing the engine
        // epoch from the async timeout path. Without this flag Wasmtime does
        // not emit epoch checks, so a timed-out call would keep running.
        engine_config.epoch_interruption(true);
        engine_config.consume_fuel(runtime.fuel_per_call > 0);
        engine_config.max_wasm_stack(runtime.max_stack_bytes.max(64 * 1024));
        let engine =
            wasmtime::Engine::new(&engine_config).map_err(|e| format!("engine creation: {e}"))?;
        let component = wasmtime::component::Component::new(&engine, wasm_bytes)
            .map_err(|e| format!("component compile: {e}"))?;
        let mut linker = wasmtime::component::Linker::<WitHostState>::new(&engine);
        wit_abi::PhiraPluginV3::add_to_linker::<
            WitHostState,
            wasmtime::component::HasSelf<crate::wit_host::WitPluginHost>,
        >(&mut linker, |state: &mut WitHostState| &mut state.host)
        .map_err(|e| format!("linker setup: {e}"))?;
        let instance_id = plugin_name.clone();
        Self::new_with_context(
            engine,
            component,
            linker,
            ctx,
            plugin_name,
            runtime,
            instance_id,
        )
    }

    /// Create a WIT component from pre-compiled engine/component/linker
    /// and a pre-built host context.  Used by `new()` and by tests that
    /// supply their own context.
    #[allow(clippy::too_many_arguments)]
    fn new_with_context(
        engine: wasmtime::Engine,
        component: wasmtime::component::Component,
        linker: wasmtime::component::Linker<WitHostState>,
        ctx: Arc<crate::wit_host::WitHostContext>,
        plugin_name: String,
        runtime: WasmRuntimeConfig,
        instance_id: String,
    ) -> Result<Self, String> {
        use crate::plugin_abi::wit_abi as wit;
        let host_instance_id = instance_id.clone();
        let host =
            crate::wit_host::WitPluginHost::new(ctx.clone(), plugin_name.clone(), instance_id);
        let memory_bytes = runtime.max_memory_mb.max(1).saturating_mul(1024 * 1024);
        // `memory_size` is per memory, so a large `memories` count multiplies
        // the real cap. A component plugin needs one memory per core module it
        // instantiates; a handful is generous, while 128 allowed 128x.
        let limits = wasmtime::StoreLimitsBuilder::new()
            .memory_size(memory_bytes)
            .instances(8)
            .memories(4)
            .tables(16)
            .trap_on_grow_failure(true)
            .build();
        let host_state = WitHostState { host, limits };
        let mut store = wasmtime::Store::new(&engine, host_state);
        store.limiter(|state| &mut state.limits);
        // Arm one epoch tick. Every guest call re-arms this in
        // `prepare_call`; the constructor must arm it before link-time
        // instantiation runs any guest start function.
        store.set_epoch_deadline(1);
        if runtime.fuel_per_call > 0 {
            store
                .set_fuel(runtime.fuel_per_call)
                .map_err(|e| format!("set initial plugin fuel: {e}"))?;
        }
        let instance = linker
            .instantiate(&mut store, &component)
            .map_err(|e| format!("instantiate component: {e}"))?;
        let component_handle = wit::PhiraPluginV3::new(&mut store, &instance)
            .map_err(|e| format!("get component handle: {e}"))?;
        let info = PluginInfo::new(
            plugin_name.clone(),
            "0.1.0",
            "unknown",
            "WIT component plugin",
        );
        Ok(Self {
            engine,
            component_definition: component,
            linker,
            context: ctx,
            max_memory_bytes: memory_bytes,
            instance_id: host_instance_id,
            store,
            component: component_handle,
            info,
            plugin_name,
            initialized: false,
            fuel_per_call: runtime.fuel_per_call,
        })
    }

    /// Discard the current Store/instance pair and create a completely new
    /// component instance from the same compiled component. Wasmtime component
    /// instances are tied to their Store; once a Store reports an instance-entry
    /// failure, retaining the old generated handle is unsafe.
    fn recreate_instance(&mut self) -> Result<(), String> {
        use crate::plugin_abi::wit_abi as wit;
        // The old component may have registered host handlers before becoming
        // corrupted. Remove only this generation's registrations before the
        // replacement is initialized; never clear another plugin's handlers.
        let old_host = crate::wit_host::WitPluginHost::new(
            Arc::clone(&self.context),
            self.plugin_name.clone(),
            self.instance_id.clone(),
        );
        old_host.clear_instance_registrations();
        // A discarded instance must not keep firing timers into the server.
        self.context.abort_plugin_timers(&self.plugin_name);
        let host = crate::wit_host::WitPluginHost::new(
            Arc::clone(&self.context),
            self.plugin_name.clone(),
            self.instance_id.clone(),
        );
        // Same per-memory multiplication as the component constructor: keep
        // the number of core instances/memories small so `memory_size` is a
        // real total bound rather than a 128x allowance.
        let limits = wasmtime::StoreLimitsBuilder::new()
            .memory_size(self.max_memory_bytes)
            .instances(8)
            .memories(4)
            .tables(16)
            .trap_on_grow_failure(true)
            .build();
        let host_state = WitHostState { host, limits };
        let mut store = wasmtime::Store::new(&self.engine, host_state);
        store.limiter(|state| &mut state.limits);
        store.set_epoch_deadline(1);
        if self.fuel_per_call > 0 {
            store
                .set_fuel(self.fuel_per_call)
                .map_err(|e| format!("set recovered plugin fuel: {e}"))?;
        }
        let instance = self
            .linker
            .instantiate(&mut store, &self.component_definition)
            .map_err(|e| format!("recreate component instance: {e}"))?;
        let component = wit::PhiraPluginV3::new(&mut store, &instance)
            .map_err(|e| format!("recreate component handle: {e}"))?;
        // Drop the old generated handle while its old Store is still alive;
        // only then replace the Store.  The new handle is already bound to the
        // freshly-created Store above.
        self.component = component;
        self.store = store;
        self.initialized = false;
        Ok(())
    }

    fn is_instance_corruption(error: &str) -> bool {
        error.contains("cannot enter component instance") || error.contains("cannot enter instance")
    }

    fn call_init_once(&mut self) -> Result<(), String> {
        self.prepare_call()?;
        let result = self
            .component
            .call_init(&mut self.store)
            .map_err(|e| format!("component init trap: {e}"))?;
        result.map_err(|e| format!("component init returned error: {e}"))?;
        self.prepare_call()?;
        let reported = self
            .component
            .call_get_info(&mut self.store)
            .map_err(|e| format!("component get-info trap: {e}"))?;
        self.info = PluginInfo::new(
            reported.name,
            reported.version,
            reported.author,
            reported.description,
        );
        self.initialized = true;
        Ok(())
    }

    fn prepare_call(&mut self) -> Result<(), String> {
        if self.fuel_per_call > 0 {
            self.store
                .set_fuel(self.fuel_per_call)
                .map_err(|e| format!("reset plugin fuel: {e}"))?;
        }
        // Each call gets its own epoch deadline. A timeout increments the
        // engine epoch, so the guest traps at the next epoch check instead of
        // running to completion after the caller has already given up.
        self.store.set_epoch_deadline(1);
        Ok(())
    }

    pub fn call_init(&mut self) -> Result<(), String> {
        tracing::info!(plugin = %self.info.name, "call_init");
        match self.call_init_once() {
            Ok(()) => Ok(()),
            Err(error) if Self::is_instance_corruption(&error) => {
                tracing::warn!(plugin = %self.info.name, %error, "discarding corrupted Wasmtime component instance");
                self.recreate_instance()?;
                self.call_init_once()
            }
            Err(error) => Err(error),
        }
    }

    pub fn call_cleanup(&mut self) {
        if !self.initialized {
            return;
        }
        if self.prepare_call().is_ok() {
            let _ = self.component.call_cleanup(&mut self.store);
        }
        self.initialized = false;
    }

    /// Cancel every timer this component registered.
    ///
    /// Called on unload/reload before the component is dropped so delayed
    /// callbacks cannot target a dead plugin instance.
    pub fn abort_timers(&self) -> usize {
        self.context.abort_plugin_timers(&self.plugin_name)
    }

    /// Lock-free interrupt handle backed by the Wasmtime engine epoch.
    ///
    /// Incrementing the epoch makes the guest trap at its next epoch check.
    /// Safe to call while another thread is inside a guest call.
    pub fn interrupt_handle(&self) -> crate::plugin::PluginInterruptHandle {
        let engine = self.engine.clone();
        crate::plugin::PluginInterruptHandle::new(move || engine.increment_epoch())
    }

    pub fn call_on_event(&mut self, event: &PluginEvent) -> Result<i32, String> {
        self.prepare_call()?;
        use crate::plugin_abi::wit_abi::phira::plugin::phira_events as wit_events;
        let wit_event = match event {
            PluginEvent::UserConnect {
                user_id,
                user_name,
                user_ip,
            } => wit_events::PluginEvent::UserConnect(wit_events::UserConnectInfo {
                user_id: *user_id as u32,
                user_name: user_name.clone(),
                user_ip: user_ip.clone(),
            }),
            PluginEvent::UserDisconnect { user_id, user_name } => {
                wit_events::PluginEvent::UserDisconnect(wit_events::UserDisconnectInfo {
                    user_id: *user_id as u32,
                    user_name: user_name.clone(),
                })
            }
            PluginEvent::RoomCreate { user_id, room_id } => {
                wit_events::PluginEvent::RoomCreate(wit_events::RoomUserEvent {
                    user_id: *user_id as u32,
                    room_id: room_id.clone(),
                })
            }
            PluginEvent::RoomJoin {
                user_id,
                room_id,
                is_monitor,
            } => wit_events::PluginEvent::RoomJoin(wit_events::RoomJoinInfo {
                user_id: *user_id as u32,
                room_id: room_id.clone(),
                is_monitor: *is_monitor,
            }),
            PluginEvent::RoomLeave { user_id, room_id } => {
                wit_events::PluginEvent::RoomLeave(wit_events::RoomUserEvent {
                    user_id: *user_id as u32,
                    room_id: room_id.clone(),
                })
            }
            PluginEvent::RoomModify {
                user_id,
                room_id,
                data,
            } => wit_events::PluginEvent::RoomModify(wit_events::RoomModifyInfo {
                user_id: *user_id as u32,
                room_id: room_id.clone(),
                data: data.clone(),
            }),
            PluginEvent::GameStart { user_id, room_id } => {
                wit_events::PluginEvent::GameStart(wit_events::RoomUserEvent {
                    user_id: *user_id as u32,
                    room_id: room_id.clone(),
                })
            }
            PluginEvent::GameEnd {
                user_id,
                user_name,
                room_id,
                score,
                accuracy,
                perfect,
                good,
                bad,
                miss,
                max_combo,
                full_combo,
            } => wit_events::PluginEvent::GameEnd(wit_events::GameEndInfo {
                user_id: *user_id as u32,
                room_id: room_id.clone(),
                game_result: wit_events::GameEndRecord {
                    user_id: *user_id as u32,
                    user_name: user_name.clone(),
                    score: *score as u32,
                    accuracy: *accuracy,
                    perfect: *perfect as u32,
                    good: *good as u32,
                    bad: *bad as u32,
                    miss: *miss as u32,
                    max_combo: *max_combo as u32,
                    full_combo: *full_combo,
                },
            }),
            PluginEvent::PlayerTouches {
                user_id,
                room_id,
                data,
            } => {
                let wit_points: Vec<wit_events::TouchEventPoint> = data
                    .iter()
                    .map(|p| wit_events::TouchEventPoint {
                        time: p.time,
                        finger: p.finger as u32,
                        x: p.x,
                        y: p.y,
                    })
                    .collect();
                wit_events::PluginEvent::PlayerTouches(wit_events::PlayerTouchesInfo {
                    user_id: *user_id as u32,
                    room_id: room_id.clone(),
                    data: wit_points,
                })
            }
            PluginEvent::PlayerJudges {
                user_id,
                room_id,
                data,
            } => {
                let wit_items: Vec<wit_events::JudgeEventItem> = data
                    .iter()
                    .map(|j| wit_events::JudgeEventItem {
                        time: j.time,
                        line_id: j.line_id,
                        note_id: j.note_id,
                        judgement: j.judgement.clone(),
                    })
                    .collect();
                wit_events::PluginEvent::PlayerJudges(wit_events::PlayerJudgesInfo {
                    user_id: *user_id as u32,
                    room_id: room_id.clone(),
                    data: wit_items,
                })
            }
            PluginEvent::RoundComplete {
                room_id,
                chart_id,
                chart_name,
            } => wit_events::PluginEvent::RoundComplete(wit_events::RoundCompleteInfo {
                room_id: room_id.clone(),
                chart_id: *chart_id as u32,
                chart_name: chart_name.clone(),
            }),
            // `PluginEvent` is non-exhaustive so the server can add events
            // without breaking the public API. A host that does not know an
            // event cannot translate it to the WIT ABI; fail loudly instead of
            // silently dropping it.
            other => {
                return Err(format!(
                    "plugin event '{}' is not supported by this ABI",
                    other.kind()
                ));
            }
        };
        let result = match self.component.call_on_event(&mut self.store, &wit_event) {
            Ok(result) => result,
            Err(error) if Self::is_instance_corruption(&error.to_string()) => {
                let error = error.to_string();
                tracing::warn!(plugin = %self.info.name, %error, "recovering Wasmtime instance after on_event failure");
                self.recreate_instance()?;
                self.call_init_once()?;
                self.component
                    .call_on_event(&mut self.store, &wit_event)
                    .map_err(|e| format!("component on_event after instance recovery: {e}"))?
            }
            Err(e) => return Err(format!("component on_event: {e}")),
        };
        match result {
            Ok(handled) => Ok(if handled { 1 } else { 0 }),
            Err(e) => Err(format!("component on_event returned error: {e}")),
        }
    }

    pub fn call_api(
        &mut self,
        method: &str,
        args: &[serde_json::Value],
    ) -> Result<serde_json::Value, String> {
        self.prepare_call()?;
        use crate::plugin_abi::wit_abi::phira::plugin::phira_types as types;
        let wit_args: Vec<types::JsonValue> = args
            .iter()
            .map(|v| crate::wit_host::json_value_to_wit(v))
            .collect();
        let result = match self
            .component
            .call_on_api(&mut self.store, method, &wit_args)
        {
            Ok(result) => result,
            Err(error) if Self::is_instance_corruption(&error.to_string()) => {
                let error = error.to_string();
                tracing::warn!(plugin = %self.info.name, %error, "recovering Wasmtime instance after on_api failure");
                self.recreate_instance()?;
                self.call_init_once()?;
                self.component
                    .call_on_api(&mut self.store, method, &wit_args)
                    .map_err(|e| format!("component on_api after instance recovery: {e}"))?
            }
            Err(e) => return Err(format!("component on_api: {e}")),
        };
        match result {
            types::ApiResult::Ok(value) => Ok(crate::wit_host::wit_json_value_to_serde(&value)),
            types::ApiResult::Error(e) => Err(e),
        }
    }
}

#[cfg(feature = "wit-bindgen")]
impl Drop for WitPluginComponent {
    fn drop(&mut self) {
        self.call_cleanup();
        self.abort_timers();
    }
}

// ── Tests ──

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm_host_helpers;

    #[test]
    fn default_capabilities_are_least_privilege() {
        let caps = wasm_host_helpers::default_capabilities();
        assert!(caps.contains("state.read"));
        assert!(caps.contains("send"));
        assert!(!caps.contains("admin"));
        assert!(!caps.contains("room.manage"));
        assert!(!caps.contains("http"));
    }

    #[test]
    fn identifiers_are_restricted() {
        assert!(wasm_host_helpers::validate_identifier("").is_err());
        assert!(wasm_host_helpers::validate_identifier("hello world").is_err());
        assert!(wasm_host_helpers::validate_identifier("valid-name.v2").is_ok());
    }

    #[tokio::test]
    async fn services_unload_aborts_registered_timers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let services = WasmPluginServices::new(
            Arc::new(crate::extensions::ExtensionManager::new_in_memory()),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
        );
        let fired = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&fired);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            counter.fetch_add(1, Ordering::SeqCst);
        });
        services
            .timers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                "unload-me".to_string(),
                HashMap::from([("t".to_string(), handle)]),
            );

        assert_eq!(services.abort_plugin_timers("unload-me"), 1);
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        assert_eq!(fired.load(Ordering::SeqCst), 0);
        assert!(services
            .timers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty());
    }

    // ── WASM component integration tests ──────────────────────────

    fn wasm_fixture_path() -> std::path::PathBuf {
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        manifest.join("tests/test-plugin.component.wasm")
    }

    #[allow(dead_code)]
    fn load_wasm_bytes() -> Vec<u8> {
        std::fs::read(wasm_fixture_path())
            .expect("test-plugin.component.wasm not found — run `make` in tests/test-plugin/")
    }

    #[allow(dead_code)]
    fn mock_host_context() -> Arc<crate::wit_host::WitHostContext> {
        let raw_query = |method: &str, _args: &[serde_json::Value]| {
            Err(format!("mock: no handler for {method}"))
        };
        // Wrap the raw query with capability enforcement so tests verify
        // that methods requiring admin/room.manage are blocked.
        let state_query = phira_mp_plus_server_api::ServerStateQuery::new(
            move |method: &str, args: &[serde_json::Value]| {
                if let Some(required) = crate::wasm_host_helpers::required_capability(method) {
                    let defaults = crate::wasm_host_helpers::default_capabilities();
                    if !defaults.contains(required) {
                        return Err(format!(
                        "method '{method}' requires capability '{required}', which is not in default capabilities"
                    ));
                    }
                }
                raw_query(method, args)
            },
        );
        let extensions = Arc::new(crate::extensions::ExtensionManager::new_in_memory());
        Arc::new(crate::wit_host::WitHostContext {
            state_query,
            extensions: Arc::clone(&extensions),
            ban_manager: Arc::new(crate::ban::BanManager::new(extensions)),
            event_bus: Arc::new(crate::event_bus::EventBus::new(1024)),
            capabilities: Arc::new(crate::wasm_host_helpers::default_capabilities()),
            send_chat: None,
            http_timeout_secs: 10,
            http_max_body: 1024 * 1024,
            http_allow_private_network: false,
            node_key: Arc::new(crate::crypto::NodeKey::from_secret(b"test-node-key")),
            timers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            timer_callback: None,
            tcp: None,
            tcp_callback: None,
            room_state_query: None,
            api_handlers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            services_handlers: None,
            handler_owners: None,
            api_forward: None,
        })
    }

    /// Non-panicking version for tests that may run with outdated WIT fixtures.
    #[allow(dead_code)]
    fn try_load_component() -> Result<WitPluginComponent, String> {
        let bytes = load_wasm_bytes();
        let ctx = mock_host_context();
        WitPluginComponent::from_bytes_ctx(
            &bytes,
            "test-plugin".into(),
            ctx,
            WasmRuntimeConfig::default(),
        )
    }

    // The fixture is rebuilt by the check job, so these run against a real
    // phira-plugin-v3 component.
    mod wasm_tests {
        use super::*;

        #[test]
        fn load_succeeds() {
            try_load_component().expect("WIT fixture must load for conformance tests");
        }

        #[test]
        fn init_returns_ok() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            assert!(c.initialized);
        }

        #[test]
        fn info_is_refreshed_from_guest_after_init() {
            // Note: this test requires the WASM fixture to be compiled with the
            // same WIT version. If the WIT changes, rebuild the fixture.
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            assert_eq!(c.info.name, "test-plugin");
            assert_eq!(c.info.version, "0.1.0-test");
            assert_eq!(c.info.author, "phira-mp-plus");
        }

        #[test]
        fn cleanup_does_not_panic() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            c.call_cleanup();
            assert!(!c.initialized);
        }

        #[test]
        fn double_cleanup_is_safe() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_cleanup();
            c.call_cleanup();
        }

        #[test]
        fn on_event_returns_false() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            let result = c.call_on_event(&PluginEvent::UserConnect {
                user_id: 1,
                user_name: "test".into(),
                user_ip: "127.0.0.1".into(),
            });
            assert_eq!(result, Ok(0), "unhandled event should return 0");
        }

        #[test]
        fn on_api_ping() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            assert_eq!(c.call_api("ping", &[]), Ok(serde_json::json!(null)));
        }

        #[test]
        fn on_api_echo_roundtrip() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            assert_eq!(
                c.call_api("echo", &[serde_json::json!("hello")]),
                Ok(serde_json::json!("hello"))
            );
        }

        #[test]
        fn on_api_count_increments() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            assert_eq!(c.call_api("count", &[]), Ok(serde_json::json!(0)));
            assert_eq!(c.call_api("count", &[]), Ok(serde_json::json!(1)));
            assert_eq!(c.call_api("count", &[]), Ok(serde_json::json!(2)));
        }

        #[test]
        fn on_api_unknown_method_returns_error() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            assert!(c.call_api("nonexistent", &[]).is_err());
        }

        // ── Capability enforcement tests ─────────────────────────
        //
        // The test plugin's host.api_call handler goes through
        // server_state_query_for_host, which checks required_capability
        // against default capabilities.  Methods requiring admin,
        // room.manage, etc. should be rejected.

        #[test]
        fn admin_method_rejected_with_default_capabilities() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            let result = c.call_api("host.api_call", &[serde_json::json!("admin.list")]);
            let v = result.expect("host.api_call should return Ok value (error encoded in JSON)");
            let error = v.get("error").and_then(|e| e.as_str()).unwrap_or_default();
            assert!(
                error.contains("requires capability"),
                "admin method must be refused by the capability check, got: {v}"
            );
        }

        #[test]
        fn room_manage_method_rejected_with_default_capabilities() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            let result = c.call_api(
                "host.api_call",
                &[
                    serde_json::json!("room.set_lock"),
                    serde_json::json!("test-room"),
                    serde_json::json!(true),
                ],
            );
            let v = result.expect("host.api_call should return Ok value");
            let error = v.get("error").and_then(|e| e.as_str()).unwrap_or_default();
            assert!(
                error.contains("requires capability"),
                "room.manage method must be refused by the capability check, got: {v}"
            );
        }

        #[test]
        fn state_read_method_allowed_with_default_capabilities() {
            let mut c = try_load_component().expect("WIT fixture must load for conformance tests");
            c.call_init().unwrap();
            let result = c.call_api("host.api_call", &[serde_json::json!("rooms.list")]);
            let v = result.expect("host.api_call should return Ok value");
            let error = v.get("error").and_then(|e| e.as_str()).unwrap_or_default();
            // Default capabilities include state.read, so the call reaches the
            // mock handler (which has no rooms.list) instead of being refused.
            assert!(
                error.contains("mock: no handler"),
                "state.read method must pass the capability check, got: {v}"
            );
        }
    }
}
