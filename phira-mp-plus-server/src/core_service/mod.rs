//! Transport-neutral query and command entry point.
//!
//! The service is the future single entry for CLI, OpenUDS and WIT callers:
//! every transport converts its wire payload into a [`CoreRequest`] and calls
//! [`CoreService::dispatch`] (or the read-only [`CoreService::query`] /
//! mutating [`CoreService::command`] variants). Handlers are registered by
//! method name in a [`CoreRegistry`], which rejects duplicate registrations and
//! returns an explicit error for unknown methods.
//!
//! The local control channel, OpenUDS read-only commands and the WIT host
//! read-only state queries are served through this registry; the query engine
//! (`server::query`) and OpenUDS command handlers remain the single
//! implementations behind the registered handlers.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(unix)]
pub mod openuds;
pub mod state_query;

/// Whether a registered method reads state or mutates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MethodKind {
    /// Read-only method; safe to call from a read-only entry point.
    Query,
    /// State-mutating method.
    Command,
}

impl MethodKind {
    /// Stable name used in error messages and transports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Command => "command",
        }
    }
}

/// A request routed through a [`CoreService`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreRequest {
    /// Fully-qualified method name, for example `rooms.list` or `room.create`.
    pub method: String,
    /// Positional JSON arguments, matching the existing query dispatch shape.
    #[serde(default)]
    pub args: Vec<Value>,
}

impl CoreRequest {
    /// Build a request with the given method name and arguments.
    pub fn new(method: impl Into<String>, args: Vec<Value>) -> Self {
        Self {
            method: method.into(),
            args,
        }
    }
}

/// A successful response from a [`CoreService`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreResponse {
    /// Method result as JSON.
    pub result: Value,
}

impl CoreResponse {
    /// Wrap a handler result in a response envelope.
    pub fn new(result: Value) -> Self {
        Self { result }
    }
}

/// Errors returned by the unified service entry point.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    /// No handler is registered for the method.
    #[error("unknown core service method '{method}'")]
    UnknownMethod { method: String },
    /// The method name is already registered.
    #[error("core service method '{method}' is already registered")]
    DuplicateMethod { method: String },
    /// The method was invoked as the wrong kind.
    #[error("core service method '{method}' is a {registered} method, not {requested}")]
    MethodKindMismatch {
        method: String,
        registered: &'static str,
        requested: &'static str,
    },
    /// The handler returned an error.
    #[error("core service method '{method}' failed: {message}")]
    Handler { method: String, message: String },
}

/// Recover the plain handler message from a [`CoreError`].
///
/// Transport adapters preserve the error strings callers observed before they
/// routed through the core service, so handler failures are unwrapped back to
/// their original message while registry-level failures keep their own text.
pub(crate) fn handler_message(error: CoreError) -> String {
    match error {
        CoreError::Handler { message, .. } => message,
        other => other.to_string(),
    }
}

/// A handler for one registered method.
#[async_trait]
pub trait CoreHandler: Send + Sync {
    /// Invoke the handler with positional JSON arguments.
    ///
    /// A returned `String` is wrapped in [`CoreError::Handler`] with the method
    /// name by the registry, so handlers do not need to know their own name.
    async fn call(&self, args: &[Value]) -> Result<Value, String>;
}

/// The unified query/command entry point used by every transport.
#[async_trait]
pub trait CoreService: Send + Sync {
    /// Dispatch a request to the handler registered for its method, regardless
    /// of whether the method is a query or a command.
    async fn dispatch(&self, request: CoreRequest) -> Result<CoreResponse, CoreError>;

    /// Invoke a read-only query by method name.
    async fn query(&self, method: &str, args: &[Value]) -> Result<Value, CoreError>;

    /// Invoke a state-mutating command by method name.
    async fn command(&self, method: &str, args: &[Value]) -> Result<Value, CoreError>;
}

struct RegistryEntry {
    kind: MethodKind,
    handler: Arc<dyn CoreHandler>,
}

