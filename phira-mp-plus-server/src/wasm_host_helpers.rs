//! Helper utilities extracted from wasm_host.rs to reduce file size.
//!
//! These functions are used by the WASM plugin host for capability
//! checking, path validation, config management, and state query dispatch.

use std::collections::HashSet;
use std::path::Path;

/// Truncate a string to at most `max` characters.
pub fn truncate_string(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

/// Validate a plugin display name.
pub fn validate_display_name(value: &str) -> Result<(), String> {
    if value.trim().is_empty() || value.chars().count() > 128 || value.chars().any(char::is_control)
    {
        return Err("invalid plugin display name".to_string());
    }
    Ok(())
}

/// Validate a plugin/method identifier (ASCII alphanumeric + _ - .).
pub fn validate_identifier(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 96
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(format!("invalid identifier '{value}'"));
    }
    Ok(())
}

/// Validate a config key path.
pub fn validate_config_key(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 256
        || value.chars().any(char::is_control)
        || value.split('.').any(|part| {
            part.is_empty()
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
    {
        return Err("invalid config key".to_string());
    }
    Ok(())
}

/// Default set of capabilities for plugins without a manifest.
///
/// The set is derived from the capability catalog: every capability marked as
/// not sensitive is part of the default grant. The catalog's `sensitive` flag
/// and the default-grant split are pinned together by the catalog tests, so a
/// capability cannot be added to one place only.
pub fn default_capabilities() -> HashSet<String> {
    crate::capabilities::CAPABILITIES
        .iter()
        .filter(|spec| !spec.sensitive)
        .map(|spec| spec.name.to_string())
        .collect()
}

/// Load the capability grant for a legacy plugin sidecar.
///
/// A sidecar named `<plugin>.capabilities.json` may contain either a JSON array
/// or `{ "capabilities": [...] }`. Missing sidecars receive only the default
/// read/messaging set. The grantable set comes from the capability catalog:
/// unknown capability names are rejected rather than silently granted.
pub fn load_manifest_capabilities(plugin_path: &str) -> Result<HashSet<String>, String> {
    let path = Path::new(plugin_path);
    let sidecar = path.with_extension("capabilities.json");
    if !sidecar.exists() {
        return Ok(default_capabilities());
    }

    let raw = std::fs::read_to_string(&sidecar)
        .map_err(|e| format!("read capability manifest '{}': {e}", sidecar.display()))?;
    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse capability manifest '{}': {e}", sidecar.display()))?;
    let entries = match value {
        serde_json::Value::Array(entries) => entries,
        serde_json::Value::Object(mut object) => object
            .remove("capabilities")
            .and_then(|value| value.as_array().cloned())
            .ok_or_else(|| "capability manifest must contain a 'capabilities' array".to_string())?,
        _ => return Err("capability manifest must be an array or object".to_string()),
    };

    let mut capabilities = HashSet::new();
    for entry in entries {
        let capability = entry
            .as_str()
            .ok_or_else(|| "capability entries must be strings".to_string())?;
        validate_identifier(capability)?;
        if crate::capabilities::lookup(capability).is_none() {
            return Err(format!("unknown capability '{capability}'"));
        }
        capabilities.insert(capability.to_string());
    }
    Ok(capabilities)
}

/// Reject path traversal and symlinked components.
///
/// The lexical check rejects `..`; the metadata walk then refuses any existing
/// component that is a symlink, because a symlinked parent directory would
/// redirect every later write outside the plugin tree.
pub fn reject_symlink_components(path: &Path) -> Result<(), String> {
    for component in path.components() {
        if let std::path::Component::ParentDir = component {
            return Err("path must not contain '..'".to_string());
        }
    }
    let mut current = std::path::PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "refusing symlinked path component: {}",
                    current.display()
                ));
            }
            Ok(_) => {}
            // Not existing yet is fine: create_dir_all will make a real dir.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot inspect path component {}: {error}",
                    current.display()
                ));
            }
        }
    }
    Ok(())
}

