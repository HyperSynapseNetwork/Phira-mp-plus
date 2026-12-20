//! Phira-mp+ WASM plugin manager.
//!
//! Guest execution is moved off Tokio worker threads and serialized per plugin.
//! The async plugin-list lock is never held while guest code is running.

#![allow(clippy::type_complexity)]

use crate::extensions::ExtensionManager;
use crate::plugin_manifest::updater as plugin_store;
use crate::plugin_manifest::{classify_permission_change, PermissionChange};
use phira_mp_plus_server_api as api;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
#[cfg(feature = "plugin-system")]
use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock as StdRwLock};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex, RwLock};
use tracing::{info, warn};

pub use crate::plugin_manifest::updater::{PendingUpdate, VersionRecord};
pub use api::{HttpHandle, JudgeEventItem, PluginEvent, PluginInfo, TouchEventPoint};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmRuntimeConfig {
    #[serde(default = "default_wasm_memory_mb")]
    pub max_memory_mb: usize,
    /// Fuel added before each guest call. PMP configuration rejects zero.
    #[serde(default = "default_wasm_fuel")]
    pub fuel_per_call: u64,
    #[serde(default = "default_wasm_stack_bytes")]
    pub max_stack_bytes: usize,
    #[serde(default = "default_wasm_http_timeout")]
    pub http_timeout_secs: u64,
    #[serde(default = "default_wasm_http_response_bytes")]
    pub max_http_response_bytes: usize,
    #[serde(default = "default_wasm_file_bytes")]
    pub max_file_bytes: usize,
    /// Disabled by default to reduce SSRF exposure.
    #[serde(default)]
    pub allow_private_network: bool,
    /// Maximum number of plugins executed in parallel for one ordered event.
    #[serde(default = "default_wasm_event_concurrency")]
    pub max_event_concurrency: usize,
    /// Bounded queue for reliable low/medium-frequency plugin events.
    #[serde(default = "default_wasm_event_queue_capacity")]
    pub event_queue_capacity: usize,
    /// Wall-clock observation deadline for each plugin call/event/API task.
    /// Fuel limits guest CPU. A timed-out blocking host call cannot be
    /// force-killed in-process, so the per-plugin execution gate remains
    /// occupied until it exits.
    #[serde(default = "default_wasm_call_timeout_ms")]
    pub call_timeout_ms: u64,
    /// One-time wall-clock deadline for plugin init (WASM load + setup),
    /// decoupled from the per-call deadline.
    #[serde(default = "default_wasm_init_timeout_ms")]
    pub init_timeout_ms: u64,
}

const fn default_wasm_memory_mb() -> usize {
    64
}
const fn default_wasm_fuel() -> u64 {
    10_000_000
}
const fn default_wasm_stack_bytes() -> usize {
    2 * 1024 * 1024
}
const fn default_wasm_http_timeout() -> u64 {
    10
}
const fn default_wasm_http_response_bytes() -> usize {
    2 * 1024 * 1024
}
const fn default_wasm_file_bytes() -> usize {
    4 * 1024 * 1024
}
const fn default_wasm_event_concurrency() -> usize {
    8
}
const fn default_wasm_event_queue_capacity() -> usize {
    2048
}
const fn default_wasm_call_timeout_ms() -> u64 {
    2_000
}
const fn default_wasm_init_timeout_ms() -> u64 {
    10_000
}

impl Default for WasmRuntimeConfig {
    fn default() -> Self {
        Self {
            max_memory_mb: default_wasm_memory_mb(),
            fuel_per_call: default_wasm_fuel(),
            max_stack_bytes: default_wasm_stack_bytes(),
            http_timeout_secs: default_wasm_http_timeout(),
            max_http_response_bytes: default_wasm_http_response_bytes(),
            max_file_bytes: default_wasm_file_bytes(),
            allow_private_network: false,
            max_event_concurrency: default_wasm_event_concurrency(),
            event_queue_capacity: default_wasm_event_queue_capacity(),
            call_timeout_ms: default_wasm_call_timeout_ms(),
            init_timeout_ms: default_wasm_init_timeout_ms(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum PluginState {
    Loaded,
    Enabled,
    Disabled,
    Error(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginMeta {
    pub info: PluginInfo,
    pub path: String,
    pub state: PluginState,
    pub enabled: bool,
}

/// Result of applying a plugin update or approving a pending update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// The new version is installed and active.
    Applied {
        stable_id: String,
        name: String,
        old_version: String,
        new_version: String,
    },
    /// A sensitive capability was added: the new version is staged and the
    /// active version keeps serving until an operator approves it.
    PendingApproval {
        stable_id: String,
        name: String,
        old_version: String,
        new_version: String,
        sensitive_added: Vec<String>,
    },
}

/// Result of switching a plugin back to a backup version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackOutcome {
    pub stable_id: String,
    pub name: String,
    pub from_version: String,
    pub to_version: String,
}

/// Version inventory of one plugin for `plugin versions` / `plugin info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginVersionReport {
    pub stable_id: String,
    pub name: String,
    /// Version currently installed, when the active wasm file exists.
    pub active_version: Option<String>,
    /// SHA256 of the active wasm payload, when readable.
    pub active_sha256: Option<String>,
    /// Pending approval waiting for an operator decision.
    pub pending: Option<PendingUpdate>,
    /// Backup versions kept for rollback, oldest first.
    pub versions: Vec<VersionRecord>,
}

/// A lock-free handle that can interrupt a running guest call.
///
/// WASM plugins implement this with a Wasmtime epoch increment. The handle is
/// intentionally independent from the plugin host mutex: a timed-out call may
/// still hold that mutex while the timeout path runs.
#[derive(Clone)]
pub struct PluginInterruptHandle(Arc<dyn Fn() + Send + Sync>);

impl PluginInterruptHandle {
    pub fn new(handler: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(handler))
    }

    /// Request cancellation. Must be safe to call repeatedly and from any
    /// thread, including while the guest holds the plugin host lock.
    pub fn interrupt(&self) {
        (self.0)();
    }
}

pub trait PluginHost: Send {
    fn meta(&self) -> &PluginMeta;
    fn meta_mut(&mut self) -> &mut PluginMeta;
    fn init(&mut self) -> Result<(), String>;
    fn cleanup(&mut self);
    /// Cancel every pending timer owned by this plugin instance.
    ///
    /// Hosts without timers may keep the default no-op.
    fn abort_timers(&self) {}
    /// Return a handle that can stop an in-flight guest call at the next safe
    /// interruption point. Hosts that cannot interrupt return `None`.
    fn interrupt_handle(&self) -> Option<PluginInterruptHandle> {
        None
    }
    fn trigger_event(&mut self, event: &PluginEvent) -> Result<Vec<String>, String>;
    fn call_api(
        &mut self,
        _method: &str,
        _args: &[serde_json::Value],
    ) -> Result<serde_json::Value, String> {
        Err("plugin does not export phira_on_api".to_string())
    }
}

struct PluginSlotInner {
    host: Mutex<Box<dyn PluginHost>>,
    meta_cache: StdRwLock<PluginMeta>,
    /// Stable in-process identity for this loaded instance.  The stable id is
    /// the plugin file stem and the generation is incremented on every load,
    /// so cleanup from an older generation can never target a replacement.
    instance_id: String,
    /// Current number of in-flight executions.
    inflight: AtomicUsize,
    /// Identity of the currently executing call. Timeout watchdogs compare
    /// this before quarantining so a stale watchdog can never interrupt a
    /// different (newer) call that happens to be running on the same slot.
    active_call: Mutex<Option<u64>>,
    quarantined: AtomicBool,
    /// Lock-free epoch interrupt captured while the host object is still
    /// accessible. Timeout handling must not block on the host mutex.
    interrupt: Option<PluginInterruptHandle>,
}

static NEXT_PLUGIN_CALL_ID: AtomicU64 = AtomicU64::new(1);

/// Plugin API/event calls are serialized behind the host mutex: there is no
/// per-plugin concurrency setting.  This constant documents (and enforces) the
/// single execution slot; see `docs/plugin-dev.md`.
const MAX_CONCURRENT_PLUGIN_CALLS: usize = 1;

type PluginSlot = Arc<PluginSlotInner>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluginExecutionWaitError {
    Quarantined,
    Capacity,
    Race,
    Deadline,
}

impl std::fmt::Display for PluginExecutionWaitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Quarantined => "plugin is quarantined after a timed-out call",
            Self::Capacity => "plugin has reached maximum concurrent calls",
            Self::Race => "plugin concurrency race",
            Self::Deadline => "plugin execution slot wait timed out",
        })
    }
}

struct PluginExecutionPermit<'a> {
    slot: &'a PluginSlotInner,
}

impl Drop for PluginExecutionPermit<'_> {
    fn drop(&mut self) {
        *self
            .slot
            .active_call
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.slot.inflight.fetch_sub(1, Ordering::Release);
    }
}

/// Sets a completion flag when a blocking plugin task leaves, so its timeout
/// watchdog can stop even while the task is still queued for the execution
/// gate.
struct PluginTaskCompletion(Arc<AtomicBool>);

impl Drop for PluginTaskCompletion {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl PluginSlotInner {
    fn new(host: Box<dyn PluginHost>, instance_id: String) -> PluginSlot {
        let meta = host.meta().clone();
        let interrupt = host.interrupt_handle();
        Arc::new(Self {
            host: Mutex::new(host),
            meta_cache: StdRwLock::new(meta),
            instance_id,
            inflight: AtomicUsize::new(0),
            active_call: Mutex::new(None),
            quarantined: AtomicBool::new(false),
            interrupt,
        })
    }

    fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, Box<dyn PluginHost>>> {
        self.host.lock()
    }

