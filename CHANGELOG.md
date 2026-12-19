# Changelog

近期版本摘要如下；更早版本见 GitHub Releases 与对应 tag。

## 1.0.115

### Fixed

- `install.sh` no longer quotes `WorkingDirectory` / `ReadWritePaths` in the
  generated systemd unit, fixing `bad unit file setting` on startup.

### CI

- Installer end-to-end workflow downloads the published release assets and
  covers both system and `--user` installs; it defaults to the latest release.

## 1.0.114

### Fixed

- Installer verification is checksum-only against `SHA256SUMS`; signature and
  provenance requirements that release assets do not carry were removed.
- `pmp-admin` reads `/etc/phira-mp-plus` by default and `restore` refuses to
  run against a live service unless explicitly forced.
- Grace-period abort is bound to the original round, heartbeat readiness can
  recover after a transient failure, and a slow plugin times out without
  blocking the other plugins.
- `auto_update`, benchmark, capacity notes, `CHANGELOG` and SDK documentation
  are aligned with the actual behavior.

## 1.0.113

### Added

- `install.sh` now auto-installs missing runtime dependencies and a local
  PostgreSQL, creates the `pmp` role/database, and stores the generated URL
  in `database_url` (0600).
- `install.sh --user` installs to `~/.local` without root, writes PATH for the
  current shell (disable with `--no-modify-path`), and skips systemd/PostgreSQL
  provisioning; pass `--db-url`/`--db-url-file`.
- `PMP_BASE_URL` overrides the release download base; downloads show progress
  on a TTY and use `TMPDIR`; x86_64 CPU feature hints are printed.
- `Bump Version` can dispatch the Release workflow directly (`actions: write`).

- Release pipeline: `Bump Version` accepts optional multi-line release notes,
  writes them into the annotated tag, and `Release` uses them as the GitHub
  release description (falling back to the commit log since the previous tag).
  Release tags must point at a commit that is an ancestor of `origin/main`.
- Release quality gate now also runs `cargo fmt --check` and
  `scripts/check-docs.py`.
- Docker Compose requires `POSTGRES_PASSWORD` from `.env` (see
  `.env.example`); no default password is shipped.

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
- Default welcome copy no longer advertises third-party sites.
- Plugin documentation no longer advertises `max_concurrent_calls`: plugin
  calls are serialized per instance and the setting was never parsed.
- Privacy policy retention wording now matches DEC-08 (core data kept,
  events/telemetry default to 30 days via `table_retention`).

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

## 1.0.112

### Added

- Release runs refresh a README benchmark block from a CI sandbox run, kept as
  a version-to-version trend (virtual sessions/rooms, explicitly not a
  capacity promise).
- `pmp-admin` restore performs a real `pg_restore` plus file restore, with
  `--dry-run`, `--yes` and `--overwrite`; backup covers PostgreSQL, config,
  WAL/DLQ, extensions and plugins.

### Changed

- Graceful shutdown uses a 20s internal budget and returns a non-zero exit code
  when any stage fails.
- Config reload is one implementation shared by CLI and OpenUDS
  (`server.config_reload`).
- Retention follows DEC-08: core data kept, events/telemetry 30 days by
  default.
- Dependencies converge and wasmtime moves to 36.0.24.

### Fixed

- Authentication, reconnect, room-state and persistence fixes from the audit
  batch: ghost online sessions, stale-round commands, JSONB round batches,
  fail-closed WAL markers and backup/query error propagation.
- Timed-out plugin calls are cancelled and cannot write state afterwards; room
  field keys are normalized.

## 1.0.57

Baseline release documented in `docs/`.
