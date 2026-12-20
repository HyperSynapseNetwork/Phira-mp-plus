//! Embedded plugin manifest (wasm custom section `pmp-manifest`).
//!
//! A plugin can carry its manifest v2 inside its own `.wasm` binary as a
//! custom section named [`EMBEDDED_MANIFEST_SECTION`]. The section contents are
//! the same UTF-8 JSON document as `<stem>.manifest.json`.
//!
//! The scanner below only walks the top-level section table, so it works for
//! both core wasm modules and component binaries without depending on a wasm
//! parser: every top-level section is `id: u8`, `size: LEB128(u32)` and
//! `payload: [u8; size]`. A custom section (id `0`) starts with a
//! LEB128-length-prefixed UTF-8 name followed by the section contents.
//!
//! Parsing is fail-closed: a malformed section table, an invalid custom
//! section name, or an invalid `pmp-manifest` payload is an error instead of
//! silently falling back to a sibling manifest file.

use super::updater;
use super::PluginManifestV2;
use std::path::Path;

/// Name of the custom section carrying an embedded manifest v2.
pub const EMBEDDED_MANIFEST_SECTION: &str = "pmp-manifest";

/// Magic bytes every WebAssembly binary starts with.
const WASM_MAGIC: &[u8] = b"\0asm";

/// `\0asm` followed by the 4-byte version field.
const WASM_HEADER_LEN: usize = 8;

/// Read the manifest embedded in `bytes` as a `pmp-manifest` custom section.
///
/// Returns `Ok(None)` when the binary has no such section. The section table is
/// walked from start to end without interpreting non-custom sections, so both
/// core wasm modules and component binaries are accepted. A malformed section
/// table, an invalid custom section name, or an invalid manifest payload is an
/// error; the caller must not fall back to a sibling manifest file.
pub fn read_embedded_manifest(bytes: &[u8]) -> Result<Option<PluginManifestV2>, String> {
    let mut cursor = Cursor::new(bytes);
    cursor.skip_wasm_header()?;
    let mut manifest = None;
    while cursor.offset < cursor.bytes.len() {
        let section_offset = cursor.position();
        let section_id = cursor.read_u8()?;
        let section_size = cursor.read_leb128_u32("section size")? as usize;
        let payload_start = cursor.position();
        let payload = cursor.read_bytes(section_size)?;
        if section_id != 0 {
            continue;
        }
        let mut custom = Cursor::with_base(payload, payload_start);
        let name_len = custom.read_leb128_u32("custom section name length")? as usize;
        let name = custom.read_bytes(name_len)?;
        let name = std::str::from_utf8(name).map_err(|error| {
            format!("custom section name at offset {payload_start} is not valid UTF-8: {error}")
        })?;
        if name != EMBEDDED_MANIFEST_SECTION {
            continue;
        }
        if manifest.is_some() {
            return Err(format!(
                "duplicate custom section '{EMBEDDED_MANIFEST_SECTION}' at offset {section_offset}"
            ));
        }
        let contents = &payload[custom.offset..];
        let raw = std::str::from_utf8(contents).map_err(|error| {
            format!(
                "custom section '{EMBEDDED_MANIFEST_SECTION}' at offset {section_offset} \
                 is not valid UTF-8: {error}"
            )
        })?;
        let parsed = PluginManifestV2::parse(raw).map_err(|error| {
            format!(
                "custom section '{EMBEDDED_MANIFEST_SECTION}' at offset {section_offset} \
                 is not a valid manifest: {error}"
            )
        })?;
        manifest = Some(parsed);
    }
    Ok(manifest)
}

/// Resolve the effective manifest of a wasm file.
///
/// The embedded `pmp-manifest` section wins over the sibling
/// `<stem>.manifest.json` file. Returns `Ok(None)` when neither exists, so the
/// caller can fall back to the legacy capability sidecar and the default grant.
/// A malformed embedded section or an invalid sibling manifest is an error.
pub fn load_effective_manifest(wasm_path: &Path) -> Result<Option<PluginManifestV2>, String> {
    let bytes = std::fs::read(wasm_path)
        .map_err(|error| format!("read plugin '{}': {error}", wasm_path.display()))?;
    let embedded = read_embedded_manifest(&bytes)
        .map_err(|error| format!("plugin '{}': {error}", wasm_path.display()))?;
    if let Some(manifest) = embedded {
        return Ok(Some(manifest));
    }
    updater::read_sibling_manifest_for_wasm(wasm_path)
}