    fn try_execution(
        &self,
        call_id: Option<u64>,
    ) -> Result<PluginExecutionPermit<'_>, PluginExecutionWaitError> {
        if self.quarantined.load(Ordering::Acquire) {
            return Err(PluginExecutionWaitError::Quarantined);
        }
        let max = MAX_CONCURRENT_PLUGIN_CALLS;
        // Serialize the gate check, the inflight transition and publishing the
        // active call id. A timeout watchdog therefore observes either the
        // previous call or this one, never an in-between state where the call
        // holds the gate but is invisible to quarantine.
        let mut active_call = self
            .active_call
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = self.inflight.load(Ordering::Acquire);
        if current >= max {
            return Err(PluginExecutionWaitError::Capacity);
        }
        self.inflight
            .compare_exchange(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| PluginExecutionWaitError::Race)?;
        *active_call = call_id;
        Ok(PluginExecutionPermit { slot: self })
    }

    fn wait_for_execution_until(
        &self,
        deadline: std::time::Instant,
        call_id: Option<u64>,
    ) -> Result<PluginExecutionPermit<'_>, PluginExecutionWaitError> {
        loop {
            match self.try_execution(call_id) {
                Ok(permit) => {
                    // A call that only acquired the gate after its deadline
                    // must not start executing; otherwise a timeout watchdog
                    // that already ticked could be unable to observe it.
                    if std::time::Instant::now() >= deadline {
                        return Err(PluginExecutionWaitError::Deadline);
                    }
                    return Ok(permit);
                }
                Err(PluginExecutionWaitError::Capacity) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(PluginExecutionWaitError::Deadline);
                    }
                    // This function is called only from spawn_blocking.  Yield
                    // before the short bounded sleep so contention does not
                    // burn a worker CPU while preserving the serialized gate.
                    std::thread::yield_now();
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    std::thread::sleep(std::time::Duration::from_millis(2).min(remaining));
                }
                Err(PluginExecutionWaitError::Race) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(PluginExecutionWaitError::Deadline);
                    }
                    std::thread::yield_now();
                }
                Err(reason) => return Err(reason),
            }
        }
    }

    fn quarantine(&self) {
        self.quarantined.store(true, Ordering::Release);
        // A quarantined plugin must stop executing, not merely reject new
        // calls. WASM hosts translate this into an epoch increment so the
        // guest traps at its next epoch check.
        if let Some(interrupt) = &self.interrupt {
            interrupt.interrupt();
        }
    }

    fn clear_quarantine(&self) {
        self.quarantined.store(false, Ordering::Release);
    }

    fn is_quarantined(&self) -> bool {
        self.quarantined.load(Ordering::Acquire)
    }

    /// True when the identified call still holds this slot's execution gate.
    fn is_active_call(&self, call_id: u64) -> bool {
        *self
            .active_call
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            == Some(call_id)
    }

    fn update_meta(&self, meta: PluginMeta) {
        *self.meta_cache.write().unwrap_or_else(|e| e.into_inner()) = meta;
    }

    fn meta_snapshot(&self) -> PluginMeta {
        let mut meta = self
            .meta_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if self.is_quarantined() {
            meta.enabled = false;
            meta.state =
                PluginState::Error("quarantined after a timed-out in-process call".to_string());
        }
        meta
    }

    fn matches(&self, id: &str) -> bool {
        if self.instance_id == id {
            return true;
        }
        let meta = self.meta_cache.read().unwrap_or_else(|e| e.into_inner());
        plugin_matches(&meta, id)
    }
}

/// One-shot interruption gate used while a plugin is still initializing and
/// therefore has no `PluginSlotInner` yet.
#[cfg(feature = "plugin-system")]
#[derive(Clone, Default)]
struct InitInterruptGate {
    inner: Arc<InitInterruptInner>,
}

#[cfg(feature = "plugin-system")]
#[derive(Default)]
struct InitInterruptInner {
    handle: StdRwLock<Option<PluginInterruptHandle>>,
    interrupted: AtomicBool,
}

#[cfg(feature = "plugin-system")]
impl InitInterruptGate {
    fn attach(&self, handle: PluginInterruptHandle) {
        *self.inner.handle.write().unwrap_or_else(|e| e.into_inner()) = Some(handle);
    }

    fn interrupt(&self) {
        self.inner.interrupted.store(true, Ordering::Release);
        if let Some(handle) = self
            .inner
            .handle
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            handle.interrupt();
        }
    }

    fn was_interrupted(&self) -> bool {
        self.inner.interrupted.load(Ordering::Acquire)
    }

    fn handle(&self) -> PluginInterruptHandle {
        let gate = self.clone();
        PluginInterruptHandle::new(move || gate.interrupt())
    }
}

#[cfg(feature = "plugin-system")]
pub mod wasm {
    use super::*;
    use crate::wasm_host;

    pub struct WasmPlugin {
        meta: PluginMeta,
        services: Arc<wasm_host::WasmPluginServices>,
        runtime: WasmRuntimeConfig,
        instance_id: String,
        component_instance: Option<wasm_host::WitPluginComponent>,
        /// Kept across instance recreation so a timeout can interrupt the
        /// guest engine while the component is still being initialized.
        init_interrupt: InitInterruptGate,
    }

    impl WasmPlugin {
        pub fn new(
            path: &str,
            info: PluginInfo,
            services: Arc<wasm_host::WasmPluginServices>,
            runtime: WasmRuntimeConfig,
            instance_id: String,
        ) -> Self {
            Self {
                meta: PluginMeta {
                    info,
                    path: path.to_string(),
                    state: PluginState::Loaded,
                    enabled: true,
                },
                services,
                runtime,
                instance_id,
                component_instance: None,
                init_interrupt: InitInterruptGate::default(),
            }
        }
    }

    impl WasmPlugin {
        /// Initialize as a WIT component. JSON bridge (init_module) has been removed.
        fn init_component(&mut self, bytes: &[u8]) -> Result<(), String> {
            let plugin_name = std::path::Path::new(&self.meta.path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string();
            let mut component = wasm_host::WitPluginComponent::new(
                bytes,
                plugin_name,
                Arc::clone(&self.services),
                self.runtime.clone(),
                self.instance_id.clone(),
            )?;
            // Arm the gate before guest code runs. If the loader deadline
            // already fired while the component was being compiled, do not
            // start guest execution at all.
            self.init_interrupt.attach(component.interrupt_handle());
            if self.init_interrupt.was_interrupted() {
                return Err(format!(
                    "plugin init exceeded {} ms",
                    self.runtime.init_timeout_ms
                ));
            }
            component.call_init()?;
            self.meta.info = component.info.clone();
            self.component_instance = Some(component);
            self.meta.state = PluginState::Enabled;
            info!("WIT component '{}' loaded", self.meta.info.name);
            Ok(())
        }
    }

    impl PluginHost for WasmPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }
        fn meta_mut(&mut self) -> &mut PluginMeta {
            &mut self.meta
        }

        fn init(&mut self) -> Result<(), String> {
            let bytes = std::fs::read(&self.meta.path)
                .map_err(|e| format!("read WASM '{}': {e}", self.meta.path))?;
            self.init_component(&bytes)
        }

        fn cleanup(&mut self) {
            self.abort_timers();
            if let Some(component) = self.component_instance.as_mut() {
                component.call_cleanup();
            }
            self.component_instance = None;
            self.meta.state = PluginState::Disabled;
        }

        fn abort_timers(&self) {
            if let Some(component) = self.component_instance.as_ref() {
                component.abort_timers();
            }
        }

        fn interrupt_handle(&self) -> Option<PluginInterruptHandle> {
            // The gate stays valid across `recreate_instance`; the component
            // engine is attached before `init()` starts guest code.
            Some(self.init_interrupt.handle())
        }

        fn trigger_event(&mut self, event: &PluginEvent) -> Result<Vec<String>, String> {
            if !self.meta.enabled {
                return Ok(Vec::new());
            }
            // Component path (WIT, requires wit-bindgen)
            #[cfg(feature = "wit-bindgen")]
            if let Some(component) = self.component_instance.as_mut() {
                let code = component.call_on_event(event)?;
                if code < 0 {
                    return Err(format!("component returned event error {code}"));
                }
                return Ok(Vec::new());
            }
            #[cfg(not(feature = "wit-bindgen"))]
            let _ = event;
            Err("plugin is not initialized".to_string())
        }

        fn call_api(
            &mut self,
            method: &str,
            args: &[serde_json::Value],
        ) -> Result<serde_json::Value, String> {
            if !self.meta.enabled {
                return Err("plugin is disabled".to_string());
            }
            if let Some(component) = self.component_instance.as_mut() {
                return component.call_api(method, args);
            }
            Err("plugin is not initialized".to_string())
        }
    }

    impl Drop for WasmPlugin {
        fn drop(&mut self) {
            // Deferred-removal path: if `remove_plugin` could not take the host
            // lock, timers are still cancelled when the last slot reference
            // goes away.
            self.abort_timers();
        }
    }
}