/// Method registry backing [`CoreService`].
///
/// Registration is append-only: the first handler registered for a name wins
/// and later registrations for the same name fail with
/// [`CoreError::DuplicateMethod`].
#[derive(Default)]
pub struct CoreRegistry {
    entries: BTreeMap<String, RegistryEntry>,
}

impl CoreRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a handler for `method`.
    ///
    /// Returns [`CoreError::DuplicateMethod`] when the method is already
    /// registered, without replacing the existing handler.
    pub fn register(
        &mut self,
        method: impl Into<String>,
        kind: MethodKind,
        handler: Arc<dyn CoreHandler>,
    ) -> Result<(), CoreError> {
        let method = method.into();
        if self.entries.contains_key(&method) {
            return Err(CoreError::DuplicateMethod { method });
        }
        self.entries.insert(method, RegistryEntry { kind, handler });
        Ok(())
    }

    /// Iterate over registered methods and their kinds, sorted by name.
    pub fn registered_methods(&self) -> impl Iterator<Item = (&str, MethodKind)> + '_ {
        self.entries
            .iter()
            .map(|(method, entry)| (method.as_str(), entry.kind))
    }

    async fn call(
        &self,
        method: &str,
        args: &[Value],
        expected: Option<MethodKind>,
    ) -> Result<Value, CoreError> {
        let entry = self
            .entries
            .get(method)
            .ok_or_else(|| CoreError::UnknownMethod {
                method: method.to_string(),
            })?;
        if let Some(expected) = expected {
            if entry.kind != expected {
                return Err(CoreError::MethodKindMismatch {
                    method: method.to_string(),
                    registered: entry.kind.as_str(),
                    requested: expected.as_str(),
                });
            }
        }
        entry
            .handler
            .call(args)
            .await
            .map_err(|message| CoreError::Handler {
                method: method.to_string(),
                message,
            })
    }
}

#[async_trait]
impl CoreService for CoreRegistry {
    async fn dispatch(&self, request: CoreRequest) -> Result<CoreResponse, CoreError> {
        let result = self.call(&request.method, &request.args, None).await?;
        Ok(CoreResponse::new(result))
    }

    async fn query(&self, method: &str, args: &[Value]) -> Result<Value, CoreError> {
        self.call(method, args, Some(MethodKind::Query)).await
    }

