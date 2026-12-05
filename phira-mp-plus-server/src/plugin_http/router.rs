use axum::http::{Method, Uri};
use serde_json::Value;
use std::sync::Arc;

pub type HttpHandler =
    Arc<dyn Fn(Option<Value>, Vec<String>) -> Result<Value, (u16, String)> + Send + Sync>;

struct RouteEntry {
    pattern: String,
    /// Plugin that owns this route; `None` for host-registered routes.
    plugin: Option<String>,
    /// HTTP method restriction; `None` matches every method.
    method: Option<Method>,
    handler: HttpHandler,
}

#[derive(Default)]
pub struct DynamicRouter {
    entries: Vec<RouteEntry>,
}

impl DynamicRouter {
    /// Register an unowned, method-agnostic route.
    pub fn add(&mut self, pattern: &str, handler: HttpHandler) -> Result<String, String> {
        self.add_with_meta(pattern, None, None, handler)
    }

    /// Register a route with ownership and method metadata.
    ///
    /// A route slot is identified by `(pattern, method)`, so the same path can
    /// serve different methods. Re-registering a slot owned by the same
    /// plugin replaces its handler; another plugin (or the host) cannot take
    /// over an existing slot. Rejected registrations leave the previous entry
    /// untouched.
    pub fn add_with_meta(
        &mut self,
        pattern: &str,
        plugin: Option<&str>,
        method: Option<Method>,
        handler: HttpHandler,
    ) -> Result<String, String> {
        let pattern = validate_route_path(pattern)?;
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.pattern == pattern && entry.method == method)
        {
            if entry.plugin.as_deref() != plugin {
                let owner = entry.plugin.as_deref().unwrap_or("the host");
                let method = method
                    .as_ref()
                    .map_or_else(|| "*".to_string(), |method| method.to_string());
                return Err(format!(
                    "route slot {method} {pattern} is already owned by {owner}"
                ));
            }
            entry.handler = handler;
        } else {
            self.entries.push(RouteEntry {
                pattern: pattern.clone(),
                plugin: plugin.map(str::to_string),
                method,
                handler,
            });
        }
        Ok(pattern)
    }

    /// Resolve a request. Method-qualified routes win over method-agnostic
    /// routes registered for the same pattern; a method-agnostic route matches
    /// every method.
    pub fn resolve(&self, method: &Method, uri: &Uri) -> Option<(HttpHandler, Vec<String>)> {
        let path = uri.path();
        self.entries
            .iter()
            .filter(|entry| entry.method.as_ref() == Some(method))
            .find_map(|entry| {
                match_route(&entry.pattern, path).map(|params| (Arc::clone(&entry.handler), params))
            })
            .or_else(|| {
                self.entries
                    .iter()
                    .filter(|entry| entry.method.is_none())
                    .find_map(|entry| {
                        match_route(&entry.pattern, path)
                            .map(|params| (Arc::clone(&entry.handler), params))
                    })
            })
    }

    /// Remove every route owned by `plugin` and return how many were removed.
    pub fn remove_plugin(&mut self, plugin: &str) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|entry| entry.plugin.as_deref() != Some(plugin));
        before - self.entries.len()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Validate and normalize a plugin-supplied route pattern.
///
/// Registration must fail closed: a typo or a URI fragment cannot silently
/// become a route that matches something else.
pub(super) fn validate_route_path(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("route path must not be empty".to_string());
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(format!(
            "route path '{trimmed}' must not contain whitespace"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!(
            "route path '{trimmed}' must not contain control characters"
        ));
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err(format!(
            "route path '{trimmed}' must not contain a query or fragment"
        ));
    }
    if trimmed == "/" {
        return Err("route path must not be the root path".to_string());
    }
    Ok(normalize_route_path(trimmed))
}