enum PluginDispatchMessage {
    Event(PluginEvent),
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

pub struct PluginManager {
    plugins: Arc<RwLock<Vec<PluginSlot>>>,
    cli_commands: Arc<Mutex<HashMap<String, CliCommand>>>,
    api_handlers: Arc<Mutex<HashMap<String, api::PluginApiHandler>>>,
    plugins_dir: String,
    runtime: WasmRuntimeConfig,
    event_tx: mpsc::Sender<PluginDispatchMessage>,
    event_rx: AsyncMutex<Option<mpsc::Receiver<PluginDispatchMessage>>>,
    event_send_gate: AsyncMutex<()>,
    dispatcher_started: AtomicBool,
    dispatcher_closed: AtomicBool,
    http_handle: Arc<RwLock<Option<api::HttpHandle>>>,
    /// Idle hint used only by best-effort high-frequency dispatch. Reliable
    /// queued events are still drained so lifecycle callbacks are not lost.
    suspended: AtomicBool,
    #[cfg(feature = "plugin-system")]
    wasm_services: Arc<crate::wasm_host::WasmPluginServices>,
    /// TCP actor command sender, set after the actor is started.
    plugin_tcp_tx:
        tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<crate::plugin_tcp::PluginTcpCommand>>>,
    /// Tracks which handlers are owned by each plugin (method name list per plugin).
    /// Used by remove_plugin to clean up the shared handler registry.
    handler_owners: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// Per-stable-id generation counter.  Never reused within this process.
    generations: Arc<Mutex<HashMap<String, u64>>>,
    /// Serializes update, approve, reject and rollback transactions so two
    /// concurrent operator commands cannot interleave backups and activations.
    update_gate: AsyncMutex<()>,
}

impl PluginManager {
    pub fn new(
        plugins_dir: &str,
        extensions: Arc<ExtensionManager>,
        runtime: WasmRuntimeConfig,
    ) -> Self {
        let cli_commands = Arc::new(Mutex::new(HashMap::new()));
        let api_handlers = Arc::new(Mutex::new(HashMap::new()));
        let handler_owners = Arc::new(Mutex::new(HashMap::new()));
        let generations = Arc::new(Mutex::new(HashMap::new()));
        let http_handle = Arc::new(RwLock::new(None));
        let (event_tx, event_rx) = mpsc::channel(runtime.event_queue_capacity.max(16));

        #[cfg(feature = "plugin-system")]
        let wasm_services = Arc::new(crate::wasm_host::WasmPluginServices::new(
            extensions,
            Arc::clone(&cli_commands),
            Arc::clone(&api_handlers),
            Arc::clone(&handler_owners),
        ));
        #[cfg(not(feature = "plugin-system"))]
        let _ = extensions;

        Self {
            plugins: Arc::new(RwLock::new(Vec::new())),
            cli_commands,
            api_handlers,
            plugins_dir: plugins_dir.to_string(),
            event_tx,
            event_rx: AsyncMutex::new(Some(event_rx)),
            event_send_gate: AsyncMutex::new(()),
            dispatcher_started: AtomicBool::new(false),
            dispatcher_closed: AtomicBool::new(false),
            runtime,
            http_handle,
            suspended: AtomicBool::new(false),
            #[cfg(feature = "plugin-system")]
            wasm_services,
            plugin_tcp_tx: tokio::sync::Mutex::new(None),
            handler_owners,
            generations,
            update_gate: AsyncMutex::new(()),
        }
    }

    /// Start the bounded plugin-event dispatcher exactly once.
    ///
    /// Events are consumed in queue order. Up to `max_event_concurrency`
    /// plugins execute in parallel for one event, but lifecycle events themselves
    /// never overlap merely to increase throughput.
    pub async fn start_event_dispatcher(self: &Arc<Self>) {
        if self.dispatcher_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(mut rx) = self.event_rx.lock().await.take() else {
            return;
        };
        let manager = Arc::clone(self);
        crate::supervisor_actor::spawn_critical("plugin-event-dispatcher", async move {
            while let Some(message) = rx.recv().await {
                match message {
                    PluginDispatchMessage::Event(event) => {
                        let _ = manager.trigger(&event).await;
                    }
                    PluginDispatchMessage::Flush(reply) => {
                        // All earlier events have completed because the consumer
                        // processes messages serially.
                        let _ = reply.send(());
                    }
                    PluginDispatchMessage::Shutdown(reply) => {
                        let _ = reply.send(());
                        break;
                    }
                }
            }
        });
    }

    /// Queue a plugin event. Before the dispatcher starts (mainly unit tests),
    /// execute synchronously so callers never enqueue into an unconsumed queue.
    /// Uses try_send to avoid blocking core protocol on slow plugins.
    pub async fn dispatch_event(&self, event: PluginEvent) {
        if !self.dispatcher_started.load(Ordering::Acquire) {
            let _ = self.trigger(&event).await;
            return;
        }
        let _send_guard = self.event_send_gate.lock().await;
        if self.dispatcher_closed.load(Ordering::Acquire) {
            warn!(
                kind = event.kind(),
                "plugin event rejected after dispatcher shutdown"
            );
            return;
        }
        // try_send — never block core protocol on slow plugins.
        // If the bounded queue is full, the event is dropped with a warning.
        // This prevents a slow/stuck plugin from blocking client commands.
        use tokio::sync::mpsc::error::TrySendError;
        match self.event_tx.try_send(PluginDispatchMessage::Event(event)) {
            Ok(()) => {}
            Err(TrySendError::Full(msg)) => {
                let kind = match &msg {
                    PluginDispatchMessage::Event(e) => e.kind(),
                    _ => "control",
                };
                warn!(
                    kind,
                    "plugin event queue full, dropping event to avoid blocking core protocol"
                );
            }
            Err(TrySendError::Closed(msg)) => {
                let kind = match &msg {
                    PluginDispatchMessage::Event(e) => e.kind(),
                    _ => "control",
                };
                warn!(kind, "plugin event dispatcher is closed");
            }
        }
    }

    /// Best-effort non-blocking path for high-frequency telemetry.
    pub fn try_dispatch_event(&self, event: PluginEvent) -> bool {
        if !self.dispatcher_started.load(Ordering::Acquire)
            || self.dispatcher_closed.load(Ordering::Acquire)
            || self.is_suspended()
        {
            return false;
        }
        let Ok(_send_guard) = self.event_send_gate.try_lock() else {
            return false;
        };
        if self.dispatcher_closed.load(Ordering::Acquire) {
            return false;
        }
        self.event_tx
            .try_send(PluginDispatchMessage::Event(event))
            .is_ok()
    }

    pub async fn flush_events(&self, timeout: std::time::Duration) -> Result<(), String> {
        if !self.dispatcher_started.load(Ordering::Acquire) {
            return Ok(());
        }
        let (reply, rx) = oneshot::channel();
        {
            let _send_guard = self.event_send_gate.lock().await;
            if self.dispatcher_closed.load(Ordering::Acquire) {
                return Err("plugin event dispatcher is shutting down".to_string());
            }
            self.event_tx
                .send(PluginDispatchMessage::Flush(reply))
                .await
                .map_err(|_| "plugin event dispatcher is closed".to_string())?;
        }
        tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| "plugin event flush timed out".to_string())?
            .map_err(|_| "plugin event flush acknowledgement dropped".to_string())
    }

