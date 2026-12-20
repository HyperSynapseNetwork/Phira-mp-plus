//! Canonical capability metadata for the plugin host.
//!
//! This module is the single source of truth for the capabilities a host can
//! grant to a plugin: identifiers, privilege classification, human-readable
//! descriptions and the WIT host functions each capability governs.
//!
//! `wit_functions` entries use the `interface.function` form, matching the
//! interfaces declared in `wit/phira-plugin.wit`. Capabilities that are only
//! reachable through the generic `api-call` dispatch (file access and
//! cross-plugin calls) have no dedicated WIT function; they are gated per
//! api-call method by the exact/prefix rules declared in this module
//! ([`required_capability`]). Host functions without any capability (`log`,
//! `generate-uuid`, `current-time-ms`, `api-call`, and `get-node-public-key`)
//! are deliberately absent: they expose no host state, or delegate capability
//! checks to the per-method map.
//!
//! This table (plus the api-call operation rules below) is the only place in
//! the host where plugin capability identifiers are declared; default grants,
//! manifest validation, WIT/api-call gating and the published documentation
//! tables are derived from or checked against it.
//!
//! [`catalog_json`] is the machine-readable form (used by the `pmp
//! capabilities` command) and [`catalog_text`] the review form. Both are
//! sorted by capability name so their output is stable.

/// Metadata for a capability a plugin can be granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilitySpec {
    /// Capability identifier as used by plugin manifests.
    pub name: &'static str,
    /// Whether granting the capability requires explicit user approval.
    pub sensitive: bool,
    /// One-line description for catalogs and approval prompts.
    pub description: &'static str,
    /// WIT host functions this capability governs, as `interface.function`.
    pub wit_functions: &'static [&'static str],
}

macro_rules! define_capabilities {
    (
        $(
            $name:literal => {
                sensitive: $sensitive:literal,
                description: $description:literal,
                wit_functions: [$($wit_function:literal),* $(,)?],
            }
        ),* $(,)?
    ) => {
        /// Every capability the host can grant to a plugin.
        pub const CAPABILITIES: &[CapabilitySpec] = &[
            $(
                CapabilitySpec {
                    name: $name,
                    sensitive: $sensitive,
                    description: $description,
                    wit_functions: &[$($wit_function),*],
                },
            )*
        ];
    };
}

