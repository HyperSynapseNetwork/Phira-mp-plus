//! Phira-mp+ Plugin SDK
//!
//! This crate provides the `wit_bindgen!` macro for developing WIT/component-model
//! WASM plugins for Phira-mp+. The server has removed the JSON-memory bridge and
//! requires WIT components.
//!
//! # Usage
//!
//! ```ignore
//! phira_plugin_sdk::wit_bindgen!("phira-plugin-v3");
//! export!(MyPlugin);
//!
//! struct MyPlugin;
//!
//! // `Guest` and `export!` are emitted by `wit_bindgen!`; implement `Guest`.
//! impl Guest for MyPlugin {
//!     fn init() -> Result<(), String> { Ok(()) }
//!     fn get_info() -> PluginInfo {
//!         PluginInfo {
//!             name: "my-plugin".to_string(),
//!             version: "0.1.0".to_string(),
//!             author: "your-name".to_string(),
//!             description: "My plugin".to_string(),
//!         }
//!     }
//!     fn cleanup() {}
//!     fn on_event(_event: PluginEvent) -> Result<bool, String> { Ok(false) }
//!     fn on_api(_method: String, _args: Vec<JsonValue>) -> ApiResult {
//!         ApiResult::Ok(JsonValue::Null)
//!     }
//! }
//! ```
//!
//! The snippet is documentation-only (`ignore`): a real crate also needs the
//! generated JSON helpers. See `phira-mp-plus-server/tests/test-plugin/` for a
//! compilable reference implementation.
//!
//! Requires `wit-bindgen` in Cargo.toml:
//! ```toml
//! [dependencies]
//! wit-bindgen = "0.57"
//! ```

/// Generate WIT bindings for a plugin.
///
/// This macro wraps `wit_bindgen::generate!` with a canonical WIT file path.
/// It generates typed guest stubs that call host functions through the
/// component model.
///
/// Usage:
/// ```ignore
/// // Default: sibling `../wit/phira-plugin.wit` next to the guest crate
/// phira_plugin_sdk::wit_bindgen!("phira-plugin-v3");
///
/// // Explicit path (vendored WIT, sub-crates, monorepos)
/// phira_plugin_sdk::wit_bindgen!("phira-plugin-v3", "wit/phira-plugin.wit");
/// ```
#[macro_export]
macro_rules! wit_bindgen {
    ($world:expr) => {
        $crate::wit_bindgen!($world, "../wit/phira-plugin.wit");
    };
    ($world:expr, $path:expr) => {
        wit_bindgen::generate!({
            path: $path,
            world: $world,
        });
    };
}
