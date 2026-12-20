//! Plugin manifest v2 loading, sensitive permission approval and update /
//! rollback tests.
//!
//! The WASM half uses the repository's `test-plugin.component.wasm` fixture
//! and a temporary plugin directory. Nothing here touches the network or the
//! real `plugins/` directory.

use std::path::PathBuf;

fn workspace_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn fixture_wasm_path() -> PathBuf {
    workspace_root().join("phira-mp-plus-server/tests/test-plugin.component.wasm")
}

// ── Capability catalog contracts (no WASM runtime required) ────────────

mod capability_contracts {
    use super::*;
    use phira_mp_plus_server::capabilities::CAPABILITIES;
    use phira_mp_plus_server::plugin::PluginManager;
    use phira_mp_plus_server::wasm_host_helpers;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "plugin_updater_caps_{tag}_{}_{}",
            std::process::id(),
            nonce
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_plugin(wasm: &std::path::Path) {
        std::fs::write(wasm, b"\0asm").unwrap();
    }

    #[test]
    fn default_grant_is_exactly_the_non_sensitive_catalog_entries() {
        let defaults = wasm_host_helpers::default_capabilities();
        let expected: HashSet<String> = CAPABILITIES
            .iter()
            .filter(|spec| !spec.sensitive)
            .map(|spec| spec.name.to_string())
            .collect();
        assert_eq!(defaults, expected);
        let expected_names: HashSet<String> =
            ["state.read", "send", "ext", "config", "timer", "room-state"]
                .into_iter()
                .map(str::to_string)
                .collect();
        assert_eq!(
            defaults, expected_names,
            "the default grant must keep the existing six capabilities"
        );
        assert!(!defaults.contains("admin"));
        assert!(!defaults.contains("http"));
        assert!(!defaults.contains("__unsupported"));
    }