define_capabilities! {
    "state.read" => {
        sensitive: false,
        description: "Read room, user, runtime and persistence state.",
        wit_functions: [
            "phira-persistence.get-playtime",
            "phira-persistence.query-events",
            "phira-persistence.query-judges",
            "phira-persistence.query-room-snapshots",
            "phira-persistence.query-touches",
            "phira-persistence.top-playtime",
            "phira-query.get-room",
            "phira-query.get-user",
            "phira-query.is-user-online",
            "phira-query.list-online-users",
            "phira-query.list-rooms",
            "phira-runtime.commands",
            "phira-runtime.events",
            "phira-runtime.status",
        ],
    },
    "send" => {
        sensitive: false,
        description: "Send chat messages to users, rooms and all connected users.",
        wit_functions: [
            "phira-host.send-chat",
            "phira-messaging.send-to-all",
            "phira-messaging.send-to-room",
            "phira-messaging.send-to-user",
        ],
    },
    "ext" => {
        sensitive: false,
        description: "Read and write user and room extension data.",
        wit_functions: [
            "phira-query.get-room-extra",
            "phira-query.get-user-extra",
            "phira-query.set-user-extra",
        ],
    },
    "config" => {
        sensitive: false,
        description: "Read and write this plugin's own configuration.",
        wit_functions: [
            "phira-config.get-config",
            "phira-config.list-config",
            "phira-config.poll-config-changes",
            "phira-config.reload-config",
            "phira-config.set-config",
        ],
    },
    "timer" => {
        sensitive: false,
        description: "Schedule and cancel plugin timers.",
        wit_functions: ["phira-timer.clear-timer", "phira-timer.set-timer"],
    },
    "room-state" => {
        sensitive: false,
        description: "Query structured room state, players and player status.",
        wit_functions: [
            "phira-room-state.get-player-status",
            "phira-room-state.get-room-players",
            "phira-room-state.get-room-state",
            "phira-room-state.list-rooms",
        ],
    },
    "file.read" => {
        sensitive: true,
        description: "Read files through host file API methods.",
        wit_functions: [],
    },
    "file.write" => {
        sensitive: true,
        description: "Write files through host file API methods.",
        wit_functions: [],
    },
    "http" => {
        sensitive: true,
        description: "Make outbound HTTP requests.",
        wit_functions: ["phira-host.http-request"],
    },
    "tcp" => {
        sensitive: true,
        description: "Open outbound TCP connections and listeners.",
        wit_functions: [
            "phira-tcp.accept",
            "phira-tcp.close",
            "phira-tcp.connect",
            "phira-tcp.listen",
            "phira-tcp.peer-addr",
            "phira-tcp.recv",
            "phira-tcp.send",
        ],
    },
    "crypto" => {
        sensitive: true,
        description: "Sign, verify and hash data with the host node key.",
        wit_functions: [
            "phira-crypto.sha256",
            "phira-crypto.sign",
            "phira-crypto.verify",
        ],
    },
    "handler" => {
        sensitive: true,
        description: "Register and manage custom API handlers.",
        wit_functions: [
            "phira-handler.list-handlers",
            "phira-handler.register-handler",
            "phira-handler.request-capability",
            "phira-handler.unregister-handler",
        ],
    },
    "plugin.call" => {
        sensitive: true,
        description: "Call API methods exposed by other plugins.",
        wit_functions: [],
    },
    "plugin.register" => {
        sensitive: true,
        description: "Expose API methods to other plugins.",
        wit_functions: [],
    },
    "room.manage" => {
        sensitive: true,
        description: "Create, configure, lock, hide and close rooms.",
        wit_functions: [
            "phira-room-mgmt.close-room",
            "phira-room-mgmt.create-empty-room",
            "phira-room-mgmt.kick-from-room",
            "phira-room-mgmt.set-host",
            "phira-room-mgmt.set-room-hidden",
            "phira-room-mgmt.set-room-live",
            "phira-room-mgmt.set-room-lock",
            "phira-room-mgmt.set-room-phira-api-endpoint",
            "phira-room-mgmt.set-room-tournament",
            "phira-room-mgmt.transfer-host",
        ],
    },
    "admin" => {
        sensitive: true,
        description: "Manage administrator identities and moderation actions.",
        wit_functions: [
            "phira-admin.add-admin-id",
            "phira-admin.is-admin",
            "phira-admin.list-admin-ids",
            "phira-admin.remove-admin-id",
            "phira-admin.set-admin-ids",
            "phira-user-mgmt.ban-user",
            "phira-user-mgmt.get-ban-list",
            "phira-user-mgmt.is-banned",
            "phira-user-mgmt.kick-user",
            "phira-user-mgmt.unban-user",
        ],
    },
}

/// `api-call` methods that require no capability: pure helpers that expose no
/// host state. Kept next to the capability table so capability ownership is
/// declared in exactly one place.
const UNGATED_API_METHODS: &[&str] = &["uuid.v4", "time.now"];

/// Sentinel returned for an `api-call` method without an explicit rule. The
/// host fails closed: a sentinel capability can never be granted, so an
/// unmapped method is always rejected.
pub const UNSUPPORTED_CAPABILITY: &str = "__unsupported";