    pub async fn shutdown_event_dispatcher(
        &self,
        timeout: std::time::Duration,
    ) -> Result<(), String> {
        if !self.dispatcher_started.load(Ordering::Acquire) {
            return Ok(());
        }
        let (reply, rx) = oneshot::channel();
        {
            let _send_guard = self.event_send_gate.lock().await;
            if self.dispatcher_closed.swap(true, Ordering::AcqRel) {
                return Ok(());
            }
            if self
                .event_tx
                .send(PluginDispatchMessage::Shutdown(reply))
                .await
                .is_err()
            {
                self.dispatcher_closed.store(false, Ordering::Release);
                return Err("plugin event dispatcher is closed".to_string());
            }
        }
        tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| "plugin event dispatcher shutdown timed out".to_string())?
            .map_err(|_| "plugin event dispatcher shutdown acknowledgement dropped".to_string())
    }

    /// Check whether the plugin manager is suspended (idle mode).
    pub fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::Relaxed)
    }

    /// Set the idle hint. Only best-effort high-frequency dispatch is dropped;
    /// reliable queued events continue to drain.
    pub async fn set_suspended(&self, suspended: bool) {
        self.suspended.store(suspended, Ordering::Release);
        if suspended {
            info!("plugin event processing suspended");
        } else {
            info!("plugin event processing resumed");
        }
    }

    pub async fn set_default_state(&self, query: api::ServerStateQuery) {
        #[cfg(feature = "plugin-system")]
        {
            *self
                .wasm_services
                .state_query
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(query);
        }
        #[cfg(not(feature = "plugin-system"))]
        let _ = query;
    }

    pub async fn set_send_chat(
        &self,
        #[allow(unused_variables)] callback: Arc<dyn Fn(i32, String) + Send + Sync>,
    ) {
        #[cfg(feature = "plugin-system")]
        {
            *self
                .wasm_services
                .send_chat
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(callback);
        }
    }

    /// Set the TCP actor command sender after the TCP actor is started.
    pub fn set_plugin_tcp_tx(
        &self,
        tx: tokio::sync::mpsc::Sender<crate::plugin_tcp::PluginTcpCommand>,
    ) {
        if let Ok(mut guard) = self.plugin_tcp_tx.try_lock() {
            *guard = Some(tx);
        }
    }

    /// Set the TCP event callback that dispatches tcp:accept/receive/disconnect/error
    /// events to the owning plugin via call_plugin_api.
    pub fn set_tcp_callback(
        &self,
        cb: Arc<
            dyn Fn(String, serde_json::Value) -> Pin<Box<dyn Future<Output = ()> + Send>>
                + Send
                + Sync,
        >,
    ) {
        #[cfg(feature = "plugin-system")]
        self.wasm_services.set_tcp_callback(cb);
        #[cfg(not(feature = "plugin-system"))]
        let _ = cb;
    }

    pub fn http_handle(&self) -> Option<api::HttpHandle> {
        self.http_handle.try_read().ok().and_then(|g| g.clone())
    }

    pub async fn set_http_handle(&self, handle: api::HttpHandle) {
        *self.http_handle.write().await = Some(handle);
    }

    /// Set the server state reference on WASM services (for WIT host impls).
    pub async fn set_server_state(&self, state: std::sync::Arc<crate::server::PlusServerState>) {
        #[cfg(feature = "plugin-system")]
        self.wasm_services
            .set_server_state(&std::sync::Arc::downgrade(&state));
        let _ = state;
    }

    pub async fn register_plugin_api(&self, name: &str, handler: api::PluginApiHandler) {
        self.api_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), Arc::clone(&handler));
        // wasm_services shares the same Arc<Mutex<HashMap>> — no separate write needed.
    }

    pub async fn load_plugins(&self) -> Result<usize, String> {
        let dir = Path::new(&self.plugins_dir);
        if !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|e| format!("create plugins dir: {e}"))?;
            return Ok(0);
        }
        let mut paths = std::fs::read_dir(dir)
            .map_err(|e| format!("read plugins dir: {e}"))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("wasm"))
            .collect::<Vec<_>>();
        paths.sort();

        let mut loaded = 0;
        for path in paths {
            match self.load_plugin_file(&path).await {
                Ok(meta) => {
                    info!("loaded plugin: {} v{}", meta.info.name, meta.info.version);
                    loaded += 1;
                }
                Err(err) => warn!("failed to load plugin '{}': {err}", path.display()),
            }
        }
        Ok(loaded)
    }

    /// Load one plugin from an explicit `.wasm` path.
    ///
    /// Capability and identity declarations resolve in order: an embedded
    /// `pmp-manifest` custom section inside the wasm, `<stem>.manifest.json`
    /// next to the wasm file, the legacy `<stem>.capabilities.json` sidecar,
    /// then the default grant. Invalid declarations refuse the load with the
    /// reason in the returned error.
    pub async fn load_plugin_file(&self, path: &Path) -> Result<PluginMeta, String> {
        if path.extension().and_then(|ext| ext.to_str()) != Some("wasm") {
            return Err("only .wasm plugins are supported".to_string());
        }
        #[cfg(feature = "plugin-system")]
        {
            let stable_id = path
                .file_stem()
                .and_then(|value| value.to_str())
                .ok_or_else(|| "plugin filename is not UTF-8".to_string())?
                .to_string();
            let generation = {
                let mut generations = self.generations.lock().unwrap_or_else(|e| e.into_inner());
                let next = generations.entry(stable_id.clone()).or_insert(0);
                *next = next.saturating_add(1);
                *next
            };
            let instance_id = format!("{stable_id}@{generation}");
            let path_str = path
                .to_str()
                .ok_or_else(|| "plugin path is not UTF-8".to_string())?;
            let manifest = crate::plugin_manifest::updater::read_manifest_for_wasm(path)?;
            let capabilities: HashSet<String> = match &manifest {
                Some(manifest) => manifest.capabilities().iter().cloned().collect(),
                None => crate::wasm_host_helpers::load_manifest_capabilities(path_str)?,
            };
            self.wasm_services
                .set_capabilities(&instance_id, capabilities.into_iter().collect());
            let info = match &manifest {
                Some(manifest) => PluginInfo::new(
                    manifest.name.clone(),
                    manifest.version.clone(),
                    if manifest.author.is_empty() {
                        "unknown".to_string()
                    } else {
                        manifest.author.clone()
                    },
                    if manifest.description.is_empty() {
                        format!("WASM plugin from {}", path.display())
                    } else {
                        manifest.description.clone()
                    },
                ),
                None => PluginInfo::new(
                    stable_id.clone(),
                    "0.1.0",
                    "unknown",
                    format!("WASM plugin from {}", path.display()),
                ),
            };
            let mut plugin: Box<dyn PluginHost> = Box::new(wasm::WasmPlugin::new(
                path_str,
                info,
                Arc::clone(&self.wasm_services),
                self.runtime.clone(),
                instance_id.clone(),
            ));
            let init_timeout =
                std::time::Duration::from_millis(self.runtime.init_timeout_ms.max(1));
            let init_interrupt = plugin.interrupt_handle();
            let mut plugin = match tokio::time::timeout(
                init_timeout,
                tokio::task::spawn_blocking(move || {
                    plugin.init()?;
                    Ok::<_, String>(plugin)
                }),
            )
            .await
            {
                Ok(Ok(Ok(plugin))) => plugin,
                Ok(Ok(Err(error))) => {
                    self.wasm_services.remove_capabilities(&instance_id);
                    return Err(error);
                }
                Ok(Err(error)) => {
                    self.wasm_services.remove_capabilities(&instance_id);
                    return Err(format!("plugin loader task failed: {error}"));
                }
                Err(_) => {
                    // The blocking task cannot be aborted, so make the guest
                    // trap at its next epoch check as soon as it starts (or
                    // immediately, if it is already executing guest code).
                    if let Some(interrupt) = init_interrupt {
                        interrupt.interrupt();
                    }
                    self.wasm_services.remove_capabilities(&instance_id);
                    return Err(format!(
                        "plugin init exceeded {} ms",
                        self.runtime.init_timeout_ms
                    ));
                }
            };
            // A manifest v2 owns the identity it declares; empty optional
            // fields fall back to the guest `get-info` result. Plugins without
            // a manifest keep the guest result exactly as before.
            if let Some(manifest) = &manifest {
                let guest = plugin.meta().info.clone();
                plugin.meta_mut().info = PluginInfo::new(
                    manifest.name.clone(),
                    manifest.version.clone(),
                    if manifest.author.is_empty() {
                        guest.author
                    } else {
                        manifest.author.clone()
                    },
                    if manifest.description.is_empty() {
                        guest.description
                    } else {
                        manifest.description.clone()
                    },
                );
            }
            let meta = plugin.meta().clone();

            let existing: HashSet<String> = self
                .list_plugins()
                .await
                .into_iter()
                .map(|item| item.info.name)
                .collect();
            if existing.contains(&meta.info.name) {
                self.wasm_services.remove_capabilities(&instance_id);
                return Err(format!(
                    "duplicate plugin display name '{}'",
                    meta.info.name
                ));
            }

            let slot = PluginSlotInner::new(plugin, instance_id.clone());
            self.wasm_services.register_plugin_runtime(&instance_id);
            self.plugins.write().await.push(slot);
            Ok(meta)
        }
        #[cfg(not(feature = "plugin-system"))]
        {
            let _ = path;
            Err("WASM plugin support not enabled".to_string())
        }
    }

    /// Pending update approvals persisted in the plugin directory.
    ///
    /// The state is read from disk so an approval stays visible and actionable
    /// after a restart even when the plugin is not currently loaded.
    pub fn pending_updates(&self) -> Vec<PendingUpdate> {
        plugin_store::list_pending_updates(Path::new(&self.plugins_dir))
    }

    /// Resolve a plugin selector (stable id, display name or pending name) to
    /// the stable id used for the plugin's files.
    async fn resolve_plugin_stable_id(&self, id: &str) -> Result<String, String> {
        let loaded = self.list_plugins().await;
        if let Some(meta) = loaded.iter().find(|meta| plugin_matches(meta, id)) {
            if let Some(stem) = Path::new(&meta.path)
                .file_stem()
                .and_then(|value| value.to_str())
            {
                return Ok(stem.to_string());
            }
        }
        let dir = Path::new(&self.plugins_dir);
        if dir.join(format!("{id}.wasm")).exists() {
            return Ok(id.to_string());
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut paths = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("wasm"))
                .collect::<Vec<_>>();
            paths.sort();
            for path in paths {
                let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
                    continue;
                };
                if let Ok(Some(manifest)) = plugin_store::read_manifest_for_wasm(&path) {
                    if manifest.name == id {
                        return Ok(stem.to_string());
                    }
                }
            }
        }
        for pending in plugin_store::list_pending_updates(dir) {
            if pending.name == id || pending.stable_id == id {
                return Ok(pending.stable_id);
            }
        }
        Err(format!("plugin '{id}' not found"))
    }

    /// Version label of the installed version: manifest version when present,
    /// otherwise the loaded guest version, otherwise `0.0.0`.
    async fn active_version_label(&self, stable_id: &str) -> String {
        let dir = Path::new(&self.plugins_dir);
        if let Ok(Some(version)) = plugin_store::installed_manifest_version(dir, stable_id) {
            return version;
        }
        self.list_plugins()
            .await
            .into_iter()
            .find(|meta| {
                Path::new(&meta.path)
                    .file_stem()
                    .and_then(|value| value.to_str())
                    == Some(stable_id)
            })
            .map(|meta| meta.info.version)
            .unwrap_or_else(|| "0.0.0".to_string())
    }

    /// Display name of an installed or pending plugin.
    async fn plugin_display_name(&self, stable_id: &str) -> String {
        let dir = Path::new(&self.plugins_dir);
        if let Ok(Some(manifest)) =
            plugin_store::read_manifest_for_wasm(&plugin_store::active_wasm_path(dir, stable_id))
        {
            return manifest.name;
        }
        if let Some(meta) = self.list_plugins().await.into_iter().find(|meta| {
            Path::new(&meta.path)
                .file_stem()
                .and_then(|value| value.to_str())
                == Some(stable_id)
        }) {
            return meta.info.name;
        }
        stable_id.to_string()
    }

    /// Effective capability grant of a loaded plugin, falling back to the
    /// installed files when the plugin is not currently loaded.
    pub async fn plugin_capabilities(&self, id: &str) -> Result<Vec<String>, String> {
        let slots = self.plugins.read().await.clone();
        if let Some(slot) = slots.into_iter().find(|slot| slot.matches(id)) {
            #[cfg(feature = "plugin-system")]
            if let Ok(capabilities) = self.wasm_services.capabilities.lock() {
                if let Some(capabilities) = capabilities.get(&slot.instance_id) {
                    let mut capabilities = capabilities.clone();
                    capabilities.sort();
                    return Ok(capabilities);
                }
            }
            let _ = slot;
        }
        let stable_id = self.resolve_plugin_stable_id(id).await?;
        plugin_store::installed_capabilities(Path::new(&self.plugins_dir), &stable_id)
    }

    /// Verify and apply a local plugin update asset.
    ///
    /// The asset's SHA256 must equal `expected_sha256`, and a manifest v2 in
    /// the asset must be valid. A sensitive capability addition is staged as a
    /// pending approval; anything else is applied after backing up the
    /// installed version.
    pub async fn update_plugin(
        &self,
        id: &str,
        asset_path: &Path,
        expected_sha256: &str,
        manifest_override: Option<&Path>,
    ) -> Result<UpdateOutcome, String> {
        // Serialize update transactions; file operations stay atomic per file,
        // but two interleaved backups/activations would lose version history.
        let _update_guard = self.update_gate.lock().await;
        let expected_sha256 = plugin_store::normalize_sha256(expected_sha256)?;
        let dir = Path::new(&self.plugins_dir);
        let stable_id = self.resolve_plugin_stable_id(id).await?;
        // Reading the installed capability declaration also proves that the
        // plugin is installed before the asset is accepted.
        let old_capabilities = plugin_store::installed_capabilities(dir, &stable_id)?;
        let old_version = self.active_version_label(&stable_id).await;
        let old_name = self.plugin_display_name(&stable_id).await;

        let asset = plugin_store::load_update_asset(asset_path, &stable_id, manifest_override)?;
        if asset.sha256 != expected_sha256 {
            return Err(format!(
                "SHA256 mismatch for update asset '{}': expected {expected_sha256}, got {}",
                asset_path.display(),
                asset.sha256
            ));
        }
        let name = asset
            .manifest
            .as_ref()
            .map(|manifest| manifest.name.clone())
            .unwrap_or_else(|| old_name.clone());

        match classify_permission_change(
            &old_capabilities,
            &asset.capabilities,
            plugin_store::is_capability_sensitive,
        ) {
            PermissionChange::Unchanged | PermissionChange::AutoApply(_) => {
                self.install_plugin_asset(&stable_id, &name, &asset, &old_version)
                    .await?;
                Ok(UpdateOutcome::Applied {
                    stable_id,
                    name,
                    old_version,
                    new_version: asset.version,
                })
            }
            PermissionChange::PendingApproval {
                diff,
                sensitive_added,
            } => {
                let pending = PendingUpdate {
                    stable_id: stable_id.clone(),
                    name: name.clone(),
                    old_version: old_version.clone(),
                    new_version: asset.version.clone(),
                    sensitive_added: sensitive_added.clone(),
                    added: diff.added,
                    removed: diff.removed,
                    old_capabilities: old_capabilities.clone(),
                    new_capabilities: asset.capabilities.clone(),
                    sha256: asset.sha256.clone(),
                    created_at_ms: plugin_store::unix_time_ms(),
                };
                plugin_store::stage_pending_update(dir, &pending, &asset.files)?;
                Ok(UpdateOutcome::PendingApproval {
                    stable_id,
                    name,
                    old_version,
                    new_version: asset.version,
                    sensitive_added,
                })
            }
        }
    }

    /// Apply a staged update after operator approval.
    ///
    /// A plugin without a pending update yields a clear error, so repeated
    /// approval never applies anything twice.
    pub async fn approve_plugin_update(&self, id: &str) -> Result<UpdateOutcome, String> {
        // Serialize update transactions; file operations stay atomic per file,
        // but two interleaved backups/activations would lose version history.
        let _update_guard = self.update_gate.lock().await;
        let dir = Path::new(&self.plugins_dir);
        let stable_id = self.resolve_plugin_stable_id(id).await?;
        let Some(pending) = plugin_store::read_pending_update(dir, &stable_id)? else {
            return Err(format!(
                "plugin '{id}' has no pending update waiting for approval"
            ));
        };
        let files = plugin_store::read_pending_files(dir, &pending)?;
        let old_version = self.active_version_label(&stable_id).await;
        let asset = plugin_store::UpdateAsset {
            files,
            manifest: None,
            capabilities: pending.new_capabilities.clone(),
            version: pending.new_version.clone(),
            sha256: pending.sha256.clone(),
        };
        self.install_plugin_asset(&stable_id, &pending.name, &asset, &old_version)
            .await?;
        // Only drop the pending state after the new version runs; a failed
        // activation leaves it in place for a retry or an explicit reject.
        plugin_store::clear_pending_update(dir, &stable_id)?;
        Ok(UpdateOutcome::Applied {
            stable_id,
            name: pending.name,
            old_version,
            new_version: pending.new_version,
        })
    }

    /// Discard a pending update, keeping the active version untouched.
    pub async fn reject_plugin_update(&self, id: &str) -> Result<PendingUpdate, String> {
        // Serialize update transactions; file operations stay atomic per file,
        // but two interleaved backups/activations would lose version history.
        let _update_guard = self.update_gate.lock().await;
        let dir = Path::new(&self.plugins_dir);
        let stable_id = self.resolve_plugin_stable_id(id).await?;
        let Some(pending) = plugin_store::clear_pending_update(dir, &stable_id)? else {
            return Err(format!(
                "plugin '{id}' has no pending update waiting for approval"
            ));
        };
        Ok(pending)
    }

    /// Switch a plugin back to its newest backup version.
    ///
    /// Rollback consumes backups from newest to oldest, so repeated calls step
    /// further back until the history is exhausted. Extension data is kept.
    pub async fn rollback_plugin(&self, id: &str) -> Result<RollbackOutcome, String> {
        // Serialize update transactions; file operations stay atomic per file,
        // but two interleaved backups/activations would lose version history.
        let _update_guard = self.update_gate.lock().await;
        let dir = Path::new(&self.plugins_dir);
        let stable_id = self.resolve_plugin_stable_id(id).await?;
        let index = plugin_store::read_version_index(dir, &stable_id)?;
        let Some(target) = index.versions.last().cloned() else {
            return Err(format!(
                "plugin '{id}' has no previous version to roll back to"
            ));
        };
        let target_files = plugin_store::read_version_snapshot(dir, &stable_id, &target)?;
        let old_files = plugin_store::read_active_files(dir, &stable_id)?;
        let old_version = self.active_version_label(&stable_id).await;
        let name = self.plugin_display_name(&stable_id).await;

        if let Err(error) = plugin_store::write_active_files(dir, &stable_id, &target_files) {
            self.restore_plugin_files(dir, &stable_id, &old_files);
            return Err(format!("install rollback version: {error}"));
        }
        self.unload_plugin_instance(&stable_id).await;
        if let Err(error) = self
            .load_plugin_file(&plugin_store::active_wasm_path(dir, &stable_id))
            .await
        {
            self.restore_plugin_files(dir, &stable_id, &old_files);
            let reload_error = self
                .load_plugin_file(&plugin_store::active_wasm_path(dir, &stable_id))
                .await
                .err();
            let mut message = format!(
                "rollback version '{}' of plugin '{}' failed to load: {error}",
                target.version, name
            );
            if let Some(reload_error) = reload_error {
                message.push_str(&format!(
                    "; restoring the previous version also failed: {reload_error}"
                ));
            }
            return Err(message);
        }

        // Commit the history change only after the rolled-back version runs.
        let mut updated = index;
        let removed = updated.versions.pop();
        if let Err(error) = plugin_store::write_version_index(dir, &stable_id, &updated) {
            self.restore_plugin_files(dir, &stable_id, &old_files);
            let _ = self
                .load_plugin_file(&plugin_store::active_wasm_path(dir, &stable_id))
                .await;
            return Err(format!("persist version history after rollback: {error}"));
        }
        if let Some(removed) = removed {
            let snapshot = plugin_store::snapshot_dir(dir, &stable_id, &removed.snapshot);
            if snapshot.exists() {
                let _ = std::fs::remove_dir_all(&snapshot);
            }
        }
        Ok(RollbackOutcome {
            stable_id,
            name,
            from_version: old_version,
            to_version: target.version,
        })
    }

    /// Active version, pending approval and backup history of a plugin.
    pub async fn plugin_version_report(&self, id: &str) -> Result<PluginVersionReport, String> {
        let dir = Path::new(&self.plugins_dir);
        let stable_id = self.resolve_plugin_stable_id(id).await?;
        let active_wasm = plugin_store::active_wasm_path(dir, &stable_id);
        let active_version = if active_wasm.exists() {
            Some(self.active_version_label(&stable_id).await)
        } else {
            None
        };
        let active_sha256 = std::fs::read(&active_wasm)
            .ok()
            .map(|bytes| plugin_store::sha256_hex(&bytes));
        let pending = plugin_store::read_pending_update(dir, &stable_id)?;
        let versions = plugin_store::read_version_index(dir, &stable_id)?.versions;
        let name = match &pending {
            Some(pending) => pending.name.clone(),
            None => self.plugin_display_name(&stable_id).await,
        };
        Ok(PluginVersionReport {
            stable_id,
            name,
            active_version,
            active_sha256,
            pending,
            versions,
        })
    }

    /// Restore the previous active files after a failed install transaction.
    fn restore_plugin_files(
        &self,
        dir: &Path,
        stable_id: &str,
        old_files: &plugin_store::PluginFiles,
    ) {
        if let Err(error) = plugin_store::write_active_files(dir, stable_id, old_files) {
            warn!(
                plugin = stable_id,
                %error,
                "failed to restore previous plugin files after a failed update"
            );
        }
    }

    /// Install `asset` as the active version of `stable_id`, backing up the
    /// current version first.
    ///
    /// The backup record is removed again when installing or loading the new
    /// version fails, so a failed update leaves neither half-installed files
    /// nor a false history entry.
    async fn install_plugin_asset(
        &self,
        stable_id: &str,
        name: &str,
        asset: &plugin_store::UpdateAsset,
        old_version: &str,
    ) -> Result<(), String> {
        let dir = Path::new(&self.plugins_dir);
        let old_files = plugin_store::read_active_files(dir, stable_id)?;
        let backup = plugin_store::save_version_backup(dir, stable_id, old_version, &old_files)?;

        if let Err(error) = plugin_store::write_active_files(dir, stable_id, &asset.files) {
            self.restore_plugin_files(dir, stable_id, &old_files);
            let _ = plugin_store::remove_version_backup(dir, stable_id, &backup);
            return Err(format!("install new plugin files: {error}"));
        }

        // Stop the old instance before loading the replacement so both cannot
        // serve under the same identity. Extension data is intentionally kept.
        self.unload_plugin_instance(stable_id).await;
        if let Err(error) = self
            .load_plugin_file(&plugin_store::active_wasm_path(dir, stable_id))
            .await
        {
            self.restore_plugin_files(dir, stable_id, &old_files);
            let _ = plugin_store::remove_version_backup(dir, stable_id, &backup);
            let reload_error = self
                .load_plugin_file(&plugin_store::active_wasm_path(dir, stable_id))
                .await
                .err();
            let mut message = format!(
                "new version of plugin '{}' ({}) failed to load: {error}",
                name, asset.version
            );
            if let Some(reload_error) = reload_error {
                message.push_str(&format!(
                    "; restoring the previous version also failed: {reload_error}"
                ));
            }
            return Err(message);
        }
        Ok(())
    }

    /// Unload one loaded plugin instance ahead of a same-id reload.
    ///
    /// Unlike `remove_plugin`, extension data and plugin files are kept: the
    /// plugin is being replaced, not removed.
    async fn unload_plugin_instance(&self, stable_id: &str) {
        let slots = self.plugins.read().await.clone();
        let Some(slot) = slots.into_iter().find(|slot| {
            Path::new(&slot.meta_snapshot().path)
                .file_stem()
                .and_then(|value| value.to_str())
                == Some(stable_id)
        }) else {
            return;
        };
        let meta = slot.meta_snapshot();
        let plugin_name = meta.info.name.clone();
        {
            let mut updated = meta;
            updated.enabled = false;
            updated.state = PluginState::Disabled;
            slot.update_meta(updated);
        }
        match slot.host.try_lock() {
            Ok(mut plugin) => {
                plugin.meta_mut().enabled = false;
                plugin.meta_mut().state = PluginState::Disabled;
                plugin.abort_timers();
                plugin.cleanup();
            }
            Err(_) => {
                slot.quarantine();
                warn!(
                    plugin = %plugin_name,
                    "plugin replaced while a call is still running; cleanup is deferred to instance drop"
                );
            }
        }
        self.plugins
            .write()
            .await
            .retain(|candidate| !Arc::ptr_eq(candidate, &slot));

        #[cfg(feature = "plugin-system")]
        {
            self.wasm_services.abort_plugin_timers(stable_id);
            self.wasm_services.remove_capabilities(&slot.instance_id);
            let removed = self
                .handler_owners
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&slot.instance_id);
            if let Some(methods) = removed {
                if let Ok(mut handlers) = self.api_handlers.lock() {
                    for method in methods {
                        handlers.remove(&format!("{}.{}", plugin_name, method));
                    }
                }
            }
            if let Ok(tx_guard) = self.plugin_tcp_tx.try_lock() {
                if let Some(ref tx) = *tx_guard {
                    let (reply, _rx) = std::sync::mpsc::channel();
                    let _ = tx.try_send(crate::plugin_tcp::PluginTcpCommand::RemovePlugin {
                        plugin_instance_id: slot.instance_id.clone(),
                        reply,
                    });
                }
            }
        }

        if let Some(handle) = self.http_handle.read().await.clone() {
            handle.unregister_plugin(&plugin_name);
        }
    }

    /// Return true only when at least one plugin is currently enabled and not quarantined.
    pub async fn has_plugins(&self) -> bool {
        self.plugins
            .read()
            .await
            .iter()
            .any(|slot| slot.meta_snapshot().enabled && !slot.is_quarantined())
    }

    pub async fn trigger(&self, event: &PluginEvent) -> Vec<PluginEventResult> {
        let slots = self.plugins.read().await.clone();
        if slots.is_empty() {
            return Vec::new();
        }

        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_millis(self.runtime.call_timeout_ms.max(1));
        let concurrency = self.runtime.max_event_concurrency.max(1);
        let mut pending = slots.iter().cloned();
        let mut tasks = tokio::task::JoinSet::new();

        let spawn_one = |tasks: &mut tokio::task::JoinSet<Option<PluginEventResult>>,
                         slot: PluginSlot| {
            let event = (*event).clone();
            let call_timeout_ms = self.runtime.call_timeout_ms;
            let timeout = std::time::Duration::from_millis(call_timeout_ms.max(1));
            // Unique identity for this call. The watchdog only quarantines
            // when this exact call still holds the execution gate, so a
            // watchdog that fires after a normal completion cannot interrupt a
            // later call on the same plugin.
            let call_id = NEXT_PLUGIN_CALL_ID.fetch_add(1, Ordering::Relaxed);
            let watchdog_slot = Arc::clone(&slot);
            let completed = Arc::new(AtomicBool::new(false));
            let completed_in_task = Arc::clone(&completed);
            tasks.spawn_blocking(move || {
                let _completed = PluginTaskCompletion(completed_in_task);
                let execution_deadline = std::time::Instant::now()
                    + std::time::Duration::from_millis(call_timeout_ms.max(1));
                let _execution =
                    match slot.wait_for_execution_until(execution_deadline, Some(call_id)) {
                        Ok(permit) => permit,
                        Err(reason) => {
                            warn!(%reason, "plugin event could not acquire its execution slot");
                            return None;
                        }
                    };
                let mut plugin = slot.lock().unwrap_or_else(|e| e.into_inner());
                if !plugin.meta().enabled {
                    return None;
                }
                let name = plugin.meta().info.name.clone();
                match plugin.trigger_event(&event) {
                    Ok(responses) if !responses.is_empty() => Some(PluginEventResult {
                        plugin_name: name,
                        responses,
                    }),
                    Ok(_) => None,
                    Err(error) => {
                        plugin.meta_mut().enabled = false;
                        plugin.meta_mut().state = PluginState::Error(error.clone());
                        slot.update_meta(plugin.meta().clone());
                        warn!(plugin = %name, %error, "plugin failed and was disabled");
                        None
                    }
                }
            });

            // Per-plugin wall-clock watchdog. Quarantining from the event-wide
            // deadline used to catch every plugin that happened to still be
            // executing (including healthy ones started later), so one slow
            // plugin disabled unrelated plugins until an operator re-enabled
            // them. Each call now carries its own deadline and interrupts only
            // its own slot.
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(timeout).await;
                    if completed.load(Ordering::Acquire) {
                        return;
                    }
                    if watchdog_slot.is_active_call(call_id) {
                        warn!(
                            plugin_instance = %watchdog_slot.instance_id,
                            timeout_ms = call_timeout_ms,
                            "plugin event exceeded its deadline; quarantining this plugin only"
                        );
                        watchdog_slot.quarantine();
                        return;
                    }
                    // Still queued behind another execution on this plugin.
                    // Keep watching: if this call later acquires the gate and
                    // hangs, the next tick quarantines it. The queued wait
                    // itself is bounded by the call deadline.
                    if watchdog_slot.is_quarantined() {
                        return;
                    }
                }
            });
        };

        for _ in 0..concurrency {
            let Some(slot) = pending.next() else {
                break;
            };
            spawn_one(&mut tasks, slot);
        }

        let mut results = Vec::new();
        while !tasks.is_empty() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                warn!(
                    timeout_ms = self.runtime.call_timeout_ms,
                    "plugin event deadline exceeded; per-plugin watchdogs decide quarantine"
                );
                // Do not quarantine every inflight slot here: tasks started
                // later in this event are still inside their own deadline.
                // Their watchdogs interrupt only the calls that actually
                // exceed it.
                tasks.abort_all();
                break;
            }

            match tokio::time::timeout(remaining, tasks.join_next()).await {
                Ok(Some(Ok(Some(result)))) => results.push(result),
                Ok(Some(Ok(None))) => {}
                Ok(Some(Err(error))) => warn!(%error, "plugin event task failed"),
                Ok(None) => break,
                Err(_) => {
                    warn!(
                        timeout_ms = self.runtime.call_timeout_ms,
                        "plugin event deadline exceeded; per-plugin watchdogs decide quarantine"
                    );
                    tasks.abort_all();
                    break;
                }
            }

            if let Some(slot) = pending.next() {
                spawn_one(&mut tasks, slot);
            }
        }
        results
    }

    pub async fn list_plugins(&self) -> Vec<PluginMeta> {
        self.plugins
            .read()
            .await
            .iter()
            .map(|slot| slot.meta_snapshot())
            .collect()
    }

    pub async fn call_plugin_api(
        &self,
        plugin_id: &str,
        method: &str,
        args: Vec<serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let slots = self.plugins.read().await.clone();
        let selected = slots.into_iter().find(|slot| slot.matches(plugin_id));
        let slot = selected.ok_or_else(|| format!("plugin '{plugin_id}' not found"))?;
        let method = method.to_string();
        let timeout = std::time::Duration::from_millis(self.runtime.call_timeout_ms.max(1));
        let call_slot = Arc::clone(&slot);
        let execution_timeout = timeout;
        let mut task = tokio::task::spawn_blocking(move || {
            let execution_deadline = std::time::Instant::now() + execution_timeout;
            let _execution = call_slot
                .wait_for_execution_until(execution_deadline, None)
                .map_err(|err| format!("{err:?}"))?;
            // The host mutex serializes API calls and the execution permit
            // admits a single in-flight call per plugin (see
            // MAX_CONCURRENT_PLUGIN_CALLS). True parallelism would require
            // PluginHost::call_api(&self) instead of &mut self, or an RwLock
            // with read-locks for API calls and a write-lock for lifecycle.
            call_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .call_api(&method, &args)
        });
        match tokio::time::timeout(timeout, &mut task).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(format!("plugin API task failed: {error}")),
            Err(_) => {
                // `spawn_blocking` cannot be aborted. `quarantine` increments
                // the Wasmtime epoch, which makes the guest trap at its next
                // epoch check instead of continuing to mutate state.
                slot.quarantine();
                // Give the guest a bounded window to observe the interrupt so
                // a caller that sees the timeout error cannot race a write
                // that is still about to happen.
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(500), &mut task).await;
                Err(format!(
                    "plugin API exceeded {} ms and the plugin was quarantined",
                    self.runtime.call_timeout_ms
                ))
            }
        }
    }

    pub async fn enable_plugin(&self, id: &str) -> Result<(), String> {
        self.set_enabled(id, true).await
    }

    pub async fn disable_plugin(&self, id: &str) -> Result<(), String> {
        self.set_enabled(id, false).await
    }

    async fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        for slot in self.plugins.read().await.clone() {
            if !slot.matches(id) {
                continue;
            }
            let mut plugin = slot.host.try_lock().map_err(|_| {
                format!("plugin '{id}' is busy; retry after the current call exits")
            })?;
            if enabled {
                slot.clear_quarantine();
            }
            plugin.meta_mut().enabled = enabled;
            plugin.meta_mut().state = if enabled {
                PluginState::Enabled
            } else {
                PluginState::Disabled
            };
            slot.update_meta(plugin.meta().clone());
            return Ok(());
        }
        Err(format!("plugin '{id}' not found"))
    }

    /// Remove a plugin from the registry. The plugin is disabled and unloaded,
    /// but its .wasm file, capability sidecar, and data directory are NOT deleted.
    /// Use `purge_plugin_data` to clean up files separately.
    pub async fn remove_plugin(&self, id: &str) -> Result<(), String> {
        let (slot, plugin_name, stable_id, instance_id) = {
            let slots = self.plugins.read().await;
            let slot = slots
                .iter()
                .find(|slot| slot.matches(id))
                .cloned()
                .ok_or_else(|| format!("plugin '{id}' not found"))?;
            let meta = slot.meta_snapshot();
            let path = std::path::PathBuf::from(&meta.path);
            let stable_id = path
                .file_stem()
                .and_then(|value| value.to_str())
                .ok_or_else(|| "plugin filename is not UTF-8".to_string())?
                .to_string();
            (
                slot.clone(),
                meta.info.name.clone(),
                stable_id,
                slot.instance_id.clone(),
            )
        };

        {
            let mut meta = slot.meta_snapshot();
            meta.enabled = false;
            meta.state = PluginState::Disabled;
            slot.update_meta(meta);
            match slot.host.try_lock() {
                Ok(mut plugin) => {
                    plugin.meta_mut().enabled = false;
                    plugin.meta_mut().state = PluginState::Disabled;
                    // Stop delayed callbacks before the component is dropped.
                    plugin.abort_timers();
                    plugin.cleanup();
                }
                Err(_) => {
                    slot.quarantine();
                    warn!(plugin = %plugin_name, "plugin removed while a call is still running; cleanup is deferred to instance drop");
                }
            }
        }
        self.plugins
            .write()
            .await
            .retain(|candidate| !Arc::ptr_eq(candidate, &slot));

        #[cfg(feature = "plugin-system")]
        {
            // Timers are keyed by the stable id (WASM file stem), which is the
            // name the WIT host uses. Cancel them through the shared services
            // registry so removal also works when the host lock is busy.
            let aborted = self.wasm_services.abort_plugin_timers(&stable_id);
            if aborted > 0 {
                tracing::info!(plugin = %stable_id, timers = aborted, "cancelled plugin timers");
            }
            self.wasm_services.remove_capabilities(&instance_id);
            let removed = self
                .wasm_services
                .extensions
                .remove_fields_by_plugin(&plugin_name)
                .await;
            if !removed.is_empty() {
                tracing::info!(plugin = %plugin_name, fields = ?removed, "removed extension fields");
            }
        }
        #[cfg(not(feature = "plugin-system"))]
        let _ = (&stable_id, &plugin_name);

        // Clean up TCP connections owned by the plugin
        {
            if let Ok(tx_guard) = self.plugin_tcp_tx.try_lock() {
                if let Some(ref tx) = *tx_guard {
                    let (reply, _rx) = std::sync::mpsc::channel();
                    if tx
                        .try_send(crate::plugin_tcp::PluginTcpCommand::RemovePlugin {
                            plugin_instance_id: instance_id.clone(),
                            reply,
                        })
                        .is_err()
                    {
                        warn!(plugin = %plugin_name, "TCP cleanup command could not be queued during plugin removal");
                    }
                }
            }
        }

        // Clean up registered handlers from the shared registry
        // Keys are prefixed with plugin_name to avoid cross-plugin collisions.
        {
            if let Ok(mut owners) = self.handler_owners.lock() {
                if let Some(methods) = owners.remove(&instance_id) {
                    if let Ok(mut handlers) = self.api_handlers.lock() {
                        for method in methods {
                            handlers.remove(&format!("{}.{}", plugin_name, method));
                        }
                    }
                }
            }
        }

        // Revoke HTTP routes and SSE streams owned by the plugin so an
        // unloaded plugin cannot keep serving traffic through the dynamic
        // router. Registrations are attributed to the plugin's real identity
        // when they are accepted, so this only touches its own endpoints.
        {
            let handle = self.http_handle.read().await.clone();
            if let Some(handle) = handle {
                handle.unregister_plugin(&plugin_name);
            }
        }

        info!(plugin = %plugin_name, stable_id = %stable_id,
            "plugin removed from registry; files and data retained. Use purge_plugin_data to delete them."
        );
        Ok(())
    }

    /// Permanently delete a plugin's .wasm file, capability sidecar, and data directory.
    /// The plugin must already be removed via `remove_plugin`.
    pub async fn purge_plugin_data(&self, id: &str) -> Result<(), String> {
        // Resolve the plugin path from the extension store — the plugin may no longer
        // be in the live registry.
        let stable_id = id.to_owned();
        let plugins_dir = self.plugins_dir.clone();
        let plugins_path = std::path::PathBuf::from(plugins_dir.as_str());
        let plugin_path = std::path::Path::new(&plugins_dir).join(format!("{stable_id}.wasm"));
        let sidecar = plugin_path.with_extension("capabilities.json");
        let manifest = plugin_store::active_manifest_path(&plugins_path, &stable_id);
        let pending_state = plugin_store::pending_state_path(&plugins_path, &stable_id);
        let pending_stage = plugin_store::pending_stage_dir(&plugins_path, &stable_id);
        let versions_root = plugin_store::versions_root(&plugins_path, &stable_id);
        let data_dir = std::path::Path::new("data/plugins").join(&stable_id);

        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let mut removed_any = false;
            for file in [&plugin_path, &sidecar, &manifest, &pending_state] {
                if file.exists() {
                    std::fs::remove_file(file)
                        .map_err(|e| format!("remove plugin file '{}': {e}", file.display()))?;
                    removed_any = true;
                }
            }
            for dir in [&pending_stage, &versions_root, &data_dir] {
                if dir.exists() {
                    std::fs::remove_dir_all(dir)
                        .map_err(|e| format!("remove plugin directory '{}': {e}", dir.display()))?;
                    removed_any = true;
                }
            }
            if !removed_any {
                return Err(format!("no files found for plugin '{stable_id}'"));
            }
            Ok(())
        })
        .await
        .map_err(|e| format!("plugin purge task failed: {e}"))??;
        Ok(())
    }

    pub async fn reload_plugins(&self) -> Result<usize, String> {
        if let Err(err) = self.cleanup_all().await {
            warn!(%err, "plugin cleanup during reload failed");
        }
        self.load_plugins().await
    }

    /// Shut down every loaded plugin. Returns an error when the cleanup task
    /// itself fails or a plugin still has an in-process call and therefore
    /// cannot be cleaned up; the shutdown path turns that into a non-zero exit.
    pub async fn cleanup_all(&self) -> Result<(), String> {
        let slots = {
            let mut guard = self.plugins.write().await;
            std::mem::take(&mut *guard)
        };
        let attempted = slots.len();
        let result = tokio::task::spawn_blocking(move || {
            let mut skipped = 0usize;
            for slot in slots {
                slot.quarantine();
                match slot.host.try_lock() {
                    Ok(mut plugin) => plugin.cleanup(),
                    Err(_) => {
                        skipped += 1;
                        warn!(
                            instance = %slot.instance_id,
                            "plugin cleanup skipped because an in-process call is still running"
                        );
                    }
                }
            }
            skipped
        })
        .await;
        #[cfg(feature = "plugin-system")]
        {
            self.wasm_services.clear_dynamic_registrations();
            if let Ok(mut capabilities) = self.wasm_services.capabilities.lock() {
                capabilities.clear();
            }
        }
        let skipped = result.map_err(|err| format!("plugin cleanup task failed: {err}"))?;
        if skipped > 0 {
            return Err(format!(
                "plugin cleanup skipped {skipped}/{attempted} plugin(s) with in-flight calls"
            ));
        }
        Ok(())
    }

    pub async fn register_cli_command(&self, command: CliCommand) -> Result<(), String> {
        let mut commands = self.cli_commands.lock().unwrap_or_else(|e| e.into_inner());
        if commands.contains_key(&command.name) {
            return Err(format!("CLI command '{}' already registered", command.name));
        }
        commands.insert(command.name.clone(), command);
        Ok(())
    }

    pub async fn execute_cli_command(
        &self,
        name: &str,
        args: &[&str],
        status: &crate::cli_status::CliStatus,
    ) -> Option<Vec<String>> {
        let handler = self
            .cli_commands
            .lock()
            .ok()?
            .get(name)
            .map(|command| Arc::clone(&command.handler))?;
        Some(handler(args, status))
    }

    pub async fn list_cli_commands(&self) -> Vec<CliCommand> {
        self.cli_commands
            .lock()
            .map(|commands| commands.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Look up a registered API handler by method name.
    /// Returns `None` if no handler is registered for the given method.
    pub fn get_api_handler(&self, method: &str) -> Option<api::PluginApiHandler> {
        self.api_handlers
            .lock()
            .ok()
            .and_then(|map| map.get(method).cloned())
    }
}

fn plugin_matches(meta: &PluginMeta, selector: &str) -> bool {
    Path::new(&meta.path)
        .file_stem()
        .and_then(|value| value.to_str())
        == Some(selector)
        || meta.info.name == selector
}

pub struct CliCommand {
    pub name: String,
    pub description: String,
    pub usage: String,
    /// 命令处理器。第二个参数是运行期状态句柄（`state.cli_status`）：
    /// 插件命令可借此锁定/禁用输入框并显示状态文字（`lock`/`update`/`unlock`）。
    pub handler: Arc<dyn Fn(&[&str], &crate::cli_status::CliStatus) -> Vec<String> + Send + Sync>,
}

impl std::fmt::Debug for CliCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliCommand")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("usage", &self.usage)
            .finish()
    }
}