pub(super) fn normalize_route_path(path: &str) -> String {
    let path = path.trim();
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

fn match_route(pattern: &str, path: &str) -> Option<Vec<String>> {
    let pattern_segments: Vec<_> = pattern.split('/').collect();
    let path_segments: Vec<_> = path.split('/').collect();
    if pattern_segments.len() != path_segments.len() {
        return None;
    }

    let mut params = Vec::new();
    for (pattern, value) in pattern_segments.iter().zip(path_segments) {
        let parameter = (pattern.starts_with('<') && pattern.ends_with('>'))
            || (pattern.starts_with('{') && pattern.ends_with('}'))
            || (pattern.starts_with(':'));
        if parameter {
            params.push(percent_decode(value));
        } else if *pattern != value {
            return None;
        }
    }
    Some(params)
}

/// Decode percent-encoded path segments (e.g. room names with spaces or
/// non-ASCII characters) without pulling in a new dependency.
fn percent_decode(value: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::{match_route, percent_decode, validate_route_path, DynamicRouter, HttpHandler};
    use axum::http::{Method, Uri};
    use serde_json::{json, Value};
    use std::sync::Arc;

    fn tagged_handler(tag: &'static str) -> HttpHandler {
        Arc::new(move |_, _| Ok(json!({"tag": tag})))
    }

    fn resolve_tag(router: &DynamicRouter, method: Method, path: &str) -> Option<Value> {
        let uri: Uri = path.parse().unwrap();
        router
            .resolve(&method, &uri)
            .map(|(handler, params)| handler(None, params).unwrap())
    }

    #[test]
    fn route_params_are_percent_decoded() {
        assert_eq!(
            match_route("/api/rooms/:name", "/api/rooms/%E6%88%BF%E9%97%B4%20A"),
            Some(vec!["房间 A".to_string()])
        );
        assert_eq!(percent_decode("a+b"), "a+b");
        assert_eq!(percent_decode("bad%2"), "bad%2");
    }

    #[test]
    fn extracts_angle_and_brace_parameters() {
        assert_eq!(
            match_route("/rooms/<room>/users/{user}", "/rooms/alpha/users/42"),
            Some(vec!["alpha".to_string(), "42".to_string()])
        );
    }

    #[test]
    fn rejects_different_paths() {
        assert_eq!(match_route("/rooms/<room>", "/users/alpha"), None);
    }

    #[test]
    fn normalizes_missing_leading_slash() {
        let mut router = DynamicRouter::default();
        router
            .add("api/hello", Arc::new(|_, _| Ok(json!({"handler": 1}))))
            .unwrap();
        let uri: Uri = "/api/hello".parse().unwrap();
        assert!(router.resolve(&Method::GET, &uri).is_some());
    }

    #[test]
    fn duplicate_registration_replaces_handler() {
        let mut router = DynamicRouter::default();
        router
            .add("/api/hello", Arc::new(|_, _| Ok(json!({"handler": 1}))))
            .unwrap();
        router
            .add("/api/hello", Arc::new(|_, _| Ok(json!({"handler": 2}))))
            .unwrap();

        let uri: Uri = "/api/hello".parse().unwrap();
        let (handler, params) = router.resolve(&Method::GET, &uri).unwrap();
        assert_eq!(handler(None, params).unwrap(), json!({"handler": 2}));
    }

    #[test]
    fn rejects_empty_or_malformed_route_patterns() {
        for path in ["", "   ", "/api/x?debug=1", "/api/x#frag", "/api/\n/x", "/"] {
            assert!(
                validate_route_path(path).is_err(),
                "path {path:?} should be rejected"
            );
        }
        assert_eq!(
            validate_route_path(" api/hello ").unwrap(),
            "/api/hello".to_string()
        );
    }

    #[test]
    fn method_restricted_route_only_matches_its_method() {
        let mut router = DynamicRouter::default();
        router
            .add_with_meta(
                "/api/hello",
                Some("plugin-a"),
                Some(Method::GET),
                tagged_handler("get"),
            )
            .unwrap();

        assert_eq!(
            resolve_tag(&router, Method::GET, "/api/hello"),
            Some(json!({"tag": "get"}))
        );
        assert_eq!(resolve_tag(&router, Method::POST, "/api/hello"), None);
        assert_eq!(resolve_tag(&router, Method::DELETE, "/api/hello"), None);
    }

    #[test]
    fn same_path_can_serve_different_methods() {
        let mut router = DynamicRouter::default();
        router
            .add_with_meta(
                "/api/hello",
                Some("plugin-a"),
                Some(Method::GET),
                tagged_handler("get"),
            )
            .unwrap();
        router
            .add_with_meta(
                "/api/hello",
                Some("plugin-a"),
                Some(Method::POST),
                tagged_handler("post"),
            )
            .unwrap();

        assert_eq!(
            resolve_tag(&router, Method::GET, "/api/hello"),
            Some(json!({"tag": "get"}))
        );
        assert_eq!(
            resolve_tag(&router, Method::POST, "/api/hello"),
            Some(json!({"tag": "post"}))
        );
        assert_eq!(resolve_tag(&router, Method::PUT, "/api/hello"), None);
    }

    #[test]
    fn method_agnostic_route_matches_every_method() {
        let mut router = DynamicRouter::default();
        router
            .add_with_meta("/api/any", Some("plugin-a"), None, tagged_handler("any"))
            .unwrap();

        for method in [Method::GET, Method::POST, Method::DELETE] {
            assert_eq!(
                resolve_tag(&router, method, "/api/any"),
                Some(json!({"tag": "any"}))
            );
        }
    }

    #[test]
    fn method_specific_route_wins_over_agnostic_route() {
        let mut router = DynamicRouter::default();
        router
            .add_with_meta("/api/x", Some("plugin-a"), None, tagged_handler("any"))
            .unwrap();
        router
            .add_with_meta(
                "/api/x",
                Some("plugin-a"),
                Some(Method::GET),
                tagged_handler("get"),
            )
            .unwrap();

        assert_eq!(
            resolve_tag(&router, Method::GET, "/api/x"),
            Some(json!({"tag": "get"}))
        );
        assert_eq!(
            resolve_tag(&router, Method::POST, "/api/x"),
            Some(json!({"tag": "any"}))
        );
    }

    #[test]
    fn remove_plugin_drops_only_its_routes() {
        let mut router = DynamicRouter::default();
        router
            .add_with_meta(
                "/api/shared",
                Some("plugin-a"),
                Some(Method::GET),
                tagged_handler("a-get"),
            )
            .unwrap();
        router
            .add_with_meta(
                "/api/shared",
                Some("plugin-a"),
                Some(Method::POST),
                tagged_handler("a-post"),
            )
            .unwrap();
        router
            .add_with_meta(
                "/api/shared",
                Some("plugin-b"),
                Some(Method::GET),
                tagged_handler("b-get"),
            )
            .unwrap_err();
        router
            .add_with_meta(
                "/api/other",
                Some("plugin-b"),
                None,
                tagged_handler("b-other"),
            )
            .unwrap();
        router.add("/host-route", tagged_handler("host")).unwrap();

        // plugin-b could not take over plugin-a's GET slot, so both plugin-a
        // slots are revoked and plugin-b's other route survives.
        assert_eq!(router.remove_plugin("plugin-a"), 2);

        assert_eq!(resolve_tag(&router, Method::GET, "/api/shared"), None);
        assert_eq!(resolve_tag(&router, Method::POST, "/api/shared"), None);
        assert_eq!(
            resolve_tag(&router, Method::GET, "/api/other"),
            Some(json!({"tag": "b-other"}))
        );
        // Host and other-plugin routes survive.
        assert_eq!(
            resolve_tag(&router, Method::DELETE, "/host-route"),
            Some(json!({"tag": "host"}))
        );
        // Removing an unknown plugin is a no-op.
        assert_eq!(router.remove_plugin("plugin-a"), 0);
        assert_eq!(router.remove_plugin("missing"), 0);
    }

    #[test]
    fn re_registering_another_plugins_slot_is_rejected() {
        let mut router = DynamicRouter::default();
        router
            .add_with_meta(
                "/api/x",
                Some("plugin-a"),
                Some(Method::GET),
                tagged_handler("first"),
            )
            .unwrap();
        let error = router
            .add_with_meta(
                "/api/x",
                Some("plugin-b"),
                Some(Method::GET),
                tagged_handler("second"),
            )
            .unwrap_err();

        assert!(error.contains("plugin-a"), "unexpected error: {error}");
        assert_eq!(
            resolve_tag(&router, Method::GET, "/api/x"),
            Some(json!({"tag": "first"}))
        );
        assert_eq!(router.remove_plugin("plugin-a"), 1);
    }

    #[test]
    fn same_plugin_can_replace_its_own_slot() {
        let mut router = DynamicRouter::default();
        router
            .add_with_meta(
                "/api/x",
                Some("plugin-a"),
                Some(Method::GET),
                tagged_handler("first"),
            )
            .unwrap();
        router
            .add_with_meta(
                "/api/x",
                Some("plugin-a"),
                Some(Method::GET),
                tagged_handler("second"),
            )
            .unwrap();

        assert_eq!(
            resolve_tag(&router, Method::GET, "/api/x"),
            Some(json!({"tag": "second"}))
        );
        assert_eq!(router.remove_plugin("plugin-b"), 0);
        assert_eq!(router.remove_plugin("plugin-a"), 1);
    }
}