/// Exact `api-call` method name -> capability that governs it.
///
/// Exact rules are evaluated before the prefix rules, so `user.kick`
/// (admin) wins over the `user.` prefix (state.read) and every mutating
/// `room.*` operation (room.manage) wins over the `room.` read prefix.
const EXACT_API_METHODS: &[(&str, &str)] = &[
    // admin
    ("user.kick", "admin"),
    ("cli.execute", "admin"),
    // room.manage: mutating room operations
    ("room.create_empty", "room.manage"),
    ("room.kick", "room.manage"),
    ("room.set_host", "room.manage"),
    ("room.clear_host", "room.manage"),
    ("room.set_lock", "room.manage"),
    ("room.force_move", "room.manage"),
    ("room.set_hidden", "room.manage"),
    ("room.set_persistent_empty", "room.manage"),
    ("room.set_phira_api_endpoint", "room.manage"),
    ("room.clear_phira_api_endpoint", "room.manage"),
    ("room.set_tournament", "room.manage"),
    ("room.set_live", "room.manage"),
    ("room.set_chart", "room.manage"),
    ("room.set_cycle", "room.manage"),
    ("room.close", "room.manage"),
    // state.read: read-only queries
    ("state.query", "state.read"),
    ("rooms.list", "state.read"),
    ("rooms.by_name", "state.read"),
    ("rooms.by_user", "state.read"),
    ("rooms.history", "state.read"),
    ("rooms.chat_history", "state.read"),
    ("auth.visited_count", "state.read"),
    ("auth.unique_visitor_count", "state.read"),
    ("auth.total_visit_count", "state.read"),
    ("user_name", "state.read"),
    ("users.list", "state.read"),
    ("user.is_online", "state.read"),
    ("playtime.leaderboard", "state.read"),
    // send
    ("send_room_chat", "send"),
    // file access and cross-plugin calls
    ("file.read", "file.read"),
    ("file.write", "file.write"),
    ("plugin.api_call", "plugin.call"),
    ("plugin.api_register", "plugin.register"),
];

/// `api-call` method prefix -> capability that governs it (first matching
/// prefix wins; exact rules above take precedence).
const PREFIX_API_METHODS: &[(&str, &str)] = &[
    ("admin.", "admin"),
    ("ban.", "admin"),
    ("room.", "state.read"),
    ("player.", "state.read"),
    ("round.", "state.read"),
    ("user.", "state.read"),
    ("persist.", "state.read"),
    ("runtime.", "state.read"),
    ("benchmark.", "state.read"),
    ("send.", "send"),
    ("ext.", "ext"),
    ("config.", "config"),
    ("http.", "http"),
    ("sse.", "http"),
    ("crypto.", "crypto"),
    ("timer.", "timer"),
    ("tcp.", "tcp"),
];

/// Resolve the capability that governs an `api-call` method.
///
/// Returns `None` for ungated helpers, the owning capability for a declared
/// rule, and [`UNSUPPORTED_CAPABILITY`] for anything unknown (fail closed).
pub fn required_capability(method: &str) -> Option<&'static str> {
    if UNGATED_API_METHODS.contains(&method) {
        return None;
    }
    for (name, capability) in EXACT_API_METHODS {
        if *name == method {
            return Some(*capability);
        }
    }
    for (prefix, capability) in PREFIX_API_METHODS {
        if method.starts_with(*prefix) {
            return Some(*capability);
        }
    }
    Some(UNSUPPORTED_CAPABILITY)
}

/// Look up a capability by manifest identifier.
pub fn lookup(name: &str) -> Option<&'static CapabilitySpec> {
    CAPABILITIES.iter().find(|spec| spec.name == name)
}

/// Machine-readable capability catalog.
///
/// The result is a JSON array sorted by capability name. Every entry has the
/// fields `name` (string), `sensitive` (bool), `description` (string) and
/// `wit_functions` (array of strings).
pub fn catalog_json() -> serde_json::Value {
    serde_json::Value::Array(
        sorted_capabilities()
            .into_iter()
            .map(|spec| {
                serde_json::json!({
                    "name": spec.name,
                    "sensitive": spec.sensitive,
                    "description": spec.description,
                    "wit_functions": spec.wit_functions,
                })
            })
            .collect(),
    )
}