/// Atomic file write: write to a fresh temp file, fsync, then rename.
///
/// `create_new` refuses a pre-existing path (including a planted symlink), and
/// the temp name carries a process-wide counter so concurrent writers cannot
/// collide. The path walk still cannot fully close a TOCTOU against a
/// directory replaced between the check and the write; that needs dirfd-relative
/// operations, which std does not expose.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;

    static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let parent = path.parent().ok_or("path has no parent")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("create directory: {e}"))?;
    reject_symlink_components(parent)?;
    let nonce = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown"),
        std::process::id(),
        nonce
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| format!("create temp file: {e}"))?;
    if let Err(error) = file.write_all(bytes) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("write temp: {error}"));
    }
    if let Err(error) = file.sync_all() {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("sync temp: {error}"));
    }
    drop(file);
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("rename: {error}"));
    }
    Ok(())
}

/// Map a method name to its required capability.
pub fn required_capability(method: &str) -> Option<&'static str> {
    match method {
        "uuid.v4" | "time.now" => None,
        value
            if value.starts_with("admin.")
                || value.starts_with("ban.")
                || value == "user.kick"
                || value == "cli.execute" =>
        {
            Some("admin")
        }
        "room.create_empty"
        | "room.kick"
        | "room.set_host"
        | "room.clear_host"
        | "room.set_lock"
        | "room.force_move"
        | "room.set_hidden"
        | "room.set_persistent_empty"
        | "room.set_phira_api_endpoint"
        | "room.clear_phira_api_endpoint"
        | "room.set_tournament"
        | "room.set_live"
        | "room.set_chart"
        | "room.set_cycle"
        | "room.close" => Some("room.manage"),
        value
            if value.starts_with("room.")
                || value.starts_with("player.")
                || value.starts_with("round.")
                || value.starts_with("user.")
                || value.starts_with("persist.")
                || value.starts_with("runtime.")
                || value.starts_with("benchmark.")
                || value == "state.query"
                || value == "rooms.list"
                || value == "rooms.by_name"
                || value == "rooms.by_user"
                || value == "rooms.history"
                || value == "rooms.chat_history"
                || value == "auth.visited_count"
                || value == "auth.unique_visitor_count"
                || value == "auth.total_visit_count"
                || value == "user_name"
                || value == "users.list"
                || value == "user.is_online"
                || value == "playtime.leaderboard" =>
        {
            Some("state.read")
        }
        value if value.starts_with("send.") || value == "send_room_chat" => Some("send"),
        value if value.starts_with("ext.") => Some("ext"),
        value if value.starts_with("config.") => Some("config"),
        value if value.starts_with("http.") || value.starts_with("sse.") => Some("http"),
        "file.read" => Some("file.read"),
        "file.write" => Some("file.write"),
        "plugin.api_call" => Some("plugin.call"),
        "plugin.api_register" => Some("plugin.register"),
        value if value.starts_with("crypto.") => Some("crypto"),
        value if value.starts_with("timer.") => Some("timer"),
        value if value.starts_with("tcp.") => Some("tcp"),
        // Fail closed: a method without an explicit mapping must be denied.
        // `__unsupported` can never be granted (manifest validation rejects
        // unknown capability names), so a forgotten high-privilege method does
        // not become reachable through the default `state.read` grant.
        _ => Some("__unsupported"),
    }
}

/// Config file path for a plugin.
pub fn config_path(plugin: &str) -> std::path::PathBuf {
    Path::new("data/plugins").join(plugin).join("config.json")
}

/// Return whether an address must never be reached by an unprivileged plugin.
pub(crate) fn is_disallowed_plugin_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, c, d] = v4.octets();
            let reserved = a == 0
                || a == 10
                || a == 127
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 192 && b == 0 && c == 2)
                || (a == 192 && b == 88 && c == 99)
                || (a == 192 && b == 168)
                || (a == 198 && (b == 18 || b == 19))
                || (a == 198 && b == 51 && c == 100)
                || (a == 203 && b == 0 && c == 113)
                || a >= 224
                || (a == 255 && b == 255 && c == 255 && d == 255);
            reserved
                || v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4() {
                return is_disallowed_plugin_ip(std::net::IpAddr::V4(v4));
            }
            let segments = v6.segments();
            // 6to4 embeds an IPv4 address in segments 1..=2.
            if segments[0] == 0x2002 {
                let embedded = std::net::Ipv4Addr::new(
                    (segments[1] >> 8) as u8,
                    segments[1] as u8,
                    (segments[2] >> 8) as u8,
                    segments[2] as u8,
                );
                return is_disallowed_plugin_ip(std::net::IpAddr::V4(embedded));
            }
            // NAT64 64:ff9b::/96 carries an IPv4 address in the last 32 bits.
            if segments[0] == 0x0064 && segments[1] == 0xff9b {
                let embedded = std::net::Ipv4Addr::new(
                    (segments[6] >> 8) as u8,
                    segments[6] as u8,
                    (segments[7] >> 8) as u8,
                    segments[7] as u8,
                );
                return is_disallowed_plugin_ip(std::net::IpAddr::V4(embedded));
            }
            let documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || documentation
        }
    }
}

