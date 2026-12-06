//! PLG-03: a timed-out WASM call must actually stop executing.
//!
//! The manager enforces the wall-clock timeout by incrementing the Wasmtime
//! engine epoch. These tests use the real `test-plugin.component.wasm` fixture
//! (rebuilt by the check job) and its `spin`/`spin-write` methods, which
//! busy-wait on the host clock. Fuel is disabled so only epoch interruption can
//! stop the guest.

#![cfg(feature = "wit-bindgen")]

use phira_mp_plus_server::extensions::ExtensionManager;
use phira_mp_plus_server::plugin::{PluginInterruptHandle, WasmRuntimeConfig};
use phira_mp_plus_server::wasm_host::WitPluginComponent;
use phira_mp_plus_server::wit_host::WitHostContext;
use phira_mp_plus_server_api as api;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn wasm_path() -> PathBuf {
    workspace_root().join("phira-mp-plus-server/tests/test-plugin.component.wasm")
}

fn mock_context() -> (Arc<WitHostContext>, Arc<ExtensionManager>) {
    let state_query =
        api::ServerStateQuery::new(|method: &str, args: &[serde_json::Value]| match method {
            "rooms.list" => Ok(json!([{ "name": "test-room", "player_count": 1 }])),
            "user_name" => Ok(json!({
                "user_id": args.first().and_then(|v| v.as_i64()).unwrap_or(0),
                "name": "test-user"
            })),
            _ => Err(format!("mock: unknown method {method}")),
        });
    let extensions = Arc::new(ExtensionManager::new_in_memory());
    let context = Arc::new(WitHostContext {
        state_query,
        extensions: Arc::clone(&extensions),
        ban_manager: Arc::new(phira_mp_plus_server::ban::BanManager::new(Arc::clone(
            &extensions,
        ))),
        event_bus: Arc::new(phira_mp_plus_server::event_bus::EventBus::new(1024)),
        capabilities: Arc::new(phira_mp_plus_server::wasm_host_helpers::default_capabilities()),
        send_chat: None,
        http_timeout_secs: 10,
        http_max_body: 1024 * 1024,
        http_allow_private_network: false,
        node_key: Arc::new(phira_mp_plus_server::crypto::NodeKey::from_secret(b"test")),
        timers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        timer_callback: None,
        tcp: None,
        tcp_callback: None,
        room_state_query: None,
        api_handlers: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        services_handlers: None,
        handler_owners: None,
        api_forward: None,
    });
    (context, extensions)
}

fn load_component() -> (WitPluginComponent, Arc<ExtensionManager>) {
    let bytes = std::fs::read(wasm_path()).expect("WASM fixture must be built before tests");
    let (context, extensions) = mock_context();
    let runtime = WasmRuntimeConfig {
        // Force epoch interruption to be the only way to stop the guest.
        fuel_per_call: 0,
        ..WasmRuntimeConfig::default()
    };
    let mut component =
        WitPluginComponent::from_bytes_ctx(&bytes, "test-plugin".into(), context, runtime)
            .expect("test fixture must load");
    component.call_init().expect("fixture init must succeed");
    (component, extensions)
}

fn register_test_state(runtime: &tokio::runtime::Runtime, extensions: &ExtensionManager) {
    runtime
        .block_on(extensions.register_user_field(
            "test-state",
            "",
            "test-plugin",
            "PLG-03 side-effect marker",
        ))
        .expect("test field registration must succeed");
}

/// Keep incrementing the Wasmtime epoch until the call returns. Repeated
/// increments make the test robust to the watchdog firing before the guest call
/// arms its per-call deadline; the first increment after arming traps it.
fn spawn_epoch_watchdog(
    interrupt: PluginInterruptHandle,
    initial_delay: Duration,
) -> (Arc<AtomicBool>, JoinHandle<()>) {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let watchdog = std::thread::spawn(move || {
        std::thread::sleep(initial_delay);
        while !stop_flag.load(Ordering::Acquire) {
            interrupt.interrupt();
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    (stop, watchdog)
}

#[test]
fn epoch_interrupt_traps_spinning_guest() {
    let (mut component, _extensions) = load_component();
    let (stop, watchdog) =
        spawn_epoch_watchdog(component.interrupt_handle(), Duration::from_millis(150));

    let started = Instant::now();
    let result = component.call_api("spin", &[json!(5_000)]);
    let elapsed = started.elapsed();
    stop.store(true, Ordering::Release);
    watchdog.join().expect("watchdog thread must not panic");

    assert!(
        result.is_err(),
        "the epoch increment must trap the spinning guest, got {result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "guest was not interrupted promptly: {elapsed:?}"
    );
}

#[test]
fn timed_out_guest_cannot_write_after_the_caller_gives_up() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let (mut component, extensions) = load_component();
    register_test_state(&runtime, &extensions);

    // Positive control: the fixture really writes the marker when it is
    // allowed to finish. Without this, the negative assertion below could pass
    // for the wrong reason (missing capability / unregistered field).
    let written = component
        .call_api("spin-write", &[json!(0)])
        .expect("short spin-write must succeed");
    assert_eq!(written, json!("written"));
    assert_eq!(
        runtime.block_on(extensions.get_user_extra(1, "test-state")),
        Some("written".to_string())
    );

    runtime
        .block_on(extensions.set_user_extra(1, "test-state", "before".to_string()))
        .expect("host can reset the marker");

    let interrupt: PluginInterruptHandle = component.interrupt_handle();
    let (stop, watchdog) = spawn_epoch_watchdog(interrupt, Duration::from_millis(100));

    let started = Instant::now();
    let result = component.call_api("spin-write", &[json!(2_000)]);
    let elapsed = started.elapsed();
    stop.store(true, Ordering::Release);
    watchdog.join().expect("watchdog thread must not panic");

    assert!(result.is_err(), "timed-out call must return an error");
    assert!(
        elapsed < Duration::from_secs(2),
        "guest was not interrupted promptly: {elapsed:?}"
    );

    // If the guest ignored the epoch trap, it would write "written" when its
    // busy-wait finishes. Wait past that point and verify the marker is intact.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        runtime.block_on(extensions.get_user_extra(1, "test-state")),
        Some("before".to_string()),
        "an interrupted guest must not write extension state after the timeout"
    );
}