    #[test]
    fn legacy_sidecar_allowed_set_comes_from_the_catalog() {
        let dir = temp_dir("allowed");
        let wasm = dir.join("plugin.wasm");
        write_plugin(&wasm);
        let sidecar = dir.join("plugin.capabilities.json");

        for spec in CAPABILITIES {
            std::fs::write(&sidecar, serde_json::json!([spec.name]).to_string()).unwrap();
            let caps = match wasm_host_helpers::load_manifest_capabilities(wasm.to_str().unwrap()) {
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

        for unknown in ["root.everything", "__unsupported", "admin.all"] {
            std::fs::write(&sidecar, serde_json::json!([unknown]).to_string()).unwrap();
            let error = wasm_host_helpers::load_manifest_capabilities(wasm.to_str().unwrap())
                .expect_err("unknown capability must be rejected");
            assert!(
                error.contains("unknown capability"),
                "'{unknown}' must be reported as unknown: {error}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_plugins_keep_sidecar_and_default_behavior() {
        let dir = temp_dir("legacy");
        let wasm = dir.join("legacy.wasm");
        write_plugin(&wasm);

        // No sidecar: defaults, not an error.
        assert_eq!(
            wasm_host_helpers::load_manifest_capabilities(wasm.to_str().unwrap()).unwrap(),
            wasm_host_helpers::default_capabilities()
        );

        // Both sidecar shapes still work.
        let sidecar = dir.join("legacy.capabilities.json");
        std::fs::write(&sidecar, r#"["send","http"]"#).unwrap();
        let array = wasm_host_helpers::load_manifest_capabilities(wasm.to_str().unwrap()).unwrap();
        assert_eq!(
            array,
            HashSet::from(["send".to_string(), "http".to_string()])
        );
        std::fs::write(&sidecar, r#"{"capabilities":["send","http"]}"#).unwrap();
        let object = wasm_host_helpers::load_manifest_capabilities(wasm.to_str().unwrap()).unwrap();
        assert_eq!(array, object);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn plugin_manager_without_wasm_support_still_exposes_pending_state_api() {
        // `pending_updates` reads only sidecar state, so an empty plugin
        // directory must report no pending approvals regardless of features.
        let dir = temp_dir("empty_pending");
        let manager = PluginManager::new(
            dir.to_str().unwrap(),
            Arc::new(phira_mp_plus_server::extensions::ExtensionManager::new_in_memory()),
            phira_mp_plus_server::plugin::WasmRuntimeConfig::default(),
        );
        assert!(manager.pending_updates().is_empty());
        assert!(manager.plugin_version_report("missing").await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ── WASM-backed loader, approval and update/rollback tests ─────────────

#[cfg(feature = "wit-bindgen")]
mod wasm_updater {
    use super::*;
    use phira_mp_plus_server::benchmark::sandbox::BenchmarkSandbox;
    use phira_mp_plus_server::extensions::ExtensionManager;
    use phira_mp_plus_server::plugin::{PluginManager, UpdateOutcome, WasmRuntimeConfig};
    use phira_mp_plus_server::plugin_manifest::EMBEDDED_MANIFEST_SECTION;
    use phira_mp_plus_server::plugin_manifest::updater;
    use phira_mp_plus_server::server::config::PlusConfig;
    use phira_mp_plus_server::wasm_host_helpers;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    struct TestDir {
        root: PathBuf,
    }

    impl TestDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "plugin_updater_it_{tag}_{}_{}",
                std::process::id(),
                nonce
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("plugins")).unwrap();
            Self { root }
        }

        fn path(&self) -> &Path {
            &self.root
        }

        fn plugins_dir(&self) -> PathBuf {
            self.root.join("plugins")
        }

        fn assets_dir(&self) -> PathBuf {
            self.root.join("assets")
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn manifest_json_with(
        name: &str,
        version: &str,
        capabilities: &[&str],
        author: Option<&str>,
        description: Option<&str>,
    ) -> String {
        let mut value = serde_json::json!({
            "schema_version": 2,
            "name": name,
            "version": version,
            "api_version": 3,
            "capabilities": capabilities,
        });
        if let Some(author) = author {
            value["author"] = serde_json::json!(author);
        }
        if let Some(description) = description {
            value["description"] = serde_json::json!(description);
        }
        value.to_string()
    }

    fn manifest_json(name: &str, version: &str, capabilities: &[&str]) -> String {
        manifest_json_with(name, version, capabilities, None, None)
    }

    fn write_manifest_with(
        wasm_path: &Path,
        name: &str,
        version: &str,
        capabilities: &[&str],
        author: Option<&str>,
        description: Option<&str>,
    ) {
        std::fs::write(
            wasm_path.with_extension("manifest.json"),
            manifest_json_with(name, version, capabilities, author, description),
        )
        .unwrap();
    }

    fn write_manifest(wasm_path: &Path, name: &str, version: &str, capabilities: &[&str]) {
        write_manifest_with(wasm_path, name, version, capabilities, None, None);
    }

    fn install_fixture_wasm(plugins_dir: &Path, stable_id: &str) -> PathBuf {
        let wasm_path = plugins_dir.join(format!("{stable_id}.wasm"));
        std::fs::copy(fixture_wasm_path(), &wasm_path).expect("test fixture must exist");
        wasm_path
    }

    async fn manager_for(root: &Path) -> (BenchmarkSandbox, Arc<PluginManager>) {
        let sandbox = BenchmarkSandbox::from_config(PlusConfig::default())
            .expect("benchmark sandbox for plugin updater tests");
        let plugins_dir = root.join("plugins");
        let manager = Arc::new(PluginManager::new(
            plugins_dir.to_str().unwrap(),
            Arc::new(ExtensionManager::new_in_memory()),
            WasmRuntimeConfig::default(),
        ));
        manager.set_server_state(Arc::clone(sandbox.state())).await;
        (sandbox, manager)
    }

    async fn setup_installed(
        dir: &TestDir,
        version: &str,
        capabilities: &[&str],
    ) -> (BenchmarkSandbox, Arc<PluginManager>) {
        let wasm = install_fixture_wasm(&dir.plugins_dir(), "test-plugin");
        write_manifest(&wasm, "test-plugin", version, capabilities);
        let (sandbox, manager) = manager_for(dir.path()).await;
        assert_eq!(
            manager.load_plugins().await.expect("load plugins"),
            1,
            "installed plugin must load"
        );
        (sandbox, manager)
    }

    struct Asset {
        wasm: PathBuf,
        sha256: String,
    }

    fn stage_asset(root: &Path, file_stem: &str, version: &str, capabilities: &[&str]) -> Asset {
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).unwrap();
        let wasm = assets.join(format!("{file_stem}.wasm"));
        std::fs::copy(fixture_wasm_path(), &wasm).unwrap();
        write_manifest(&wasm, "test-plugin", version, capabilities);
        let sha256 = updater::sha256_hex(&std::fs::read(&wasm).unwrap());
        Asset { wasm, sha256 }
    }

    fn fixture_bytes() -> Vec<u8> {
        std::fs::read(fixture_wasm_path()).expect("test fixture must exist")
    }

    fn encode_leb128(mut value: u32) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                return out;
            }
        }
    }

    /// Append a top-level custom section to an existing wasm/component binary.
    fn append_custom_section(wasm: &[u8], name: &str, payload: &[u8]) -> Vec<u8> {
        let mut body = encode_leb128(name.len() as u32);
        body.extend_from_slice(name.as_bytes());
        body.extend_from_slice(payload);
        let mut bytes = wasm.to_vec();
        bytes.push(0);
        bytes.extend_from_slice(&encode_leb128(body.len() as u32));
        bytes.extend_from_slice(&body);
        bytes
    }

    fn embedded_fixture(manifest: &str) -> Vec<u8> {
        append_custom_section(
            &fixture_bytes(),
            EMBEDDED_MANIFEST_SECTION,
            manifest.as_bytes(),
        )
    }

    fn stage_embedded_asset(root: &Path, file_stem: &str, manifest: &str) -> Asset {
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).unwrap();
        let wasm = assets.join(format!("{file_stem}.wasm"));
        std::fs::write(&wasm, embedded_fixture(manifest)).unwrap();
        // Conflicting sibling manifest and sidecar must not override the
        // embedded declaration.
        write_manifest(&wasm, "test-plugin", "9.9.9", &["admin"]);
        std::fs::write(wasm.with_extension("capabilities.json"), r#"["admin"]"#).unwrap();
        let sha256 = updater::sha256_hex(&std::fs::read(&wasm).unwrap());
        Asset { wasm, sha256 }
    }

    fn sorted_default_capabilities() -> Vec<String> {
        let mut defaults: Vec<String> = wasm_host_helpers::default_capabilities()
            .into_iter()
            .collect();
        defaults.sort();
        defaults
    }

    // ── Manifest v2 loading and legacy compatibility ───────────────────

    #[tokio::test]
    async fn manifest_v2_load_uses_manifest_identity_and_capabilities() {
        let dir = TestDir::new("manifest_load");
        let plugins = dir.plugins_dir();
        let wasm = install_fixture_wasm(&plugins, "test-plugin");
        write_manifest_with(
            &wasm,
            "test-plugin",
            "1.2.3",
            &["state.read", "send", "admin"],
            Some("manifest-author"),
            Some("manifest description"),
        );
        let (_sandbox, manager) = manager_for(dir.path()).await;
        assert_eq!(manager.load_plugins().await.unwrap(), 1);

        let loaded = manager.list_plugins().await;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].info.name, "test-plugin");
        assert_eq!(loaded[0].info.version, "1.2.3");
        assert_eq!(loaded[0].info.author, "manifest-author");
        assert_eq!(loaded[0].info.description, "manifest description");
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            vec![
                "admin".to_string(),
                "send".to_string(),
                "state.read".to_string()
            ],
            "manifest capabilities (including sensitive grants) must be applied"
        );
        let fixture_sha = updater::sha256_hex(&std::fs::read(fixture_wasm_path()).unwrap());
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert_eq!(report.active_version.as_deref(), Some("1.2.3"));
        assert_eq!(report.active_sha256.as_deref(), Some(fixture_sha.as_str()));
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());

        // Identity fields the manifest omits fall back to the guest `get-info`.
        write_manifest(&wasm, "test-plugin", "1.2.4", &["state.read", "send"]);
        assert_eq!(manager.reload_plugins().await.unwrap(), 1);
        let loaded = manager.list_plugins().await;
        assert_eq!(loaded[0].info.version, "1.2.4");
        assert_eq!(loaded[0].info.author, "phira-mp-plus");
        assert_eq!(loaded[0].info.description, "Integration test WASM plugin");
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            vec!["send".to_string(), "state.read".to_string()]
        );
    }