/// Maximum number of concurrent synchronous DNS lookups for plugin HTTP URLs.
/// The lookup runs on a detached thread because the host call is blocking, so
/// bounding in-flight lookups bounds worst-case thread growth against a slow or
/// hostile resolver that never answers.
const MAX_CONCURRENT_DNS_LOOKUPS: usize = 8;

static DNS_LOOKUPS_IN_FLIGHT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

struct DnsLookupGuard;

impl Drop for DnsLookupGuard {
    fn drop(&mut self) {
        DNS_LOOKUPS_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A validated HTTP target whose DNS answer should be pinned for the request,
/// so the connection uses exactly the address that passed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedHttpTarget {
    pub host: String,
    pub address: std::net::SocketAddr,
}

/// Validate an HTTP(S) URL and, for hostname targets, return the address the
/// caller must pin (via `ClientBuilder::resolve`) for the request.
///
/// Parsing is delegated to `reqwest::Url`, which correctly handles credentials,
/// ports and bracketed IPv6 literals. Every address returned by DNS must pass
/// [`is_disallowed_plugin_ip`]; IP literals are checked inline. Redirects are
/// disabled by the caller, so a validated public URL cannot redirect into a
/// private network. Pinning closes the validation→connect DNS-rebinding window;
/// process/network-namespace isolation is still required for fully untrusted
/// plugins.
pub fn resolve_pinned_http_target(
    value: &str,
    allow_private: bool,
) -> Result<Option<PinnedHttpTarget>, String> {
    if value.len() > 8192 {
        return Err("HTTP URL too long".to_string());
    }

    let parsed =
        reqwest::Url::parse(value).map_err(|error| format!("invalid HTTP URL: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("only http/https URLs are allowed".to_string());
    }
    if parsed.username() != "" || parsed.password().is_some() {
        return Err("credentials in plugin HTTP URLs are not allowed".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "HTTP URL must contain a host".to_string())?;
    if allow_private {
        return Ok(None);
    }
    if host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost") {
        return Err(format!("private network address not allowed: {host}"));
    }

    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return if is_disallowed_plugin_ip(ip) {
            Err(format!(
                "private or reserved network address not allowed: {host}"
            ))
        } else {
            Ok(None)
        };
    }

    use std::net::ToSocketAddrs;
    let host_for_dns = host.to_string();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| "HTTP URL has no usable port".to_string())?;
    let in_flight = DNS_LOOKUPS_IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if in_flight >= MAX_CONCURRENT_DNS_LOOKUPS {
        DNS_LOOKUPS_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        return Err(format!(
            "too many concurrent DNS lookups ({MAX_CONCURRENT_DNS_LOOKUPS}); retry later"
        ));
    }
    let guard = DnsLookupGuard;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // The guard travels with the thread: a resolver that outlives the
        // caller's timeout still counts as in-flight, so the cap reflects
        // real threads instead of being released early.
        let _guard = guard;
        let result = (host_for_dns.as_str(), port)
            .to_socket_addrs()
            .map(|iter| iter.collect::<Vec<std::net::SocketAddr>>());
        let _ = tx.send(result);
    });
    let addresses = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| format!("DNS resolution timed out for {host}"))?
        .map_err(|error| format!("DNS resolution failed for {host}: {error}"))?;
    if addresses.is_empty() {
        return Err(format!("DNS resolution returned no address for {host}"));
    }
    if let Some(address) = addresses
        .iter()
        .find(|address| is_disallowed_plugin_ip(address.ip()))
    {
        return Err(format!(
            "hostname '{host}' resolves to private or reserved address: {}",
            address.ip()
        ));
    }

    Ok(Some(PinnedHttpTarget {
        host: host.to_string(),
        address: addresses[0],
    }))
}

