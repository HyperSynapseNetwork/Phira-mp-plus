# Changelog

## Unreleased

## 1.0.82

### Security

- `redact_sensitive` is a single-pass scanner again; the previous loop could
  re-match its own replacement and grow until OOM. Redaction now runs on every
  log sink (file, stdout, TUI, OpenUDS history) and keeps JSON log lines
  parseable.
- Plugin TCP `connect` rejects loopback/private/link-local/metadata targets
  and connects to the validated address (no re-resolution) unless
  `allow_private_network` is set. Plugin HTTP pins the validated DNS answer.
- `sse.register_stream`/`http.register_route` always use the calling plugin's
  identity; unknown capability methods fail closed.
- Auto-update: HTTPS-only + TLS 1.2, GitHub-only redirects, 128 MiB cap,
  asset-name sanitisation, `Content-Range` validation, prerelease-aware
  version comparison, downgrade rejection and refusal to self-replace in
  containers/systemd/read-only deployments.
- Default `http_bind_address` is loopback; production rejects `0.0.0.0`
  without an explicit opt-in.

### Changed

- Graceful shutdown budget defaults to 20s; a second SIGINT force-exits.
- Auto-update finishes through the shared shutdown pipeline and exits with the
  restart code instead of spawning a replacement process.
- Sentry is initialised before the tracing subscriber and never sends PII by
  default; the repository no longer ships an upstream DSN.
- Default welcome copy no longer advertises third-party sites.

### Fixed

- Room state machine: admin start no longer wedges a room, monitor ready is a
  no-op, and unknown `no room` traffic is sampled at debug level.
- PostgreSQL/WAL: JSONB round-batches, retention batching, marker fail-closed,
  and user/IP/room bans are authoritative in PostgreSQL.
- CLI: benchmark durations reject overflow, `runtime status` no longer blocks
  the async worker, dead-letter replay is bounded, and admin IDs roll back on
  persistence failure.
- Benchmark reports label their sandbox evidence boundary in text, markdown
  and JSON.
- i18n falls back from `zh-Hant`/`zh-HK` to the traditional bundle and from
  `zh-Hans` to simplified instead of English.

## 1.0.57

Baseline release documented in `docs/`.