    #[tokio::test]
    async fn invalid_manifest_is_rejected_and_does_not_affect_valid_plugins() {
        let dir = TestDir::new("manifest_invalid");
        let plugins = dir.plugins_dir();
        let good = install_fixture_wasm(&plugins, "test-plugin");
        write_manifest(&good, "test-plugin", "1.0.0", &["state.read", "send"]);

        // 1. Unknown capability in a manifest v2.
        let broken = install_fixture_wasm(&plugins, "broken-plugin");
        write_manifest(&broken, "broken-plugin", "1.0.0", &["root.everything"]);

        // 2. Unsupported manifest schema version.
        let bad_schema = install_fixture_wasm(&plugins, "bad-schema-plugin");
        let mut value: serde_json::Value =
            serde_json::from_str(&manifest_json("bad-schema-plugin", "1.0.0", &["send"])).unwrap();
        value["schema_version"] = serde_json::json!(3);
        std::fs::write(
            bad_schema.with_extension("manifest.json"),
            value.to_string(),
        )
        .unwrap();

        // 3. Unknown capability in a legacy sidecar (no manifest).
        let bad_sidecar = install_fixture_wasm(&plugins, "bad-sidecar-plugin");
        std::fs::write(
            plugins.join("bad-sidecar-plugin.capabilities.json"),
            r#"["root.everything"]"#,
        )
        .unwrap();

        let (_sandbox, manager) = manager_for(dir.path()).await;
        assert_eq!(
            manager.load_plugins().await.unwrap(),
            1,
            "only the valid plugin may load"
        );
        let names: Vec<String> = manager
            .list_plugins()
            .await
            .into_iter()
            .map(|meta| meta.info.name)
            .collect();
        assert_eq!(names, vec!["test-plugin".to_string()]);

        let error = manager
            .load_plugin_file(&broken)
            .await
            .expect_err("unknown manifest capability must refuse the load");
        assert!(error.contains("unknown capability"), "{error}");
        let error = manager
            .load_plugin_file(&bad_schema)
            .await
            .expect_err("unsupported schema must refuse the load");
        assert!(
            error.contains("unsupported manifest schema version"),
            "{error}"
        );
        let error = manager
            .load_plugin_file(&bad_sidecar)
            .await
            .expect_err("unknown sidecar capability must refuse the load");
        assert!(error.contains("unknown capability"), "{error}");
        assert_eq!(
            manager.list_plugins().await.len(),
            1,
            "failed loads must not register anything"
        );
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());

