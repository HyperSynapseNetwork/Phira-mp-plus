use axum::http::{Method, Uri};
use serde_json::Value;
use std::sync::Arc;

pub type HttpHandler =
    Arc<dyn Fn(Option<Value>, Vec<String>) -> Result<Value, (u16, String)> + Send + Sync>;

struct RouteEntry {
    pattern: String,
    handler: HttpHandler,
}

#[derive(Default)]
pub struct DynamicRouter {
    entries: Vec<RouteEntry>,
}

impl DynamicRouter {
    pub fn add(&mut self, pattern: &str, handler: HttpHandler) -> String {
        let pattern = normalize_route_path(pattern);
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.pattern == pattern)
        {
            entry.handler = handler;
        } else {
            self.entries.push(RouteEntry {
                pattern: pattern.clone(),
                handler,
            });
        }
        pattern
    }

    pub fn resolve(&self, _method: &Method, uri: &Uri) -> Option<(HttpHandler, Vec<String>)> {
        self.entries.iter().find_map(|entry| {
            match_route(&entry.pattern, uri.path())
                .map(|params| (Arc::clone(&entry.handler), params))
        })
    }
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
    use super::{match_route, percent_decode, DynamicRouter};
    use axum::http::{Method, Uri};
    use serde_json::json;
    use std::sync::Arc;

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
        router.add("api/hello", Arc::new(|_, _| Ok(json!({"handler": 1}))));
        let uri: Uri = "/api/hello".parse().unwrap();
        assert!(router.resolve(&Method::GET, &uri).is_some());
    }

    #[test]
    fn duplicate_registration_replaces_handler() {
        let mut router = DynamicRouter::default();
        router.add("/api/hello", Arc::new(|_, _| Ok(json!({"handler": 1}))));
        router.add("/api/hello", Arc::new(|_, _| Ok(json!({"handler": 2}))));

        let uri: Uri = "/api/hello".parse().unwrap();
        let (handler, params) = router.resolve(&Method::GET, &uri).unwrap();
        assert_eq!(handler(None, params).unwrap(), json!({"handler": 2}));
    }
}