impl Clone for CliCommand {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            description: self.description.clone(),
            usage: self.usage.clone(),
            handler: Arc::clone(&self.handler),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginEventResult {
    pub plugin_name: String,
    pub responses: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    /// Host double that blocks in guest-code position until its interrupt
    /// handle is fired. It lets the manager timeout path be tested without a
    /// real component or network access.
    struct BlockingHost {
        meta: PluginMeta,
        cancelled: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
        finished: Arc<AtomicBool>,
    }

    impl BlockingHost {
        fn block_until_interrupted(&self) {
            while !self.cancelled.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            self.finished.store(true, Ordering::Release);
        }
    }

    impl PluginHost for BlockingHost {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }
        fn meta_mut(&mut self) -> &mut PluginMeta {
            &mut self.meta
        }
        fn init(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn cleanup(&mut self) {}
        fn interrupt_handle(&self) -> Option<PluginInterruptHandle> {
            let cancelled = Arc::clone(&self.cancelled);
            Some(PluginInterruptHandle::new(move || {
                cancelled.store(true, Ordering::Release);
            }))
        }
        fn trigger_event(&mut self, _event: &PluginEvent) -> Result<Vec<String>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.block_until_interrupted();
            Ok(Vec::new())
        }
        fn call_api(
            &mut self,
            _method: &str,
            _args: &[serde_json::Value],
        ) -> Result<serde_json::Value, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.block_until_interrupted();
            Err("interrupted by timeout".to_string())
        }
    }

    /// Healthy host whose first call is held by the test until after the
    /// event-wide deadline has expired. It never exceeds its own per-call
    /// deadline, so it must not be quarantined when another plugin hangs.
    struct GatedHost {
        meta: PluginMeta,
        calls: Arc<AtomicUsize>,
        entered: Arc<AtomicUsize>,
        gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl PluginHost for GatedHost {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }
        fn meta_mut(&mut self) -> &mut PluginMeta {
            &mut self.meta
        }
        fn init(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn cleanup(&mut self) {}
        fn trigger_event(&mut self, _event: &PluginEvent) -> Result<Vec<String>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.fetch_add(1, Ordering::SeqCst);
            let (lock, condvar) = &*self.gate;
            let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                released = condvar.wait(released).unwrap_or_else(|e| e.into_inner());
            }
            Ok(vec!["healthy".to_string()])
        }
        fn call_api(
            &mut self,
            _method: &str,
            _args: &[serde_json::Value],
        ) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Null)
        }
    }

    fn gated_slot(
        name: &str,
        calls: &Arc<AtomicUsize>,
        entered: &Arc<AtomicUsize>,
        gate: &Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    ) -> PluginSlot {
        let meta = PluginMeta {
            info: PluginInfo::new(name, "0.1.0", "test", "gated host"),
            path: format!("{name}.wasm"),
            state: PluginState::Enabled,
            enabled: true,
        };
        PluginSlotInner::new(
            Box::new(GatedHost {
                meta,
                calls: Arc::clone(calls),
                entered: Arc::clone(entered),
                gate: Arc::clone(gate),
            }),
            format!("{name}@1"),
        )
    }

    /// Healthy but deliberately slow host used to stagger event concurrency so
    /// the gated plugin starts after the first task has already completed.
    struct SlowHost {
        meta: PluginMeta,
        calls: Arc<AtomicUsize>,
        delay: std::time::Duration,
    }

    impl PluginHost for SlowHost {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }
        fn meta_mut(&mut self) -> &mut PluginMeta {
            &mut self.meta
        }
        fn init(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn cleanup(&mut self) {}
        fn trigger_event(&mut self, _event: &PluginEvent) -> Result<Vec<String>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.delay);
            Ok(vec!["slow-but-healthy".to_string()])
        }
    }

    fn slow_slot(name: &str, delay: std::time::Duration, calls: &Arc<AtomicUsize>) -> PluginSlot {
        let meta = PluginMeta {
            info: PluginInfo::new(name, "0.1.0", "test", "slow healthy host"),
            path: format!("{name}.wasm"),
            state: PluginState::Enabled,
            enabled: true,
        };
        PluginSlotInner::new(
            Box::new(SlowHost {
                meta,
                calls: Arc::clone(calls),
                delay,
            }),
            format!("{name}@1"),
        )
    }

    fn release_gate(gate: &Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>) {
        let (lock, condvar) = &**gate;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        condvar.notify_all();
    }

    fn blocking_slot(
        cancelled: &Arc<AtomicBool>,
        calls: &Arc<AtomicUsize>,
        finished: &Arc<AtomicBool>,
    ) -> PluginSlot {
        let meta = PluginMeta {
            info: PluginInfo::new("blocking", "0.1.0", "test", "blocking host"),
            path: "blocking.wasm".to_string(),
            state: PluginState::Enabled,
            enabled: true,
        };
        PluginSlotInner::new(
            Box::new(BlockingHost {
                meta,
                cancelled: Arc::clone(cancelled),
                calls: Arc::clone(calls),
                finished: Arc::clone(finished),
            }),
            "blocking@1".to_string(),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn api_timeout_interrupts_guest_and_blocks_later_calls() {
        let runtime = WasmRuntimeConfig {
            call_timeout_ms: 50,
            ..WasmRuntimeConfig::default()
        };
        let manager = PluginManager::new(
            "",
            Arc::new(crate::extensions::ExtensionManager::new_in_memory()),
            runtime,
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let slot = blocking_slot(&cancelled, &calls, &finished);
        manager.plugins.write().await.push(Arc::clone(&slot));

        let error = manager
            .call_plugin_api("blocking", "slow", Vec::new())
            .await
            .expect_err("blocked call must hit the timeout");
        assert!(error.contains("exceeded"), "{error}");
        assert!(
            cancelled.load(Ordering::Acquire),
            "timeout must interrupt the running guest"
        );

        for _ in 0..100 {
            if finished.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            finished.load(Ordering::Acquire),
            "interrupted call must leave the guest promptly"
        );
        assert!(slot.is_quarantined());

        let calls_after_timeout = calls.load(Ordering::SeqCst);
        assert_eq!(calls_after_timeout, 1);

        let error = manager
            .call_plugin_api("blocking", "slow", Vec::new())
            .await
            .expect_err("a quarantined plugin must reject new calls");
        assert!(error.contains("Quarantined"), "{error}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            calls_after_timeout,
            "quarantined plugin must not execute another call"
        );

        let results = manager
            .trigger(&PluginEvent::UserConnect {
                user_id: 1,
                user_name: "test".to_string(),
                user_ip: "127.0.0.1".to_string(),
            })
            .await;
        assert!(results.is_empty());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            calls_after_timeout,
            "quarantined plugin must not receive later events"
        );
    }

    /// P2-4 negative control: when one plugin hangs, the event-wide deadline
    /// must not quarantine unrelated plugins that are still executing inside
    /// their own per-call deadline. Only the timed-out slot is interrupted;
    /// healthy plugins keep serving later events.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn event_deadline_quarantines_only_the_plugin_that_timed_out() {
        let runtime = WasmRuntimeConfig {
            call_timeout_ms: 1_000,
            max_event_concurrency: 2,
            ..WasmRuntimeConfig::default()
        };
        let manager = PluginManager::new(
            "",
            Arc::new(crate::extensions::ExtensionManager::new_in_memory()),
            runtime,
        );

        // A: hangs until its own watchdog interrupts it.
        let a_cancelled = Arc::new(AtomicBool::new(false));
        let a_calls = Arc::new(AtomicUsize::new(0));
        let a_finished = Arc::new(AtomicBool::new(false));
        let a = blocking_slot(&a_cancelled, &a_calls, &a_finished);

        // B: finishes 500 ms into the event and lets C start afterwards.
        let b_calls = Arc::new(AtomicUsize::new(0));
        let b = slow_slot("healthy-b", std::time::Duration::from_millis(500), &b_calls);

        // C: healthy but gated, so it is still running at the event-wide
        // deadline while staying well inside its own per-call deadline.
        let c_calls = Arc::new(AtomicUsize::new(0));
        let c_entered = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let c = gated_slot("healthy-c", &c_calls, &c_entered, &gate);

        manager
            .plugins
            .write()
            .await
            .extend([Arc::clone(&a), Arc::clone(&b), Arc::clone(&c)]);

        let event = PluginEvent::UserConnect {
            user_id: 1,
            user_name: "test".to_string(),
            user_ip: "127.0.0.1".to_string(),
        };

        let results =
            tokio::time::timeout(std::time::Duration::from_secs(5), manager.trigger(&event))
                .await
                .expect("the event must return at its deadline");
        assert!(
            results
                .iter()
                .any(|result| result.plugin_name == "healthy-b"),
            "the fast healthy plugin must have completed"
        );
        for _ in 0..100 {
            if a.is_quarantined() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(a.is_quarantined(), "the hung plugin must be quarantined");
        assert!(
            !c.is_quarantined(),
            "a healthy plugin still inside its own deadline must not be quarantined"
        );

        // Release C's first call: it finishes normally before its watchdog.
        release_gate(&gate);
        for _ in 0..200 {
            if c_calls.load(Ordering::SeqCst) == 1 && c.inflight.load(Ordering::Acquire) == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            c_calls.load(Ordering::SeqCst),
            1,
            "the gated plugin must have executed exactly once"
        );
        assert!(
            !c.is_quarantined(),
            "finishing after the event-wide deadline but within its own deadline must stay healthy"
        );

        let results =
            tokio::time::timeout(std::time::Duration::from_secs(5), manager.trigger(&event))
                .await
                .expect("the follow-up event must complete");
        assert!(
            results
                .iter()
                .any(|result| result.plugin_name == "healthy-c"),
            "the healthy plugin must still serve later events"
        );
        assert_eq!(
            c_calls.load(Ordering::SeqCst),
            2,
            "the healthy plugin's later call must execute"
        );
        assert_eq!(
            a_calls.load(Ordering::SeqCst),
            1,
            "the quarantined plugin must not receive another event"
        );
    }
}