        // Negative control: fixing the manifest makes the same plugin loadable.
        write_manifest(&broken, "broken-plugin", "1.0.0", &["state.read", "send"]);
        let meta = manager
            .load_plugin_file(&broken)
            .await
            .expect("fixed manifest must load");
        assert_eq!(meta.info.name, "broken-plugin");
        assert_eq!(meta.info.version, "1.0.0");
        assert_eq!(manager.list_plugins().await.len(), 2);
    }

    #[tokio::test]
    async fn legacy_plugin_without_manifest_keeps_guest_info_and_default_grant() {
        let dir = TestDir::new("legacy_default");
        let plugins = dir.plugins_dir();
        install_fixture_wasm(&plugins, "legacy");
        let (_sandbox, manager) = manager_for(dir.path()).await;
        assert_eq!(manager.load_plugins().await.unwrap(), 1);
        let loaded = manager.list_plugins().await;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].info.name, "test-plugin");
        assert_eq!(loaded[0].info.version, "0.1.0-test");
        assert_eq!(
            manager.plugin_capabilities("legacy").await.unwrap(),
            sorted_default_capabilities()
        );
        assert!(manager
            .call_plugin_api("legacy", "ping", Vec::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn legacy_sidecar_plugin_is_still_loaded_with_its_grant() {
        let dir = TestDir::new("legacy_sidecar");
        let plugins = dir.plugins_dir();
        install_fixture_wasm(&plugins, "legacy");
        std::fs::write(
            plugins.join("legacy.capabilities.json"),
            r#"["send","http"]"#,
        )
        .unwrap();
        let (_sandbox, manager) = manager_for(dir.path()).await;
        assert_eq!(manager.load_plugins().await.unwrap(), 1);
        assert_eq!(
            manager.plugin_capabilities("legacy").await.unwrap(),
            vec!["http".to_string(), "send".to_string()]
        );
    }

    // ── Embedded `pmp-manifest` custom sections ─────────────────────────

    #[tokio::test]
    async fn embedded_manifest_load_takes_precedence_over_sibling_and_sidecar() {
        let dir = TestDir::new("embedded_load");
        let plugins = dir.plugins_dir();
        let wasm = plugins.join("test-plugin.wasm");
        let embedded = manifest_json_with(
            "test-plugin",
            "2.1.0",
            &["state.read", "http"],
            Some("embedded-author"),
            Some("embedded description"),
        );
        std::fs::write(&wasm, embedded_fixture(&embedded)).unwrap();
        // Conflicting sibling manifest and legacy sidecar must be ignored.
        write_manifest(&wasm, "test-plugin", "0.9.0", &["send"]);
        std::fs::write(
            plugins.join("test-plugin.capabilities.json"),
            r#"["admin"]"#,
        )
        .unwrap();
        let (_sandbox, manager) = manager_for(dir.path()).await;
        assert_eq!(manager.load_plugins().await.unwrap(), 1);
        let loaded = manager.list_plugins().await;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].info.name, "test-plugin");
        assert_eq!(loaded[0].info.version, "2.1.0");
        assert_eq!(loaded[0].info.author, "embedded-author");
        assert_eq!(loaded[0].info.description, "embedded description");
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            vec!["http".to_string(), "state.read".to_string()]
        );
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert_eq!(report.active_version.as_deref(), Some("2.1.0"));
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn embedded_manifest_alone_defines_capabilities_and_version() {
        let dir = TestDir::new("embedded_only");
        let plugins = dir.plugins_dir();
        let wasm = plugins.join("test-plugin.wasm");
        let embedded = manifest_json("test-plugin", "1.4.0", &["state.read", "send"]);
        std::fs::write(&wasm, embedded_fixture(&embedded)).unwrap();
        assert_eq!(
            updater::installed_capabilities(&plugins, "test-plugin").unwrap(),
            vec!["send".to_string(), "state.read".to_string()]
        );
        assert_eq!(
            updater::installed_manifest_version(&plugins, "test-plugin")
                .unwrap()
                .as_deref(),
            Some("1.4.0")
        );
        let (_sandbox, manager) = manager_for(dir.path()).await;
        assert_eq!(manager.load_plugins().await.unwrap(), 1);
        let loaded = manager.list_plugins().await;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].info.name, "test-plugin");
        assert_eq!(loaded[0].info.version, "1.4.0");
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            vec!["send".to_string(), "state.read".to_string()]
        );
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn malformed_embedded_manifest_refuses_load_instead_of_falling_back() {
        let dir = TestDir::new("embedded_invalid");
        let plugins = dir.plugins_dir();
        let broken = plugins.join("broken-plugin.wasm");
        std::fs::write(&broken, embedded_fixture("{not json")).unwrap();
        write_manifest(&broken, "broken-plugin", "1.0.0", &["state.read", "send"]);

        let truncated = plugins.join("truncated-plugin.wasm");
        let mut bytes = fixture_bytes();
        bytes.push(0);
        bytes.push(0x7f);
        std::fs::write(&truncated, bytes).unwrap();
        write_manifest(&truncated, "truncated-plugin", "1.0.0", &["send"]);

        let bad_schema = plugins.join("bad-schema-plugin.wasm");
        let mut value: serde_json::Value =
            serde_json::from_str(&manifest_json("bad-schema-plugin", "1.0.0", &["send"])).unwrap();
        value["schema_version"] = serde_json::json!(3);
        std::fs::write(&bad_schema, embedded_fixture(&value.to_string())).unwrap();
        write_manifest(&bad_schema, "bad-schema-plugin", "1.0.0", &["send"]);

        let (_sandbox, manager) = manager_for(dir.path()).await;
        assert_eq!(
            manager.load_plugins().await.unwrap(),
            0,
            "a malformed embedded manifest must not fall back to its sibling file"
        );
        let error = manager
            .load_plugin_file(&broken)
            .await
            .expect_err("malformed embedded JSON must refuse the load");
        assert!(error.contains("not a valid manifest"), "{error}");
        let error = manager
            .load_plugin_file(&truncated)
            .await
            .expect_err("truncated section must refuse the load");
        assert!(error.contains("truncated"), "{error}");
        let error = manager
            .load_plugin_file(&bad_schema)
            .await
            .expect_err("invalid schema must refuse the load");
        assert!(
            error.contains("unsupported manifest schema version"),
            "{error}"
        );
        assert!(manager.list_plugins().await.is_empty());

        // Negative control: fixing the embedded manifest makes the plugin load.
        let fixed = manifest_json("broken-plugin", "1.0.0", &["state.read", "send"]);
        std::fs::write(&broken, embedded_fixture(&fixed)).unwrap();
        let meta = manager
            .load_plugin_file(&broken)
            .await
            .expect("valid embedded manifest must load");
        assert_eq!(meta.info.name, "broken-plugin");
        assert_eq!(meta.info.version, "1.0.0");
        assert_eq!(manager.list_plugins().await.len(), 1);
    }

    // ── Update verification, pending approval and rollback ─────────────

    #[tokio::test]
    async fn update_with_wrong_sha256_is_rejected_without_touching_installed_files() {
        let dir = TestDir::new("sha_mismatch");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let plugins = dir.plugins_dir();
        let before_wasm = std::fs::read(plugins.join("test-plugin.wasm")).unwrap();
        let before_manifest = std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap();
        let asset = stage_asset(
            dir.path(),
            "next",
            "2.0.0",
            &["state.read", "send", "timer"],
        );

        let wrong = "0".repeat(64);
        let error = manager
            .update_plugin("test-plugin", &asset.wasm, &wrong, None)
            .await
            .expect_err("a wrong SHA256 must reject the update");
        assert!(error.contains("SHA256 mismatch"), "{error}");
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            before_wasm
        );
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap(),
            before_manifest
        );
        assert!(manager.pending_updates().is_empty());
        assert!(!plugins.join("test-plugin.pending.json").exists());
        assert!(updater::read_version_index(&plugins, "test-plugin")
            .unwrap()
            .versions
            .is_empty());
        assert_eq!(manager.list_plugins().await[0].info.version, "1.0.0");
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert_eq!(report.active_version.as_deref(), Some("1.0.0"));
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());

        // Negative control: the same asset with the expected digest is applied.
        let outcome = manager
            .update_plugin("test-plugin", &asset.wasm, &asset.sha256, None)
            .await
            .expect("matching digest must apply");
        match outcome {
            UpdateOutcome::Applied {
                old_version,
                new_version,
                ..
            } => {
                assert_eq!(old_version, "1.0.0");
                assert_eq!(new_version, "2.0.0");
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert_eq!(manager.list_plugins().await[0].info.version, "2.0.0");
    }

    #[tokio::test]
    async fn updates_keep_three_backups_and_rollback_steps_back_through_history() {
        let dir = TestDir::new("versions_rollback");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let plugins = dir.plugins_dir();

        for version in ["2.0.0", "3.0.0", "4.0.0", "5.0.0"] {
            let asset = stage_asset(dir.path(), "next", version, &["state.read", "send"]);
            let outcome = manager
                .update_plugin("test-plugin", &asset.wasm, &asset.sha256, None)
                .await
                .unwrap_or_else(|error| panic!("update to {version} failed: {error}"));
            match outcome {
                UpdateOutcome::Applied { new_version, .. } => assert_eq!(new_version, version),
                other => panic!("expected Applied for {version}, got {other:?}"),
            }
            assert_eq!(manager.list_plugins().await[0].info.version, version);
            assert!(manager
                .call_plugin_api("test-plugin", "ping", Vec::new())
                .await
                .is_ok());
        }

        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert_eq!(report.active_version.as_deref(), Some("5.0.0"));
        assert_eq!(report.versions.len(), updater::MAX_RETAINED_VERSIONS);
        let retained: Vec<&str> = report
            .versions
            .iter()
            .map(|record| record.version.as_str())
            .collect();
        assert_eq!(
            retained,
            vec!["2.0.0", "3.0.0", "4.0.0"],
            "oldest backups (including 1.0.0) must be pruned beyond the limit"
        );
        let versions_root = plugins.join(".versions").join("test-plugin");
        let snapshot_dirs = std::fs::read_dir(&versions_root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .count();
        assert_eq!(
            snapshot_dirs,
            updater::MAX_RETAINED_VERSIONS,
            "pruned snapshot directories must be removed from disk"
        );
        for record in &report.versions {
            assert!(versions_root.join(&record.snapshot).is_dir());
        }

        let mut previous = "5.0.0";
        for target in ["4.0.0", "3.0.0", "2.0.0"] {
            let outcome = manager.rollback_plugin("test-plugin").await.unwrap();
            assert_eq!(outcome.from_version, previous);
            assert_eq!(outcome.to_version, target);
            assert_eq!(manager.list_plugins().await[0].info.version, target);
            assert!(manager
                .call_plugin_api("test-plugin", "ping", Vec::new())
                .await
                .is_ok());
            previous = target;
        }
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert_eq!(report.active_version.as_deref(), Some("2.0.0"));
        assert!(report.versions.is_empty());
        assert_eq!(
            std::fs::read_dir(&versions_root)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_dir())
                .count(),
            0,
            "consumed backups must be removed"
        );
        let error = manager
            .rollback_plugin("test-plugin")
            .await
            .expect_err("an exhausted history must not roll back further");
        assert!(error.contains("no previous version"), "{error}");
        assert_eq!(manager.list_plugins().await[0].info.version, "2.0.0");
    }

    #[tokio::test]
    async fn concurrent_updates_are_serialized_without_duplicate_instances() {
        let dir = TestDir::new("concurrent_updates");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let first = stage_asset(dir.path(), "first", "2.0.0", &["state.read", "send"]);
        let second = stage_asset(dir.path(), "second", "3.0.0", &["state.read", "send"]);
        // Both assets keep the capability set unchanged, so both are applied;
        // the update gate serializes the backup/install/load transactions.
        let (left, right) = tokio::join!(
            manager.update_plugin("test-plugin", &first.wasm, &first.sha256, None),
            manager.update_plugin("test-plugin", &second.wasm, &second.sha256, None),
        );
        assert!(left.is_ok(), "first concurrent update failed: {left:?}");
        assert!(right.is_ok(), "second concurrent update failed: {right:?}");
        let loaded = manager.list_plugins().await;
        assert_eq!(loaded.len(), 1, "a single instance must remain loaded");
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert!(report.pending.is_none());
        assert_eq!(report.versions.len(), 2);
        assert_eq!(report.versions[0].version, "1.0.0");
        let active = report.active_version.unwrap_or_default();
        assert!(active == "2.0.0" || active == "3.0.0", "{active}");
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn sensitive_update_is_staged_for_approval_and_old_version_keeps_serving() {
        let dir = TestDir::new("pending_approve");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let plugins = dir.plugins_dir();
        let before_wasm = std::fs::read(plugins.join("test-plugin.wasm")).unwrap();
        let before_manifest = std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap();
        let asset = stage_asset(
            dir.path(),
            "sensitive",
            "3.0.0",
            &["state.read", "send", "admin"],
        );

        let outcome = manager
            .update_plugin("test-plugin", &asset.wasm, &asset.sha256, None)
            .await
            .unwrap();
        match outcome {
            UpdateOutcome::PendingApproval {
                name,
                old_version,
                new_version,
                sensitive_added,
                ..
            } => {
                assert_eq!(name, "test-plugin");
                assert_eq!(old_version, "1.0.0");
                assert_eq!(new_version, "3.0.0");
                assert_eq!(sensitive_added, vec!["admin".to_string()]);
            }
            other => panic!("expected PendingApproval, got {other:?}"),
        }

        // Not activated: files, loaded version and serving behaviour are unchanged.
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            before_wasm
        );
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap(),
            before_manifest
        );
        assert_eq!(manager.list_plugins().await[0].info.version, "1.0.0");
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert_eq!(report.active_version.as_deref(), Some("1.0.0"));
        assert!(
            report.versions.is_empty(),
            "staging must not create a version backup"
        );
        let pending = report.pending.expect("pending state must be visible");
        assert_eq!(pending.name, "test-plugin");
        assert_eq!(pending.old_version, "1.0.0");
        assert_eq!(pending.new_version, "3.0.0");
        assert_eq!(pending.sensitive_added, vec!["admin".to_string()]);
        assert!(pending.created_at_ms > 0);
        assert_eq!(manager.pending_updates(), vec![pending.clone()]);
        assert!(plugins.join("test-plugin.pending.json").is_file());
        assert!(plugins
            .join(".pending")
            .join("test-plugin")
            .join("plugin.wasm")
            .is_file());

        // Approve: the staged version becomes active and the old version is backed up.
        let approved = manager.approve_plugin_update("test-plugin").await.unwrap();
        match approved {
            UpdateOutcome::Applied {
                old_version,
                new_version,
                ..
            } => {
                assert_eq!(old_version, "1.0.0");
                assert_eq!(new_version, "3.0.0");
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert_eq!(manager.list_plugins().await[0].info.version, "3.0.0");
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
        assert!(manager.pending_updates().is_empty());
        assert!(!plugins.join("test-plugin.pending.json").exists());
        assert!(!plugins.join(".pending").join("test-plugin").exists());
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert!(report.pending.is_none());
        assert_eq!(report.versions.len(), 1);
        assert_eq!(report.versions[0].version, "1.0.0");
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            vec![
                "admin".to_string(),
                "send".to_string(),
                "state.read".to_string()
            ]
        );

        // Approve/reject after the decision are clear no-ops instead of re-applying.
        let error = manager
            .approve_plugin_update("test-plugin")
            .await
            .expect_err("no pending update remains");
        assert!(error.contains("no pending update"), "{error}");
        let error = manager
            .reject_plugin_update("test-plugin")
            .await
            .expect_err("no pending update remains");
        assert!(error.contains("no pending update"), "{error}");
        assert_eq!(manager.list_plugins().await[0].info.version, "3.0.0");
    }

    #[tokio::test]
    async fn reject_discards_pending_update_and_keeps_the_active_version() {
        let dir = TestDir::new("pending_reject");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let plugins = dir.plugins_dir();
        let before_wasm = std::fs::read(plugins.join("test-plugin.wasm")).unwrap();
        let asset = stage_asset(
            dir.path(),
            "sensitive",
            "3.0.0",
            &["state.read", "send", "admin"],
        );
        assert!(matches!(
            manager
                .update_plugin("test-plugin", &asset.wasm, &asset.sha256, None)
                .await
                .unwrap(),
            UpdateOutcome::PendingApproval { .. }
        ));

        let discarded = manager.reject_plugin_update("test-plugin").await.unwrap();
        assert_eq!(discarded.name, "test-plugin");
        assert_eq!(discarded.new_version, "3.0.0");
        assert_eq!(discarded.sensitive_added, vec!["admin".to_string()]);
        assert!(manager.pending_updates().is_empty());
        assert!(!plugins.join("test-plugin.pending.json").exists());
        assert!(!plugins.join(".pending").join("test-plugin").exists());
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            before_wasm
        );
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert!(report.pending.is_none());
        assert!(report.versions.is_empty());
        assert_eq!(report.active_version.as_deref(), Some("1.0.0"));
        assert_eq!(manager.list_plugins().await[0].info.version, "1.0.0");
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
        let error = manager
            .reject_plugin_update("test-plugin")
            .await
            .expect_err("already rejected");
        assert!(error.contains("no pending update"), "{error}");
    }

    #[tokio::test]
    async fn pending_update_survives_restart_and_can_be_approved_later() {
        let dir = TestDir::new("pending_restart");
        let plugins = dir.plugins_dir();
        let asset = stage_asset(
            dir.path(),
            "sensitive",
            "3.0.0",
            &["state.read", "send", "admin"],
        );
        {
            let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
            assert!(matches!(
                manager
                    .update_plugin("test-plugin", &asset.wasm, &asset.sha256, None)
                    .await
                    .unwrap(),
                UpdateOutcome::PendingApproval { .. }
            ));
            manager
                .cleanup_all()
                .await
                .expect("cleanup before simulated restart");
        }

        // A fresh manager on the same directory loads the old active version,
        // ignores staged files in the wasm scan and still sees the pending state.
        let (_sandbox, manager) = manager_for(dir.path()).await;
        assert_eq!(manager.load_plugins().await.unwrap(), 1);
        assert_eq!(manager.list_plugins().await[0].info.version, "1.0.0");
        assert_eq!(manager.pending_updates().len(), 1);
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert!(report.pending.is_some());

        let approved = manager.approve_plugin_update("test-plugin").await.unwrap();
        match approved {
            UpdateOutcome::Applied {
                old_version,
                new_version,
                ..
            } => {
                assert_eq!(old_version, "1.0.0");
                assert_eq!(new_version, "3.0.0");
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert_eq!(manager.list_plugins().await[0].info.version, "3.0.0");
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
        assert!(manager.pending_updates().is_empty());
        assert!(!plugins.join(".pending").join("test-plugin").exists());
        assert!(!plugins.join("test-plugin.pending.json").exists());
    }

    #[tokio::test]
    async fn invalid_assets_and_failed_activation_leave_no_half_updated_state() {
        let dir = TestDir::new("failure_safety");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let plugins = dir.plugins_dir();
        let before_wasm = std::fs::read(plugins.join("test-plugin.wasm")).unwrap();
        let before_manifest = std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap();

        // 1. Manifest declaring an unknown capability: rejected before any write.
        let bad_manifest = stage_asset(dir.path(), "bad-manifest", "2.0.0", &["root.everything"]);
        let error = manager
            .update_plugin(
                "test-plugin",
                &bad_manifest.wasm,
                &bad_manifest.sha256,
                None,
            )
            .await
            .expect_err("invalid manifest must reject the update");
        assert!(error.contains("unknown capability"), "{error}");
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            before_wasm
        );
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap(),
            before_manifest
        );
        assert!(manager.pending_updates().is_empty());
        assert!(updater::read_version_index(&plugins, "test-plugin")
            .unwrap()
            .versions
            .is_empty());

        // 2. Non-wasm payload with a matching digest: rejected up front.
        let assets = dir.assets_dir();
        std::fs::create_dir_all(&assets).unwrap();
        let fake = assets.join("fake.wasm");
        std::fs::write(&fake, b"this is not wasm").unwrap();
        let fake_sha = updater::sha256_hex(&std::fs::read(&fake).unwrap());
        let error = manager
            .update_plugin("test-plugin", &fake, &fake_sha, None)
            .await
            .expect_err("non-wasm payload must be rejected");
        assert!(error.contains("not a WebAssembly module"), "{error}");
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            before_wasm
        );

        // 3. A valid wasm payload that fails component loading must restore the
        // previous version and drop the transaction backup.
        let corrupt = assets.join("corrupt.wasm");
        std::fs::write(&corrupt, b"\0asm\x01\0\0\0").unwrap();
        std::fs::write(
            corrupt.with_extension("manifest.json"),
            manifest_json("test-plugin", "2.0.0", &["state.read", "send"]),
        )
        .unwrap();
        let corrupt_sha = updater::sha256_hex(&std::fs::read(&corrupt).unwrap());
        let error = manager
            .update_plugin("test-plugin", &corrupt, &corrupt_sha, None)
            .await
            .expect_err("unloadable component must fail the update");
        assert!(error.contains("failed to load"), "{error}");
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            before_wasm
        );
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap(),
            before_manifest
        );
        assert!(
            updater::read_version_index(&plugins, "test-plugin")
                .unwrap()
                .versions
                .is_empty(),
            "a failed update must not leave a bogus backup entry"
        );
        assert!(manager.pending_updates().is_empty());
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert_eq!(report.active_version.as_deref(), Some("1.0.0"));
        assert!(report.versions.is_empty());
        let loaded = manager.list_plugins().await;
        assert_eq!(loaded.len(), 1, "the previous version must be reloaded");
        assert_eq!(loaded[0].info.version, "1.0.0");
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn tampered_pending_asset_is_refused_and_pending_state_stays_retryable() {
        let dir = TestDir::new("pending_tamper");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let plugins = dir.plugins_dir();
        let before_wasm = std::fs::read(plugins.join("test-plugin.wasm")).unwrap();
        let asset = stage_asset(
            dir.path(),
            "sensitive",
            "3.0.0",
            &["state.read", "send", "admin"],
        );
        assert!(matches!(
            manager
                .update_plugin("test-plugin", &asset.wasm, &asset.sha256, None)
                .await
                .unwrap(),
            UpdateOutcome::PendingApproval { .. }
        ));

        let staged = plugins
            .join(".pending")
            .join("test-plugin")
            .join(updater::SNAPSHOT_WASM_FILE);
        std::fs::write(&staged, b"\0asm tampered").unwrap();
        let error = manager
            .approve_plugin_update("test-plugin")
            .await
            .expect_err("a tampered staged payload must be refused");
        assert!(error.contains("changed after staging"), "{error}");
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            before_wasm
        );
        assert_eq!(manager.list_plugins().await[0].info.version, "1.0.0");
        assert_eq!(
            manager.pending_updates().len(),
            1,
            "pending state stays for retry or reject"
        );
        assert!(updater::read_version_index(&plugins, "test-plugin")
            .unwrap()
            .versions
            .is_empty());
        let discarded = manager.reject_plugin_update("test-plugin").await.unwrap();
        assert_eq!(discarded.new_version, "3.0.0");
        assert!(manager.pending_updates().is_empty());
    }

    #[tokio::test]
    async fn corrupted_backup_is_refused_and_active_version_stays() {
        let dir = TestDir::new("rollback_corrupt");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let plugins = dir.plugins_dir();
        let asset = stage_asset(dir.path(), "next", "2.0.0", &["state.read", "send"]);
        manager
            .update_plugin("test-plugin", &asset.wasm, &asset.sha256, None)
            .await
            .unwrap();
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        let backup = report.versions[0].clone();
        let snapshot_wasm = updater::snapshot_dir(&plugins, "test-plugin", &backup.snapshot)
            .join(updater::SNAPSHOT_WASM_FILE);
        std::fs::write(&snapshot_wasm, b"\0asm tampered backup").unwrap();

        let error = manager
            .rollback_plugin("test-plugin")
            .await
            .expect_err("a corrupted backup must be refused");
        assert!(error.contains("corrupted"), "{error}");
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert_eq!(report.active_version.as_deref(), Some("2.0.0"));
        assert_eq!(report.versions.len(), 1);
        assert_eq!(manager.list_plugins().await[0].info.version, "2.0.0");
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn legacy_plugin_update_uses_sidecar_and_rollback_restores_legacy_layout() {
        let dir = TestDir::new("legacy_update");
        let plugins = dir.plugins_dir();
        install_fixture_wasm(&plugins, "test-plugin");
        let (_sandbox, manager) = manager_for(dir.path()).await;
        assert_eq!(manager.load_plugins().await.unwrap(), 1);
        assert_eq!(manager.list_plugins().await[0].info.version, "0.1.0-test");
        let defaults = sorted_default_capabilities();
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            defaults
        );

        // Update asset without a manifest: its legacy sidecar declares the new
        // grant (only removals here, so no approval is needed).
        let assets = dir.assets_dir();
        std::fs::create_dir_all(&assets).unwrap();
        let asset = assets.join("test-plugin.wasm");
        std::fs::copy(fixture_wasm_path(), &asset).unwrap();
        std::fs::write(
            assets.join("test-plugin.capabilities.json"),
            r#"["state.read","send"]"#,
        )
        .unwrap();
        let sha = updater::sha256_hex(&std::fs::read(&asset).unwrap());
        let outcome = manager
            .update_plugin("test-plugin", &asset, &sha, None)
            .await
            .unwrap();
        match outcome {
            UpdateOutcome::Applied {
                old_version,
                new_version,
                ..
            } => {
                assert_eq!(old_version, "0.1.0-test");
                assert_eq!(new_version, "0.0.0");
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert!(!plugins.join("test-plugin.manifest.json").exists());
        assert!(plugins.join("test-plugin.capabilities.json").exists());
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            vec!["send".to_string(), "state.read".to_string()]
        );
        assert_eq!(manager.list_plugins().await[0].info.version, "0.1.0-test");

        // Rollback restores the original no-manifest, no-sidecar install.
        let outcome = manager.rollback_plugin("test-plugin").await.unwrap();
        assert_eq!(outcome.to_version, "0.1.0-test");
        assert!(!plugins.join("test-plugin.capabilities.json").exists());
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            defaults
        );
        assert_eq!(manager.list_plugins().await[0].info.version, "0.1.0-test");
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn embedded_manifest_update_applies_and_rollback_restores_previous_layout() {
        let dir = TestDir::new("embedded_update");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let plugins = dir.plugins_dir();
        let before_wasm = std::fs::read(plugins.join("test-plugin.wasm")).unwrap();
        let before_manifest = std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap();
        let asset = stage_embedded_asset(
            dir.path(),
            "next",
            &manifest_json("test-plugin", "2.0.0", &["state.read", "send"]),
        );
        let outcome = manager
            .update_plugin("test-plugin", &asset.wasm, &asset.sha256, None)
            .await
            .expect("embedded update must apply without approval");
        match outcome {
            UpdateOutcome::Applied {
                old_version,
                new_version,
                ..
            } => {
                assert_eq!(old_version, "1.0.0");
                assert_eq!(new_version, "2.0.0");
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            std::fs::read(&asset.wasm).unwrap()
        );
        assert!(
            !plugins.join("test-plugin.manifest.json").exists(),
            "a stale sibling manifest must not survive an embedded update"
        );
        assert!(!plugins.join("test-plugin.capabilities.json").exists());
        assert_eq!(manager.list_plugins().await[0].info.version, "2.0.0");
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            vec!["send".to_string(), "state.read".to_string()]
        );
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        assert_eq!(report.active_version.as_deref(), Some("2.0.0"));
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());

        // Rolling back restores the sibling-manifest layout of version 1.0.0.
        let outcome = manager.rollback_plugin("test-plugin").await.unwrap();
        assert_eq!(outcome.from_version, "2.0.0");
        assert_eq!(outcome.to_version, "1.0.0");
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            before_wasm
        );
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap(),
            before_manifest
        );
        assert_eq!(manager.list_plugins().await[0].info.version, "1.0.0");
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            vec!["send".to_string(), "state.read".to_string()]
        );
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn embedded_sensitive_update_requires_approval_and_approve_revalidates_embedded() {
        let dir = TestDir::new("embedded_pending");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let plugins = dir.plugins_dir();
        let before_manifest = std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap();
        let asset = stage_embedded_asset(
            dir.path(),
            "sensitive",
            &manifest_json("test-plugin", "3.0.0", &["state.read", "send", "admin"]),
        );
        let outcome = manager
            .update_plugin("test-plugin", &asset.wasm, &asset.sha256, None)
            .await
            .unwrap();
        match outcome {
            UpdateOutcome::PendingApproval {
                old_version,
                new_version,
                sensitive_added,
                ..
            } => {
                assert_eq!(old_version, "1.0.0");
                assert_eq!(new_version, "3.0.0");
                assert_eq!(sensitive_added, vec!["admin".to_string()]);
            }
            other => panic!("expected PendingApproval, got {other:?}"),
        }
        assert_eq!(manager.list_plugins().await[0].info.version, "1.0.0");
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap(),
            before_manifest
        );
        let report = manager.plugin_version_report("test-plugin").await.unwrap();
        let pending = report.pending.expect("pending state must be visible");
        assert_eq!(
            pending.new_capabilities,
            vec![
                "admin".to_string(),
                "send".to_string(),
                "state.read".to_string()
            ]
        );

        // Approval re-reads the staged wasm and accepts the embedded declaration.
        let approved = manager.approve_plugin_update("test-plugin").await.unwrap();
        match approved {
            UpdateOutcome::Applied {
                old_version,
                new_version,
                ..
            } => {
                assert_eq!(old_version, "1.0.0");
                assert_eq!(new_version, "3.0.0");
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert_eq!(manager.list_plugins().await[0].info.version, "3.0.0");
        assert_eq!(
            manager.plugin_capabilities("test-plugin").await.unwrap(),
            vec![
                "admin".to_string(),
                "send".to_string(),
                "state.read".to_string()
            ]
        );
        assert!(manager.pending_updates().is_empty());
        assert!(!plugins.join("test-plugin.manifest.json").exists());
        assert!(!plugins.join(".pending").join("test-plugin").exists());
        assert!(manager
            .call_plugin_api("test-plugin", "ping", Vec::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn embedded_update_with_malformed_manifest_is_rejected_before_writes() {
        let dir = TestDir::new("embedded_update_bad");
        let (_sandbox, manager) = setup_installed(&dir, "1.0.0", &["state.read", "send"]).await;
        let plugins = dir.plugins_dir();
        let before_wasm = std::fs::read(plugins.join("test-plugin.wasm")).unwrap();
        let before_manifest = std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap();
        let assets = dir.assets_dir();
        std::fs::create_dir_all(&assets).unwrap();

        // A malformed pmp-manifest section must fail closed even though a valid
        // sibling manifest sits next to the asset.
        let asset = assets.join("bad-embedded.wasm");
        let mut bytes = fixture_bytes();
        bytes.push(0);
        bytes.push(0x7f);
        std::fs::write(&asset, &bytes).unwrap();
        write_manifest(&asset, "test-plugin", "2.0.0", &["state.read", "send"]);
        let sha = updater::sha256_hex(&bytes);
        let error = manager
            .update_plugin("test-plugin", &asset, &sha, None)
            .await
            .expect_err("malformed embedded section must reject the update");
        assert!(error.contains("truncated"), "{error}");
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            before_wasm
        );
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.manifest.json")).unwrap(),
            before_manifest
        );
        assert!(manager.pending_updates().is_empty());
        assert!(updater::read_version_index(&plugins, "test-plugin")
            .unwrap()
            .versions
            .is_empty());

        // Unknown capability in the embedded manifest is also rejected.
        let unknown = assets.join("bad-embedded-capability.wasm");
        let embedded = manifest_json("test-plugin", "2.0.0", &["root.everything"]);
        let bytes = embedded_fixture(&embedded);
        std::fs::write(&unknown, &bytes).unwrap();
        write_manifest(&unknown, "test-plugin", "2.0.0", &["state.read", "send"]);
        let sha = updater::sha256_hex(&bytes);
        let error = manager
            .update_plugin("test-plugin", &unknown, &sha, None)
            .await
            .expect_err("unknown embedded capability must reject the update");
        assert!(error.contains("unknown capability"), "{error}");
        assert_eq!(
            std::fs::read(plugins.join("test-plugin.wasm")).unwrap(),
            before_wasm
        );
        assert!(manager.pending_updates().is_empty());
    }
}