    async fn command(&self, method: &str, args: &[Value]) -> Result<Value, CoreError> {
        self.call(method, args, Some(MethodKind::Command)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct EchoHandler;

    #[async_trait]
    impl CoreHandler for EchoHandler {
        async fn call(&self, args: &[Value]) -> Result<Value, String> {
            Ok(json!(args))
        }
    }

    struct FailingHandler;

    #[async_trait]
    impl CoreHandler for FailingHandler {
        async fn call(&self, _args: &[Value]) -> Result<Value, String> {
            Err("boom".to_string())
        }
    }

    fn registry_with_echo() -> CoreRegistry {
        let mut registry = CoreRegistry::new();
        registry
            .register("test.echo", MethodKind::Query, Arc::new(EchoHandler))
            .expect("first registration succeeds");
        registry
    }

    #[tokio::test]
    async fn dispatch_routes_to_the_registered_handler() {
        let registry = registry_with_echo();
        let response = registry
            .dispatch(CoreRequest::new("test.echo", vec![json!(1), json!("two")]))
            .await
            .expect("registered method must dispatch");
        assert_eq!(response.result, json!([1, "two"]));
    }

    #[tokio::test]
    async fn dispatch_rejects_unknown_methods_with_the_method_name() {
        let registry = registry_with_echo();
        let error = registry
            .dispatch(CoreRequest::new("test.missing", Vec::new()))
            .await
            .expect_err("unknown method must fail");
        match error {
            CoreError::UnknownMethod { method } => assert_eq!(method, "test.missing"),
            other => panic!("expected UnknownMethod, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_registration_is_rejected_and_keeps_the_first_handler() {
        let mut registry = registry_with_echo();
        let error = registry
            .register("test.echo", MethodKind::Command, Arc::new(FailingHandler))
            .expect_err("duplicate registration must fail");
        match error {
            CoreError::DuplicateMethod { method } => assert_eq!(method, "test.echo"),
            other => panic!("expected DuplicateMethod, got {other:?}"),
        }

        let methods = registry.registered_methods().collect::<Vec<_>>();
        assert_eq!(methods, vec![("test.echo", MethodKind::Query)]);
    }

    #[tokio::test]
    async fn handler_errors_are_wrapped_with_the_method_name() {
        let mut registry = CoreRegistry::new();
        registry
            .register("test.fail", MethodKind::Command, Arc::new(FailingHandler))
            .expect("registration succeeds");
        let error = registry
            .command("test.fail", &[])
            .await
            .expect_err("handler failure must be reported");
        match error {
            CoreError::Handler { method, message } => {
                assert_eq!(method, "test.fail");
                assert_eq!(message, "boom");
            }
            other => panic!("expected Handler, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn query_rejects_command_methods() {
        let mut registry = CoreRegistry::new();
        registry
            .register("test.write", MethodKind::Command, Arc::new(EchoHandler))
            .expect("registration succeeds");
        let error = registry
            .query("test.write", &[])
            .await
            .expect_err("a command method must not answer queries");
        match error {
            CoreError::MethodKindMismatch {
                method,
                registered,
                requested,
            } => {
                assert_eq!(method, "test.write");
                assert_eq!(registered, "command");
                assert_eq!(requested, "query");
            }
            other => panic!("expected MethodKindMismatch, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn command_path_rejects_query_only_methods() {
        let mut registry = CoreRegistry::new();
        registry
            .register("test.write", MethodKind::Query, Arc::new(EchoHandler))
            .expect("registration succeeds");
        let error = registry
            .command("test.write", &[])
            .await
            .expect_err("a query method must not run as a command");
        match error {
            CoreError::MethodKindMismatch {
                method,
                registered,
                requested,
            } => {
                assert_eq!(method, "test.write");
                assert_eq!(registered, "query");
                assert_eq!(requested, "command");
            }
            other => panic!("expected MethodKindMismatch, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_accepts_query_and_command_methods() {
        let mut registry = CoreRegistry::new();
        registry
            .register("test.read", MethodKind::Query, Arc::new(EchoHandler))
            .expect("query registration succeeds");
        registry
            .register("test.write", MethodKind::Command, Arc::new(EchoHandler))
            .expect("command registration succeeds");

        assert_eq!(
            registry
                .query("test.read", &[])
                .await
                .expect("query method runs"),
            json!([])
        );
        assert_eq!(
            registry
                .command("test.write", &[])
                .await
                .expect("command method runs"),
            json!([])
        );
        assert_eq!(
            registry
                .dispatch(CoreRequest::new("test.write", vec![json!(7)]))
                .await
                .expect("dispatch accepts commands")
                .result,
            json!([7])
        );
    }

    #[test]
    fn request_and_response_round_trip_through_json() {
        let request = CoreRequest::new("rooms.list", vec![json!({"limit": 5})]);
        let encoded = serde_json::to_string(&request).expect("request serializes");
        let decoded: CoreRequest = serde_json::from_str(&encoded).expect("request parses");
        assert_eq!(decoded, request);

        let bare: CoreRequest =
            serde_json::from_str(r#"{"method":"rooms.list"}"#).expect("args default to empty");
        assert!(bare.args.is_empty());

        let response = CoreResponse::new(json!({"ok": true}));
        let encoded = serde_json::to_string(&response).expect("response serializes");
        let decoded: CoreResponse = serde_json::from_str(&encoded).expect("response parses");
        assert_eq!(decoded, response);
    }

    #[test]
    fn registered_methods_are_sorted_by_name() {
        let mut registry = CoreRegistry::new();
        registry
            .register("test.b", MethodKind::Query, Arc::new(EchoHandler))
            .expect("registration succeeds");
        registry
            .register("test.a", MethodKind::Command, Arc::new(EchoHandler))
            .expect("registration succeeds");
        let methods = registry.registered_methods().collect::<Vec<_>>();
        assert_eq!(
            methods,
            vec![
                ("test.a", MethodKind::Command),
                ("test.b", MethodKind::Query)
            ]
        );
    }
}