/// Human-readable capability catalog, one block per capability.
pub fn catalog_text() -> String {
    let mut out = String::new();
    for spec in sorted_capabilities() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(spec.name);
        if spec.sensitive {
            out.push_str(" [sensitive]");
        }
        out.push('\n');
        out.push_str("  ");
        out.push_str(spec.description);
        out.push('\n');
        out.push_str("  wit: ");
        if spec.wit_functions.is_empty() {
            out.push_str("(none; reachable through api-call methods)");
        } else {
            out.push_str(&spec.wit_functions.join(", "));
        }
        out.push('\n');
    }
    out
}

fn sorted_capabilities() -> Vec<&'static CapabilitySpec> {
    let mut specs = CAPABILITIES.iter().collect::<Vec<_>>();
    specs.sort_by_key(|spec| spec.name);
    specs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const WIT_SOURCE: &str = include_str!("../../../wit/phira-plugin.wit");

    /// Low-privilege set granted when a plugin has no capability manifest.
    const DEFAULT_CAPABILITIES: [&str; 6] =
        ["state.read", "send", "ext", "config", "timer", "room-state"];

    /// Host functions that are exposed without a capability. `api-call` is
    /// checked per method by the api-call rules below; `get-node-public-key`
    /// only returns the public host key and is documented as a public API.
    const UNGATED_HOST_FUNCTIONS: [&str; 5] = [
        "phira-crypto.get-node-public-key",
        "phira-host.api-call",
        "phira-host.current-time-ms",
        "phira-host.generate-uuid",
        "phira-host.log",
    ];

    /// Enumerate `interface.function` pairs declared in the canonical WIT file.
    ///
    /// Interfaces start and close at column zero, so the interface scope ends
    /// on an unindented closing brace; record bodies inside an interface close
    /// with an indented brace and do not end the scope. World exports are
    /// prefixed with `export` and are not host functions.
    fn declared_host_functions() -> BTreeSet<String> {
        let mut interface: Option<&str> = None;
        let mut functions = BTreeSet::new();
        for line in WIT_SOURCE.lines() {
            if let Some(rest) = line.strip_prefix("interface ") {
                interface = rest.split_whitespace().next();
                continue;
            }
            if line == "}" {
                interface = None;
                continue;
            }
            let Some(interface) = interface else {
                continue;
            };
            let trimmed = line.trim();
            if let Some((name, rest)) = trimmed.split_once(':') {
                if rest.trim_start().starts_with("func(") && !name.contains(' ') {
                    functions.insert(format!("{interface}.{name}"));
                }
            }
        }
        functions
    }

    #[test]
    fn capability_names_are_unique_and_non_empty() {
        let mut names = BTreeSet::new();
        for spec in CAPABILITIES {
            assert!(!spec.name.is_empty(), "capability names must not be empty");
            assert!(
                names.insert(spec.name),
                "duplicate capability '{}'",
                spec.name
            );
            assert!(
                !spec.description.trim().is_empty(),
                "capability '{}' needs a description",
                spec.name
            );
        }
    }

    #[test]
    fn lookup_finds_known_capabilities_and_rejects_unknown_names() {
        let admin = lookup("admin").expect("admin must be a known capability");
        assert!(admin.sensitive);
        assert_eq!(admin.name, "admin");
        assert!(lookup("state.read").is_some());
        assert!(lookup("not.a.capability").is_none());
    }

    #[test]
    fn no_plugin_ui_capability_or_host_function_is_exposed() {
        for spec in CAPABILITIES {
            assert!(
                !spec.name.starts_with("ui."),
                "plugin UI capability must not exist: {}",
                spec.name
            );
            for function in spec.wit_functions {
                assert!(
                    !function.contains("ui-request") && !function.contains("ui."),
                    "plugin UI host function must not exist: {function}"
                );
            }
        }
        assert!(
            !WIT_SOURCE.contains("ui-request") && !WIT_SOURCE.contains("ui.request"),
            "WIT must not expose a plugin UI host function"
        );
    }

    #[test]
    fn catalog_json_is_parseable_sorted_and_stable() {
        let catalog = catalog_json();
        let entries = catalog.as_array().expect("catalog must be a JSON array");
        assert_eq!(entries.len(), CAPABILITIES.len());

        let names = entries
            .iter()
            .map(|entry| {
                entry["name"]
                    .as_str()
                    .expect("catalog entry must have a string name")
                    .to_string()
            })
            .collect::<Vec<_>>();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "catalog entries must be sorted by name");

        let first = serde_json::to_string(&catalog_json()).expect("catalog serializes");
        let second = serde_json::to_string(&catalog_json()).expect("catalog serializes");
        assert_eq!(first, second, "catalog output must be deterministic");

        let reparsed: serde_json::Value =
            serde_json::from_str(&first).expect("catalog JSON must parse");
        assert_eq!(reparsed, catalog);

        for entry in entries {
            assert!(entry["sensitive"].is_boolean());
            assert!(entry["description"].is_string());
            assert!(entry["wit_functions"].is_array());
        }
    }

    #[test]
    fn catalog_json_matches_the_table() {
        let catalog = catalog_json();
        let entries = catalog.as_array().expect("catalog must be a JSON array");
        for entry in entries {
            let name = entry["name"].as_str().expect("catalog entry name");
            let spec = lookup(name).expect("catalog entries must come from the table");
            assert_eq!(entry["sensitive"].as_bool(), Some(spec.sensitive));
            assert_eq!(entry["description"].as_str(), Some(spec.description));
            let functions = entry["wit_functions"]
                .as_array()
                .expect("wit_functions array")
                .iter()
                .map(|value| value.as_str().expect("wit function string"))
                .collect::<Vec<_>>();
            assert_eq!(functions, spec.wit_functions);
        }
    }

    #[test]
    fn catalog_text_lists_every_capability() {
        let text = catalog_text();
        for spec in CAPABILITIES {
            assert!(
                text.contains(spec.name),
                "catalog text misses {}",
                spec.name
            );
            assert!(
                text.contains(spec.description),
                "catalog text misses the description of {}",
                spec.name
            );
            if !spec.wit_functions.is_empty() {
                assert!(
                    text.contains(spec.wit_functions[0]),
                    "catalog text misses a WIT reference of {}",
                    spec.name
                );
            }
        }
    }

    #[test]
    fn sensitive_flags_match_the_default_grant_split() {
        for spec in CAPABILITIES {
            let low_privilege = DEFAULT_CAPABILITIES.contains(&spec.name);
            assert_eq!(
                spec.sensitive, !low_privilege,
                "capability '{}' must be sensitive unless it is in the default grant",
                spec.name
            );
        }
        for name in DEFAULT_CAPABILITIES {
            let spec =
                lookup(name).unwrap_or_else(|| panic!("default capability '{name}' missing"));
            assert!(!spec.sensitive, "{name} must not be sensitive");
        }
    }

    #[test]
    fn wit_references_point_at_declared_host_functions() {
        let declared = declared_host_functions();
        for spec in CAPABILITIES {
            for function in spec.wit_functions {
                assert!(
                    function.split_once('.').is_some(),
                    "capability '{}' WIT reference '{function}' must be interface.function",
                    spec.name
                );
                assert!(
                    declared.contains(*function),
                    "capability '{}' references '{function}', which the WIT file does not declare",
                    spec.name
                );
            }
        }
    }

    #[test]
    fn every_wit_host_function_is_mapped() {
        let declared = declared_host_functions();
        assert_eq!(
            declared.len(),
            72,
            "wit/phira-plugin.wit host function set changed; update the capability map"
        );

        let mut mapped = BTreeSet::new();
        for spec in CAPABILITIES {
            for function in spec.wit_functions {
                mapped.insert((*function).to_string());
            }
        }
        for function in UNGATED_HOST_FUNCTIONS {
            assert!(
                declared.contains(function),
                "ungated function '{function}' is not declared in the WIT file"
            );
            mapped.insert(function.to_string());
        }

        let unmapped = declared.difference(&mapped).collect::<Vec<_>>();
        let unknown = mapped.difference(&declared).collect::<Vec<_>>();
        assert!(
            unmapped.is_empty(),
            "WIT host functions without a capability and without an ungated entry: {unmapped:?}"
        );
        assert!(
            unknown.is_empty(),
            "capability map references functions missing from the WIT file: {unknown:?}"
        );
    }

    #[test]
    fn operation_rules_reference_declared_capabilities_only() {
        let mut exact = BTreeSet::new();
        for (method, capability) in EXACT_API_METHODS {
            assert!(
                lookup(capability).is_some(),
                "exact api-call rule '{method}' references undeclared capability '{capability}'"
            );
            assert!(
                exact.insert(*method),
                "duplicate exact api-call rule for '{method}'"
            );
        }
        let mut prefixes = BTreeSet::new();
        for (prefix, capability) in PREFIX_API_METHODS {
            assert!(
                lookup(capability).is_some(),
                "prefix api-call rule '{prefix}' references undeclared capability '{capability}'"
            );
            assert!(
                prefixes.insert(*prefix),
                "duplicate prefix api-call rule for '{prefix}'"
            );
            assert!(
                prefix.ends_with('.'),
                "prefix rule '{prefix}' must end with a dot"
            );
        }
        for method in UNGATED_API_METHODS {
            assert!(
                !EXACT_API_METHODS.iter().any(|(name, _)| *name == *method),
                "ungated method '{method}' must not have an exact rule"
            );
            assert!(
                !PREFIX_API_METHODS
                    .iter()
                    .any(|(prefix, _)| method.starts_with(*prefix)),
                "ungated method '{method}' must not be covered by a prefix rule"
            );
        }
        assert!(
            lookup(UNSUPPORTED_CAPABILITY).is_none(),
            "the unsupported sentinel must never be a grantable capability"
        );
    }

    #[test]
    fn required_capability_prefers_exact_rules_and_fails_closed() {
        // Pure helpers expose no host state.
        assert_eq!(required_capability("uuid.v4"), None);
        assert_eq!(required_capability("time.now"), None);
        // Exact rules win over broader read prefixes.
        assert_eq!(required_capability("user.kick"), Some("admin"));
        assert_eq!(required_capability("cli.execute"), Some("admin"));
        assert_eq!(required_capability("admin.list"), Some("admin"));
        assert_eq!(required_capability("ban.add"), Some("admin"));
        assert_eq!(required_capability("room.set_lock"), Some("room.manage"));
        assert_eq!(required_capability("room.set_chart"), Some("room.manage"));
        assert_eq!(
            required_capability("rooms.chat_history"),
            Some("state.read")
        );
        assert_eq!(required_capability("room.list"), Some("state.read"));
        assert_eq!(required_capability("send_room_chat"), Some("send"));
        assert_eq!(required_capability("send.room"), Some("send"));
        assert_eq!(required_capability("plugin.api_call"), Some("plugin.call"));
        assert_eq!(
            required_capability("plugin.api_register"),
            Some("plugin.register")
        );
        assert_eq!(required_capability("file.write"), Some("file.write"));
        assert_eq!(required_capability("tcp.connect"), Some("tcp"));
        assert_eq!(required_capability("sse.subscribe"), Some("http"));
        // Unknown methods fail closed with a sentinel that can never be granted.
        assert_eq!(
            required_capability("not.a.real.method"),
            Some(UNSUPPORTED_CAPABILITY)
        );
    }
}