/// Validate an HTTP(S) URL for plugin HTTP requests.
pub fn validate_http_url(value: &str, allow_private: bool) -> Result<(), String> {
    resolve_pinned_http_target(value, allow_private).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_string_shortens_correctly() {
        assert_eq!(truncate_string("hello", 10), "hello");
        assert_eq!(truncate_string("hello world", 5), "hello");
        assert_eq!(truncate_string("你好世界", 2), "你好");
    }

    #[test]
    fn validate_display_name_rejects_empty() {
        assert!(validate_display_name("").is_err());
        assert!(validate_display_name("   ").is_err());
    }

    #[test]
    fn validate_display_name_rejects_control_chars() {
        assert!(validate_display_name("test\x00name").is_err());
    }

    #[test]
    fn validate_display_name_accepts_valid() {
        assert!(validate_display_name("My Plugin v1.0").is_ok());
    }

    #[test]
    fn validate_identifier_rejects_invalid() {
        assert!(validate_identifier("").is_err());
        assert!(validate_identifier("hello world").is_err());
    }

    #[test]
    fn validate_identifier_accepts_valid() {
        assert!(validate_identifier("my-plugin").is_ok());
        assert!(validate_identifier("abc123").is_ok());
    }

    #[test]
    fn validate_config_key_rejects_empty_or_long() {
        assert!(validate_config_key("").is_err());
        assert!(validate_config_key(&"a".repeat(257)).is_err());
    }

    #[test]
    fn validate_config_key_rejects_control_chars() {
        assert!(validate_config_key("key\x00name").is_err());
    }

    #[test]
    fn validate_config_key_accepts_valid() {
        assert!(validate_config_key("api.timeout").is_ok());
    }

    #[test]
    fn reject_traversal_with_dotdot() {
        assert!(reject_symlink_components(Path::new("/safe/../etc/passwd")).is_err());
        assert!(reject_symlink_components(Path::new("/safe/../../etc")).is_err());
        assert!(reject_symlink_components(Path::new("/safe/..")).is_err());
        assert!(reject_symlink_components(Path::new("/safe/./../etc")).is_err());
    }

    #[test]
    fn reject_absolute_in_relative_chain() {
        assert!(reject_symlink_components(Path::new("/safe/../../../tmp/evil")).is_err());
    }

    #[test]
    fn reject_symlink_components_works() {
        assert!(reject_symlink_components(Path::new("/safe/path")).is_ok());
        assert!(reject_symlink_components(Path::new("/unsafe/../path")).is_err());
    }

    #[test]
    fn config_path_returns_expected() {
        let p = config_path("test-plugin");
        assert!(p.ends_with("config.json"));
        assert!(p.to_string_lossy().contains("test-plugin"));
    }

    #[test]
    fn validate_http_url_rejects_long_url() {
        let long = "http://".to_string() + &"a".repeat(8192);
        assert!(validate_http_url(&long, false).is_err());
    }

    #[test]
    fn validate_http_url_rejects_non_http() {
        assert!(validate_http_url("ftp://example.com", false).is_err());
    }

    #[test]
    fn validate_http_url_allow_private_skips_all_checks() {
        assert!(validate_http_url("http://localhost", true).is_ok());
        assert!(validate_http_url("http://192.168.1.1", true).is_ok());
    }

    #[test]
    fn validate_http_url_rejects_private_ip() {
        assert!(validate_http_url("http://127.0.0.1", false).is_err());
        assert!(validate_http_url("http://10.0.0.1", false).is_err());
        assert!(validate_http_url("http://192.168.1.1", false).is_err());
    }

    #[test]
    fn validate_http_url_rejects_localhost() {
        assert!(validate_http_url("http://localhost", false).is_err());
    }

    #[test]
    fn validate_http_url_rejects_documentation_ip() {
        assert!(validate_http_url("http://192.0.2.1", false).is_err());
    }

    #[test]
    fn validate_http_url_rejects_cgnat_and_benchmark_ranges() {
        assert!(validate_http_url("http://100.64.0.1", false).is_err());
        assert!(validate_http_url("http://198.18.0.1", false).is_err());
    }

    #[test]
    fn validate_http_url_accepts_public_ip() {
        assert!(validate_http_url("http://8.8.8.8", false).is_ok());
        assert!(validate_http_url("http://1.1.1.1", false).is_ok());
    }

    #[test]
    fn validate_http_url_rejects_embedded_credentials() {
        assert!(validate_http_url("http://user:pass@8.8.8.8", false).is_err());
    }

    #[test]
    fn validate_http_url_with_port_strips_correctly() {
        assert!(validate_http_url("http://127.0.0.1:8080/path", false).is_err());
        assert!(validate_http_url("http://8.8.8.8:8080/path", false).is_ok());
    }

    #[test]
    fn validate_http_url_with_ipv6() {
        assert!(validate_http_url("http://[::1]/path", false).is_err());
    }

    #[test]
    fn required_capability_maps_correctly() {
        assert_eq!(required_capability("uuid.v4"), None);
        assert_eq!(required_capability("admin.list"), Some("admin"));
        assert_eq!(required_capability("room.set_lock"), Some("room.manage"));
        assert_eq!(
            required_capability("room.set_tournament"),
            Some("room.manage")
        );
        assert_eq!(required_capability("room.set_live"), Some("room.manage"));
        assert_eq!(required_capability("room.set_chart"), Some("room.manage"));
        assert_eq!(required_capability("ban.check"), Some("admin"));
        assert_eq!(required_capability("cli.execute"), Some("admin"));
        assert_eq!(required_capability("runtime.status"), Some("state.read"));
        assert_eq!(
            required_capability("rooms.chat_history"),
            Some("state.read")
        );
        assert_eq!(required_capability("room.set_cycle"), Some("room.manage"));
        assert_eq!(
            required_capability("auth.total_visit_count"),
            Some("state.read")
        );
        assert_eq!(required_capability("uuid.v4"), None);
        assert_eq!(required_capability("time.now"), None);
        // Unknown methods fail closed instead of becoming public.
        assert_eq!(
            required_capability("not.a.real.method"),
            Some("__unsupported")
        );
        assert!(!default_capabilities().contains("__unsupported"));
    }

    #[test]
    fn manifest_accepts_room_state_and_handler_capabilities() {
        let dir = std::env::temp_dir().join(format!(
            "caps_manifest_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let wasm = dir.join("plugin.wasm");
        std::fs::write(&wasm, b"\0asm").unwrap();
        let sidecar = dir.join("plugin.capabilities.json");
        std::fs::write(&sidecar, r#"["room-state","handler"]"#).unwrap();
        let caps = load_manifest_capabilities(wasm.to_str().unwrap())
            .expect("room-state and handler must be grantable");
        assert!(caps.contains("room-state"));
        assert!(caps.contains("handler"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn capability_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "caps_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn default_capabilities_are_derived_from_the_catalog() {
        let expected: HashSet<String> = crate::capabilities::CAPABILITIES
            .iter()
            .filter(|spec| !spec.sensitive)
            .map(|spec| spec.name.to_string())
            .collect();
        assert_eq!(
            default_capabilities(),
            expected,
            "default grant must be exactly the non-sensitive catalog entries"
        );
        let defaults = default_capabilities();
        assert_eq!(
            defaults.len(),
            6,
            "default grant must keep the existing six capabilities"
        );
        for name in ["state.read", "send", "ext", "config", "timer", "room-state"] {
            assert!(defaults.contains(name), "default grant must include {name}");
            assert!(
                !crate::capabilities::lookup(name)
                    .expect("catalog entry")
                    .sensitive,
                "{name} must not be sensitive"
            );
        }
        for name in [
            "admin",
            "http",
            "tcp",
            "room.manage",
            "file.write",
            "__unsupported",
        ] {
            assert!(
                !defaults.contains(name),
                "default grant must not include {name}"
            );
        }
    }

    #[test]
    fn legacy_sidecar_accepts_every_catalog_capability() {
        let dir = capability_test_dir("catalog");
        let wasm = dir.join("plugin.wasm");
        std::fs::write(&wasm, b"\0asm").unwrap();
        let sidecar = dir.join("plugin.capabilities.json");
        for spec in crate::capabilities::CAPABILITIES {
            std::fs::write(&sidecar, serde_json::json!([spec.name]).to_string()).unwrap();
            let caps = match load_manifest_capabilities(wasm.to_str().unwrap()) {
                Ok(caps) => caps,
                Err(error) => panic!("catalog capability '{}' rejected: {error}", spec.name),
            };
            assert_eq!(
                caps,
                HashSet::from([spec.name.to_string()]),
                "sidecar must grant exactly '{}'",
                spec.name
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_sidecar_rejects_unknown_capability() {
        let dir = capability_test_dir("unknown");
        let wasm = dir.join("plugin.wasm");
        std::fs::write(&wasm, b"\0asm").unwrap();
        let sidecar = dir.join("plugin.capabilities.json");
        std::fs::write(&sidecar, r#"["state.read","root.everything"]"#).unwrap();
        let error = load_manifest_capabilities(wasm.to_str().unwrap())
            .expect_err("unknown capability must be rejected");
        assert!(error.contains("unknown capability"), "{error}");
        // Negative control: the same sidecar without the unknown entry loads.
        std::fs::write(&sidecar, r#"["state.read"]"#).unwrap();
        assert!(load_manifest_capabilities(wasm.to_str().unwrap()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_sidecar_absent_or_object_form_keeps_existing_behavior() {
        let dir = capability_test_dir("legacy");
        let wasm = dir.join("plugin.wasm");
        std::fs::write(&wasm, b"\0asm").unwrap();
        // No sidecar at all: the default grant applies.
        assert_eq!(
            load_manifest_capabilities(wasm.to_str().unwrap()).unwrap(),
            default_capabilities()
        );
        // Object form `{ "capabilities": [...] }` is still accepted.
        let sidecar = dir.join("plugin.capabilities.json");
        std::fs::write(&sidecar, r#"{"capabilities":["send","http"]}"#).unwrap();
        let caps = load_manifest_capabilities(wasm.to_str().unwrap()).unwrap();
        assert_eq!(
            caps,
            HashSet::from(["send".to_string(), "http".to_string()])
        );
        // Malformed JSON is still an error rather than a silent default.
        std::fs::write(&sidecar, "not json").unwrap();
        assert!(load_manifest_capabilities(wasm.to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_creates_file() {
        let dir = std::env::temp_dir().join(format!("atomic_test_{}", std::process::id()));
        let path = dir.join("test.txt");
        assert!(atomic_write(&path, b"hello world").is_ok());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello world");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_rejects_symlink_traversal() {
        assert!(atomic_write(Path::new("/../tmp/evil.txt"), b"data").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_rejects_symlinked_parent_directory() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("atomic_symlink_{}", std::process::id()));
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        let _ = std::fs::remove_file(&link);
        symlink(&real, &link).unwrap();
        let target = link.join("nested").join("file.txt");
        let error = atomic_write(&target, b"data")
            .expect_err("a symlinked parent directory must be refused");
        assert!(error.contains("symlinked path component"), "{error}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ipv6_embedded_ipv4_ranges_are_denied() {
        // 6to4 2002:0a00:0001:: embeds 10.0.0.1
        let six_to_four: std::net::IpAddr = "2002:0a00:0001::".parse().unwrap();
        assert!(is_disallowed_plugin_ip(six_to_four));
        // NAT64 64:ff9b::/96 embeds 10.0.0.1
        let nat64: std::net::IpAddr = "64:ff9b::10.0.0.1".parse().unwrap();
        assert!(is_disallowed_plugin_ip(nat64));
        // A global unicast address stays allowed.
        let public: std::net::IpAddr = "2001:4860:4860::8888".parse().unwrap();
        assert!(!is_disallowed_plugin_ip(public));
    }

    #[test]
    fn pinned_http_target_rejects_private_and_metadata_targets() {
        for url in [
            "http://127.0.0.1/x",
            "http://10.0.0.5/x",
            "http://172.16.0.1:8080/x",
            "http://192.168.0.1/x",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/x",
            "http://localhost/x",
            "http://svc.localhost/x",
        ] {
            assert!(
                resolve_pinned_http_target(url, false).is_err(),
                "{url} must be refused"
            );
        }
    }

    #[test]
    fn pinned_http_target_returns_none_for_public_literal_and_opt_in() {
        assert_eq!(
            resolve_pinned_http_target("http://8.8.8.8/x", false).unwrap(),
            None
        );
        assert_eq!(
            resolve_pinned_http_target("http://127.0.0.1/x", true).unwrap(),
            None
        );
    }
}