/// Byte cursor over `bytes` that reports offsets relative to `base`.
struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
    base: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            offset: 0,
            base: 0,
        }
    }

    fn with_base(bytes: &'a [u8], base: usize) -> Self {
        Self {
            bytes,
            offset: 0,
            base,
        }
    }

    fn position(&self) -> usize {
        self.base + self.offset
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.offset)
    }

    fn skip_wasm_header(&mut self) -> Result<(), String> {
        let Some(header) = self.bytes.get(..WASM_HEADER_LEN) else {
            return Err(format!(
                "WebAssembly binary is only {} bytes; a header needs {WASM_HEADER_LEN} bytes",
                self.bytes.len()
            ));
        };
        if !header.starts_with(WASM_MAGIC) {
            return Err("not a WebAssembly binary: missing '\\0asm' magic".to_string());
        }
        self.offset = WASM_HEADER_LEN;
        Ok(())
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let Some(byte) = self.bytes.get(self.offset) else {
            return Err(format!(
                "unexpected end of WebAssembly binary at offset {}",
                self.position()
            ));
        };
        self.offset += 1;
        Ok(*byte)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], String> {
        let remaining = self.remaining();
        let end = self
            .offset
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| {
                format!(
                    "truncated WebAssembly binary at offset {}: declared {len} bytes, \
                     only {remaining} remain",
                    self.position()
                )
            })?;
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn read_leb128_u32(&mut self, what: &str) -> Result<u32, String> {
        let start = self.position();
        let mut value = 0u32;
        let mut shift = 0u32;
        loop {
            let byte = self
                .read_u8()
                .map_err(|_| format!("truncated {what} at offset {start}: end of binary"))?;
            let low = u32::from(byte & 0x7f);
            if shift == 28 && low > 0x0f {
                return Err(format!(
                    "invalid {what} at offset {start}: LEB128 value exceeds u32"
                ));
            }
            value |= low << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
            if shift >= 32 {
                return Err(format!(
                    "invalid {what} at offset {start}: LEB128 encoding is too long"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn valid_manifest_json(name: &str, version: &str, capabilities: &[&str]) -> String {
        serde_json::json!({
            "schema_version": 2,
            "name": name,
            "version": version,
            "api_version": 3,
            "capabilities": capabilities,
        })
        .to_string()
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

    fn raw_section(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut section = vec![id];
        section.extend_from_slice(&encode_leb128(payload.len() as u32));
        section.extend_from_slice(payload);
        section
    }

    fn custom_section_bytes(name: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut body = encode_leb128(name.len() as u32);
        body.extend_from_slice(name);
        body.extend_from_slice(payload);
        raw_section(0, &body)
    }

    fn custom_section(name: &str, payload: &[u8]) -> Vec<u8> {
        custom_section_bytes(name.as_bytes(), payload)
    }

    fn wasm_module(sections: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = b"\0asm\x01\0\0\0".to_vec();
        for section in sections {
            bytes.extend_from_slice(section);
        }
        bytes
    }

    fn wasm_component(sections: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = b"\0asm\x0d\x00\x01\x00".to_vec();
        for section in sections {
            bytes.extend_from_slice(section);
        }
        bytes
    }

    fn embedded_module(manifest: &str) -> Vec<u8> {
        let section = custom_section(EMBEDDED_MANIFEST_SECTION, manifest.as_bytes());
        wasm_module(&[section])
    }

    fn test_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "plugin_embedded_{tag}_{}_{}",
            std::process::id(),
            nonce
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_manifest_embedded_in_a_core_module() {
        let json = valid_manifest_json("embedded", "2.0.0", &["state.read", "send"]);
        let bytes = wasm_module(&[
            raw_section(1, b"\x00"),
            custom_section(EMBEDDED_MANIFEST_SECTION, json.as_bytes()),
        ]);
        let manifest = read_embedded_manifest(&bytes)
            .expect("scan core module")
            .expect("manifest present");
        assert_eq!(manifest.name, "embedded");
        assert_eq!(manifest.version, "2.0.0");
        assert_eq!(
            manifest.capabilities(),
            &["state.read".to_string(), "send".to_string()]
        );
    }

    #[test]
    fn reads_manifest_embedded_in_a_component_binary() {
        let json = valid_manifest_json("component-plugin", "1.0.0", &["state.read"]);
        let bytes = wasm_component(&[
            raw_section(7, b"\x00\x01\x02"),
            raw_section(1, b"\x00asm\x01\x00\x00\x00"),
            custom_section("producers", b"processed-by\x00\xff"),
            custom_section(EMBEDDED_MANIFEST_SECTION, json.as_bytes()),
        ]);
        let manifest = read_embedded_manifest(&bytes)
            .expect("scan component")
            .expect("manifest present");
        assert_eq!(manifest.name, "component-plugin");
        assert_eq!(manifest.version, "1.0.0");
        assert_eq!(manifest.capabilities(), &["state.read".to_string()]);
    }

    #[test]
    fn missing_section_returns_none() {
        let without_manifest = [
            wasm_module(&[]),
            wasm_module(&[raw_section(1, b"\x00")]),
            wasm_module(&[custom_section("producers", b"x")]),
            wasm_component(&[custom_section("name", b"\x03foo")]),
        ];
        for bytes in without_manifest {
            assert!(
                read_embedded_manifest(&bytes).unwrap().is_none(),
                "binary without pmp-manifest must yield None"
            );
        }
    }

    #[test]
    fn picks_pmp_manifest_and_ignores_other_custom_sections() {
        let json = valid_manifest_json("embedded", "2.0.0", &["state.read", "send"]);
        let bytes = wasm_module(&[
            custom_section("producers", b"\x01\xff\xfe\x00"),
            raw_section(1, b"\x00"),
            custom_section("name", b"plugin"),
            custom_section(EMBEDDED_MANIFEST_SECTION, json.as_bytes()),
            custom_section("component-name", b"\x08embedded"),
        ]);
        let manifest = read_embedded_manifest(&bytes)
            .expect("scan")
            .expect("manifest present");
        assert_eq!(manifest.name, "embedded");
        assert_eq!(
            manifest.capabilities(),
            &["state.read".to_string(), "send".to_string()]
        );
    }

    #[test]
    fn rejects_non_wasm_and_truncated_headers() {
        let invalid: [&[u8]; 4] = [b"", b"\0asm", b"\0asm\x01\0\0", b"not wasm"];
        for bytes in invalid {
            assert!(
                read_embedded_manifest(bytes).is_err(),
                "bytes {bytes:?} must be rejected"
            );
        }
        let error = read_embedded_manifest(b"not wasm at all").expect_err("bad magic");
        assert!(error.contains("magic"), "{error}");
        let error = read_embedded_manifest(b"\0asm").expect_err("short header");
        assert!(error.contains("header"), "{error}");
    }

    #[test]
    fn rejects_invalid_manifest_payloads() {
        let bad_json = embedded_module("{not json");
        let error = read_embedded_manifest(&bad_json).expect_err("bad JSON");
        assert!(error.contains(EMBEDDED_MANIFEST_SECTION), "{error}");
        assert!(error.contains("not a valid manifest"), "{error}");

        let bad_utf8 = wasm_module(&[custom_section(EMBEDDED_MANIFEST_SECTION, b"\xff\xfe")]);
        let error = read_embedded_manifest(&bad_utf8).expect_err("bad UTF-8");
        assert!(error.contains("valid UTF-8"), "{error}");

        let mut value: serde_json::Value =
            serde_json::from_str(&valid_manifest_json("demo", "1.0.0", &["send"])).unwrap();
        value["schema_version"] = serde_json::json!(3);
        let bad_schema = embedded_module(&value.to_string());
        let error = read_embedded_manifest(&bad_schema).expect_err("bad schema");
        assert!(
            error.contains("unsupported manifest schema version"),
            "{error}"
        );

        let unknown_json = valid_manifest_json("demo", "1.0.0", &["root.everything"]);
        let unknown_capability = embedded_module(&unknown_json);
        let error = read_embedded_manifest(&unknown_capability).expect_err("unknown capability");
        assert!(error.contains("unknown capability"), "{error}");
    }

    #[test]
    fn rejects_invalid_custom_section_name_utf8() {
        let bytes = wasm_module(&[custom_section_bytes(b"\xff\xfe", b"{}")]);
        let error = read_embedded_manifest(&bytes).expect_err("invalid name");
        assert!(error.contains("custom section name"), "{error}");
        assert!(error.contains("valid UTF-8"), "{error}");
    }

    #[test]
    fn rejects_truncated_sections_and_overlong_lengths() {
        let json = valid_manifest_json("demo", "1.0.0", &["send"]);
        let mut cut = embedded_module(&json);
        cut.truncate(cut.len() - 3);
        let error = read_embedded_manifest(&cut).expect_err("truncated payload");
        assert!(error.contains("truncated"), "{error}");

        let truncated_section = wasm_module(&[vec![0x01, 0x05]]);
        let error = read_embedded_manifest(&truncated_section).expect_err("truncated section");
        assert!(error.contains("truncated"), "{error}");

        let truncated_size = wasm_module(&[vec![0x00, 0x80]]);
        let error = read_embedded_manifest(&truncated_size).expect_err("truncated size");
        assert!(error.contains("section size"), "{error}");

        let overlong = wasm_module(&[vec![0x00, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01]]);
        let error = read_embedded_manifest(&overlong).expect_err("overlong LEB128");
        assert!(error.contains("too long"), "{error}");

        let overflowing = wasm_module(&[vec![0x00, 0xff, 0xff, 0xff, 0xff, 0x7f]]);
        let error = read_embedded_manifest(&overflowing).expect_err("overflowing LEB128");
        assert!(error.contains("exceeds u32"), "{error}");

        let mut body = encode_leb128(64);
        body.extend_from_slice(b"pmp-manifest");
        let truncated_name = wasm_module(&[raw_section(0, &body)]);
        let error = read_embedded_manifest(&truncated_name).expect_err("truncated name");
        assert!(error.contains("truncated"), "{error}");
    }

    #[test]
    fn rejects_duplicate_manifest_sections() {
        let json = valid_manifest_json("demo", "1.0.0", &["send"]);
        let bytes = wasm_module(&[
            custom_section(EMBEDDED_MANIFEST_SECTION, json.as_bytes()),
            custom_section(EMBEDDED_MANIFEST_SECTION, json.as_bytes()),
        ]);
        let error = read_embedded_manifest(&bytes).expect_err("duplicate section");
        assert!(error.contains("duplicate"), "{error}");
    }

    #[test]
    fn effective_manifest_prefers_embedded_and_falls_back_to_sibling() {
        let dir = test_dir("effective");
        let wasm = dir.join("demo.wasm");
        let sibling = dir.join("demo.manifest.json");
        let embedded_json = valid_manifest_json("demo", "2.0.0", &["state.read"]);
        let sibling_json = valid_manifest_json("demo", "1.0.0", &["send"]);

        std::fs::write(&sibling, &sibling_json).unwrap();
        let embedded_bytes = embedded_module(&embedded_json);
        std::fs::write(&wasm, embedded_bytes).unwrap();
        let parsed = load_effective_manifest(&wasm)
            .expect("read")
            .expect("embedded manifest wins");
        assert_eq!(parsed.version, "2.0.0");
        assert_eq!(parsed.capabilities(), &["state.read".to_string()]);

        // Without the embedded section the sibling manifest is used.
        std::fs::write(&wasm, wasm_module(&[])).unwrap();
        let parsed = load_effective_manifest(&wasm)
            .expect("read")
            .expect("sibling manifest");
        assert_eq!(parsed.version, "1.0.0");
        assert_eq!(parsed.capabilities(), &["send".to_string()]);

        // A malformed embedded section fails closed; the valid sibling is not
        // used as a fallback.
        let malformed = embedded_module("{");
        std::fs::write(&wasm, malformed).unwrap();
        let error = load_effective_manifest(&wasm).expect_err("malformed embedded manifest");
        assert!(error.contains("not a valid manifest"), "{error}");

        // With neither declaration the caller falls back to the legacy sidecar.
        std::fs::remove_file(&sibling).unwrap();
        std::fs::write(&wasm, wasm_module(&[])).unwrap();
        assert!(load_effective_manifest(&wasm).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn embedded_manifest_entry_is_not_matched_to_the_installed_file_name() {
        let dir = test_dir("entry");
        let wasm = dir.join("demo.wasm");
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_manifest_json("demo", "1.0.0", &["send"])).unwrap();
        value["entry"] = serde_json::json!("release-plugin.wasm");
        let bytes = embedded_module(&value.to_string());
        std::fs::write(&wasm, bytes).unwrap();
        let parsed = load_effective_manifest(&wasm)
            .expect("read")
            .expect("embedded manifest");
        assert_eq!(parsed.entry.as_deref(), Some("release-plugin.wasm"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
