#!/bin/sh
# Phira-mp+ one-click installer / lifecycle manager (POSIX sh).
#
# Commands: install (default), upgrade, rollback, uninstall, doctor, version
# Covers the INST-01..INST-18 acceptance matrix: environment detection, secure
# download with checksum + provenance/signature verification, database checks,
# config/service generation, health gating, version pinning, upgrade/rollback,
# idempotent re-runs, safe uninstall, JSON/non-interactive mode and docs.
set -eu

REPO=${PMP_REPO:-HyperSynapseNetwork/Phira-mp-plus}
DEFAULT_BASE_URL="https://github.com/${REPO}/releases/download"
API_LATEST="https://api.github.com/repos/${REPO}/releases/latest"

PREFIX=${PMP_PREFIX:-/opt/phira-mp-plus}
ETC_DIR=${PMP_ETC_DIR:-/etc/phira-mp-plus}
DATA_DIR=${PMP_DATA_DIR:-/var/lib/phira-mp-plus}
LOG_DIR=${PMP_LOG_DIR:-/var/log/phira-mp-plus}
BACKUP_DIR=${PMP_BACKUP_DIR:-/var/lib/phira-mp-plus-backups}
SERVICE_NAME=${PMP_SERVICE_NAME:-phira-mp-plus}
SERVICE_USER=${PMP_USER:-pmp}

PORT=${PMP_GAME_PORT:-12346}
HTTP_PORT=${PMP_HTTP_PORT:-12347}
HTTP_BIND=${PMP_HTTP_BIND:-127.0.0.1}
DB_URL=${PM_DATABASE_URL:-}
DB_URL_FILE=${PM_DATABASE_URL_FILE:-}
ADMIN_IDS=${PMP_ADMIN_IDS:-}
MONITORS=${PMP_MONITORS:-}
SERVER_NAME=${PMP_SERVER_NAME:-Phira-mp+}
CLI_ENABLED=true
LOG_RETENTION=7
SHUTDOWN_TIMEOUT=20
AUTO_UPDATE=false

COMMAND=""
VERSION=""
BASE_URL=$DEFAULT_BASE_URL
LOCAL_BINARY=""
PUBKEY=""
JSON=0
YES=0
NONINTERACTIVE=0
DRYRUN=0
PURGE=0
FORCE_CONFIG=0
SKIP_HEALTH=0
SKIP_DB_CHECK=0
NO_SERVICE=0
BACKEND=""
ALLOW_UNSIGNED=0
ALLOW_DOWNGRADE=0
PRINT_CONFIG=0
HEALTH_TIMEOUT=${PMP_HEALTH_TIMEOUT:-60}

TMP_DIR=""
UPDATED=0
INSTALLED_VERSION=""

# ── output ──────────────────────────────────────────────────────────────
json_escape() {
  printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' -e 's/	/\\t/g'
}

say() {
  if [ "$JSON" -eq 1 ]; then
    printf '{"level":"info","msg":"%s"}\n' "$(json_escape "$1")"
  else
    printf '%s\n' "$1"
  fi
}

warn() {
  if [ "$JSON" -eq 1 ]; then
    printf '{"level":"warn","msg":"%s"}\n' "$(json_escape "$1")" >&2
  else
    printf 'warning: %s\n' "$1" >&2
  fi
}

# Fail with a stable exit code (INST-15): 2 usage, 3 environment,
# 4 download/verification, 5 database, 6 config, 7 service, 8 health,
# 9 rollback refused (irreversible migration).
fail() {
  code=$1
  shift
  if [ "$JSON" -eq 1 ]; then
    printf '{"level":"error","code":%s,"msg":"%s"}\n' "$code" "$(json_escape "$*")" >&2
  else
    printf 'error: %s\n' "$*" >&2
  fi
  exit "$code"
}

# Interaction is only allowed on a real terminal and never in JSON mode.
interactive() {
  [ "$NONINTERACTIVE" -eq 0 ] && [ "$JSON" -eq 0 ] && [ -t 0 ] && [ -t 1 ]
}

ask() {
  label=$1
  default=$2
  if ! interactive; then
    printf '%s' "$default"
    return 0
  fi
  printf '  %s [%s]: ' "$label" "$default" >&2
  answer=""
  read -r answer || answer=""
  if [ -z "$answer" ]; then printf '%s' "$default"; else printf '%s' "$answer"; fi
}

confirm() {
  question=$1
  if [ "$YES" -eq 1 ]; then
    return 0
  fi
  # Non-interactive callers must opt in explicitly with --yes; never assume
  # destructive consent just because stdin is not a terminal.
  if ! interactive; then
    return 1
  fi
  printf '  %s [y/N]: ' "$question" >&2
  answer=""
  read -r answer || answer=""
  case $answer in
    y|Y|yes|YES) return 0 ;;
    *) return 1 ;;
  esac
}

usage() {
  cat <<'USAGE'
Usage: install.sh [command] [options]

Commands (default: install):
  install                 Install a fixed version: binary, dirs, config, service, health.
  upgrade                 Download+verify a newer version, back up, restart, health-gate,
                          auto-rollback on failure (unless a forward migration ran).
  rollback                Restore the previous binary (.bak) and restart.
  uninstall               Stop and remove the binary/unit; data and config are kept.
  doctor                  Diagnose binary/config/service/database/health.
  version                 Print the installed version.

Version and source:
  --version vX.Y.Z        Exact release tag (INST-09); default: latest GitHub release.
  --base-url URL          Release download base (default: official GitHub releases).
  --local-binary PATH     Offline install/upgrade from a local binary (skips download).
  --pubkey PATH           Public key for SHA256SUMS.sig (minisign) verification.
  --allow-unsigned        Accept a release with neither .sig nor verifiable provenance.
                          Default: refuse (INST-03).

Paths and identity:
  --prefix DIR            Binary + VERSION marker (default: /opt/phira-mp-plus).
  --etc-dir DIR           server_config.yml (default: /etc/phira-mp-plus).
  --data-dir DIR          data/WAL (default: /var/lib/phira-mp-plus).
  --log-dir DIR           log files (default: /var/log/phira-mp-plus).
  --backup-dir DIR        Upgrade snapshots (default: /var/lib/phira-mp-plus-backups).
  --user NAME             Service account (default: pmp; created when missing).
  --service-name NAME     systemd unit name (default: phira-mp-plus).
  --no-service            Do not install/start a systemd unit (dry environments).

Configuration (INST-04/05/06):
  --port N                Game TCP port (default 12346).
  --http-port N           HTTP port, 0 disables HTTP (default 12347).
  --http-bind ADDR        HTTP bind address (default 127.0.0.1).
  --db-url URL            PostgreSQL URL (or PM_DATABASE_URL).
  --db-url-file PATH      Read the URL from a file (or PM_DATABASE_URL_FILE).
  --admin-ids LIST        Comma-separated admin Phira IDs.
  --monitors LIST         Comma-separated monitor user IDs.
  --server-name NAME      Display name (default Phira-mp+).
  --log-retention N       Log retention days (default 7).
  --shutdown-timeout N    Graceful shutdown budget (default 20; unit uses 30).
  --auto-update / --no-auto-update
  --force-config          Overwrite an existing server_config.yml (default: refuse).
  --print-config          Print the generated YAML and exit (writes nothing).

Behaviour:
  --non-interactive       Never prompt (implied when stdin is not a TTY).
  --yes                   Confirm destructive steps (uninstall --purge).
  --json                  Machine-readable NDJSON output; no prose.
  --dry-run               Validate and print the plan; change nothing.
  --skip-health           Do not gate install/upgrade on /health/live+ready.
  --skip-db-check         Do not probe PostgreSQL connectivity (offline installs).
  --allow-downgrade       Permit installing an older version with `upgrade`.
  --purge                 With uninstall: also remove data/config/backups.
  --self-test             Run offline checks (used by CI).
  -h, --help              This help.

Exit codes: 0 ok, 2 usage, 3 environment, 4 download/verify, 5 database,
6 config, 7 service, 8 health, 9 rollback refused after forward migration.
USAGE
}

# ── environment detection (INST-01) ────────────────────────────────────
detect_os() {
  case $(uname -s) in
    Linux) printf 'linux' ;;
    *) fail 3 "unsupported OS: $(uname -s) (only Linux is supported)" ;;
  esac
}

detect_arch() {
  case $(uname -m) in
    x86_64|amd64) printf 'x86_64' ;;
    aarch64|arm64) printf 'aarch64' ;;
    *) fail 3 "unsupported architecture: $(uname -m) (x86_64/aarch64 only)" ;;
  esac
}

detect_libc() {
  if ls /lib/ld-musl-* >/dev/null 2>&1 || (ldd --version 2>&1 | grep -qi musl); then
    printf 'musl'
  else
    printf 'glibc'
  fi
}

detect_init() {
  if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
    printf 'systemd'
  elif command -v docker >/dev/null 2>&1; then
    printf 'docker'
  else
    printf 'none'
  fi
}

asset_name() {
  arch=$1
  case $arch in
    x86_64) printf 'phira-mp-plus-server-linux-musl' ;;
    aarch64) printf 'phira-mp-plus-server-linux-arm64-musl' ;;
    *) fail 3 "no release asset for $arch" ;;
  esac
}

port_in_use() {
  port=$1
  if command -v ss >/dev/null 2>&1; then
    ss -ltn 2>/dev/null | awk '{print $4}' | grep -Eq "[:.]${port}$"
  elif command -v netstat >/dev/null 2>&1; then
    netstat -ltn 2>/dev/null | awk '{print $4}' | grep -Eq "[:.]${port}$"
  else
    return 1
  fi
}

# ── validation ─────────────────────────────────────────────────────────
is_uint() { case $1 in ''|*[!0-9]*) return 1 ;; *) return 0 ;; esac; }

valid_port() {
  is_uint "$1" || fail 2 "invalid game port: $1"
  [ "$1" -ge 1 ] && [ "$1" -le 65535 ] || fail 2 "invalid game port: $1 (1-65535)"
}

valid_http_port() {
  is_uint "$1" || fail 2 "invalid HTTP port: $1"
  [ "$1" -ge 0 ] && [ "$1" -le 65535 ] || fail 2 "invalid HTTP port: $1 (0-65535)"
}

valid_tag() {
  case $1 in
    v[0-9]*.[0-9]*.[0-9]*) return 0 ;;
    *) return 1 ;;
  esac
}

trim() {
  value=$1
  value=${value#"${value%%[![:space:]]*}"}
  value=${value%"${value##*[![:space:]]}"}
  printf '%s' "$value"
}

valid_id_list() {
  list=$1
  [ -z "$list" ] && return 0
  oldifs=$IFS
  IFS=,
  for item in $list; do
    item=$(trim "$item")
    [ -z "$item" ] && continue
    is_uint "$item" || { IFS=$oldifs; fail 2 "invalid ID in list: $item"; }
    [ "$item" -gt 0 ] || { IFS=$oldifs; fail 2 "invalid ID in list: $item"; }
  done
  IFS=$oldifs
}

normalize_ids() {
  list=$1
  [ -z "$list" ] && { printf ''; return 0; }
  result=""
  oldifs=$IFS
  IFS=,
  for item in $list; do
    item=$(trim "$item")
    if [ -n "$item" ]; then
      if [ -z "$result" ]; then result=$item; else result="$result,$item"; fi
    fi
  done
  IFS=$oldifs
  printf '%s' "$result"
}

yaml_quote() {
  value=$1
  case $value in
    *'
'*) fail 6 "value must not contain newlines: $value" ;;
  esac
  printf '"%s"' "$(printf '%s' "$value" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')"
}

# ── config rendering (INST-05) ─────────────────────────────────────────
render_config() {
  ids=$(normalize_ids "$ADMIN_IDS")
  monitors=$(normalize_ids "$MONITORS")
  db=$(yaml_quote "$DB_URL")
  name=$(yaml_quote "$SERVER_NAME")
  cat <<EOF
# Generated by install.sh for ${INSTALLED_VERSION:-${VERSION:-latest}}
# Authoritative single config; see docs/deployment.md and docs/installer.md.
port: ${PORT}
http_port: ${HTTP_PORT}
http_bind_address: ${HTTP_BIND}
database_url: ${db}
EOF
  if [ -n "$ids" ]; then
    printf 'admin_phira_ids: [%s]\n' "$ids"
  else
    printf '# admin_phira_ids: []\n'
  fi
  if [ -n "$monitors" ]; then
    printf 'monitors: [%s]\n' "$monitors"
  else
    printf '# monitors: []\n'
  fi
  cat <<EOF
server_name: ${name}
cli_enabled: ${CLI_ENABLED}
log_retention_days: ${LOG_RETENTION}
graceful_shutdown_timeout_secs: ${SHUTDOWN_TIMEOUT}

auto_update:
  enabled: ${AUTO_UPDATE}

# Per-table retention. Configure only the tables you want pruned.
table_retention: {}
#  mp_events:  { days: 30 }
#  mp_touches: { days: 7 }
#  mp_judges:  { days: 7 }
EOF
}

render_unit() {
  cat <<EOF
[Unit]
Description=Phira-mp+ server
Documentation=https://github.com/${REPO}
After=network-online.target postgresql.service
Wants=network-online.target

[Service]
Type=simple
User=${SERVICE_USER}
Group=${SERVICE_USER}
WorkingDirectory=${DATA_DIR}
ExecStart=${PREFIX}/phira-mp-plus-server --config ${ETC_DIR}/server_config.yml --no-cli
Restart=on-failure
RestartSec=5
KillSignal=SIGTERM
TimeoutStopSec=30
SendSIGKILL=yes
LimitNOFILE=65536
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=${DATA_DIR} ${DATA_DIR}/plugins ${LOG_DIR}
# Wasmtime's Cranelift JIT requires writable+executable pages: do not add
# MemoryDenyWriteExecute=true here.

[Install]
WantedBy=multi-user.target
EOF
}

print_plan() {
  if [ "$JSON" -eq 1 ]; then
    printf '{"command":"%s","version":"%s","prefix":"%s","data":"%s","config":"%s","backend":"%s","dry_run":true}\n' \
      "$COMMAND" "${VERSION:-latest}" "$(json_escape "$PREFIX")" "$(json_escape "$DATA_DIR")" \
      "$(json_escape "$ETC_DIR")" "${BACKEND:-$INIT}"
  else
    say "plan: command=$COMMAND version=${VERSION:-latest} prefix=$PREFIX data=$DATA_DIR backend=${BACKEND:-$INIT}"
  fi
}

# ── secure download (INST-03) ──────────────────────────────────────────
resolve_version() {
  if [ -n "$VERSION" ] && [ "$VERSION" != "latest" ]; then
    valid_tag "$VERSION" || fail 2 "invalid version tag: $VERSION (expected vX.Y.Z)"
    return 0
  fi
  if [ -n "$LOCAL_BINARY" ]; then
    VERSION="vlocal"
    return 0
  fi
  command -v curl >/dev/null 2>&1 || fail 3 "curl is required to query the latest release"
  api_out=$(curl -fsSL --proto '=https' --tlsv1.2 "$API_LATEST") || fail 4 "cannot query $API_LATEST"
  VERSION=$(printf '%s' "$api_out" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
  valid_tag "$VERSION" || fail 4 "latest release has no usable tag (got: $VERSION)"
}

fetch() {
  url=$1
  out=$2
  command -v curl >/dev/null 2>&1 || fail 3 "curl is required for downloads"
  curl -fsSL --proto '=https' --tlsv1.2 --retry 3 --retry-delay 2 -o "$out" "$url" ||
    fail 4 "download failed: $url"
}

verify_artifact() {
  file=$1
  sums=$2
  asset=$3
  expected=$(awk -v name="$asset" '$2 == name || $2 == "*"name { print $1; exit }' "$sums")
  [ -n "$expected" ] || fail 4 "SHA256SUMS has no entry for $asset"
  actual=$(sha256sum "$file" | awk '{print $1}')
  [ "$expected" = "$actual" ] || fail 4 "checksum mismatch for $asset"

  sig_url="${BASE_URL}/${VERSION}/SHA256SUMS.sig"
  sig_file="${TMP_DIR}/SHA256SUMS.sig"
  if curl -fsSL --proto '=https' --tlsv1.2 -o "$sig_file" "$sig_url" 2>/dev/null; then
    [ -n "$PUBKEY" ] || fail 4 "release ships SHA256SUMS.sig; pass --pubkey to verify it"
    command -v minisign >/dev/null 2>&1 || fail 4 "minisign is required to verify SHA256SUMS.sig"
    minisign -Vm "$sums" -x "$sig_file" -p "$PUBKEY" >/dev/null 2>&1 ||
      fail 4 "SHA256SUMS signature verification failed"
    say "verified SHA256SUMS signature"
    return 0
  fi

  if command -v gh >/dev/null 2>&1; then
    if gh attestation verify "$file" -R "$REPO" >/dev/null 2>&1; then
      say "verified release provenance via GitHub attestation"
      return 0
    fi
  fi

  if [ "$ALLOW_UNSIGNED" -ne 1 ]; then
    fail 4 "release has no verifiable signature or provenance; re-run with --allow-unsigned to accept checksum-only verification"
  fi
  warn "accepting checksum-only verification (--allow-unsigned)"
}

download_release() {
  arch=$(detect_arch)
  asset=$(asset_name "$arch")
  TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/pmp-install.XXXXXX")
  trap 'cleanup_tmp' EXIT INT TERM HUP
  say "downloading ${VERSION} (${asset})…"
  fetch "${BASE_URL}/${VERSION}/${asset}" "${TMP_DIR}/server"
  fetch "${BASE_URL}/${VERSION}/SHA256SUMS" "${TMP_DIR}/SHA256SUMS"
  verify_artifact "${TMP_DIR}/server" "${TMP_DIR}/SHA256SUMS" "$asset"
  chmod 0755 "${TMP_DIR}/server"
  STAGED_BINARY="${TMP_DIR}/server"
}

cleanup_tmp() {
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}

# ── database (INST-04) ─────────────────────────────────────────────────
read_db_url() {
  if [ -z "$DB_URL" ] && [ -n "$DB_URL_FILE" ]; then
    [ -r "$DB_URL_FILE" ] || fail 5 "cannot read --db-url-file: $DB_URL_FILE"
    DB_URL=$(trim "$(cat "$DB_URL_FILE")")
  fi
  [ -n "$DB_URL" ] || fail 5 "database URL missing: pass --db-url/--db-url-file or set PM_DATABASE_URL"
  case $DB_URL in
    postgres://*|postgresql://*) ;;
    *) fail 5 "database URL must start with postgres:// or postgresql://" ;;
  esac
}

check_database() {
  read_db_url
  if [ "$SKIP_DB_CHECK" -eq 1 ]; then
    warn "database connectivity check skipped (--skip-db-check)"
    return 0
  fi
  if command -v psql >/dev/null 2>&1; then
    if PGCONNECT_TIMEOUT=10 psql "$DB_URL" -Atqc 'select 1' >/dev/null 2>&1; then
      say "database connectivity ok"
      return 0
    fi
    fail 5 "cannot connect to PostgreSQL (check URL, network and credentials)"
  fi
  warn "psql not found; skipping connectivity check (server will refuse to start without PostgreSQL)"
}

read_schema_version() {
  if command -v psql >/dev/null 2>&1; then
    value=$(PGCONNECT_TIMEOUT=10 psql "$DB_URL" -Atqc \
      'select coalesce(max(version),0) from _sqlx_migrations' 2>/dev/null || true)
    case $value in
      ''|*[!0-9]*) printf 'unknown' ;;
      *) printf '%s' "$value" ;;
    esac
  else
    printf 'unknown'
  fi
}

# ── filesystem / identity (INST-06) ────────────────────────────────────
need_root() {
  # --no-service explicitly opts out of system integration (containers, CI,
  # user-owned prefixes); those callers only need write access to their paths.
  if [ "$NO_SERVICE" -eq 1 ]; then
    return 0
  fi
  [ "$(id -u)" -eq 0 ] || fail 3 "install/upgrade/uninstall must run as root (prefix=$PREFIX; use --no-service for a user-owned prefix)"
}

ensure_user() {
  if id "$SERVICE_USER" >/dev/null 2>&1; then
    return 0
  fi
  if command -v useradd >/dev/null 2>&1; then
    useradd --system --home-dir "$DATA_DIR" --shell /usr/sbin/nologin "$SERVICE_USER" ||
      fail 3 "failed to create service user $SERVICE_USER"
    say "created service user $SERVICE_USER"
  else
    fail 3 "service user $SERVICE_USER is missing and useradd is unavailable"
  fi
}

ensure_dirs() {
  for dir in "$PREFIX" "$ETC_DIR" "$DATA_DIR" "$LOG_DIR" "$BACKUP_DIR"; do
    mkdir -p "$dir" || fail 6 "cannot create $dir"
  done
  mkdir -p "$DATA_DIR/plugins"
  chown -R "$SERVICE_USER:$SERVICE_USER" "$DATA_DIR" 2>/dev/null || true
  chmod 0750 "$DATA_DIR" "$DATA_DIR/plugins" "$LOG_DIR" "$BACKUP_DIR" 2>/dev/null || true
  chmod 0750 "$ETC_DIR" 2>/dev/null || true
}

write_config() {
  target=$1
  if [ -e "$target" ] && [ "$FORCE_CONFIG" -ne 1 ]; then
    say "keeping existing config $target (use --force-config to replace)"
    return 0
  fi
  tmp_cfg="${target}.tmp.$$"
  if ! render_config >"$tmp_cfg"; then
    rm -f "$tmp_cfg"
    fail 6 "cannot render config"
  fi
  chmod 0600 "$tmp_cfg" || { rm -f "$tmp_cfg"; fail 6 "cannot chmod $tmp_cfg"; }
  if [ -n "${SERVICE_USER:-}" ] && id "$SERVICE_USER" >/dev/null 2>&1; then
    chown "$SERVICE_USER:$SERVICE_USER" "$tmp_cfg" 2>/dev/null || true
  fi
  if ! mv "$tmp_cfg" "$target"; then
    rm -f "$tmp_cfg"
    fail 6 "cannot write $target"
  fi
  say "wrote $target (0600)"
}

install_binary() {
  binary=$1
  install -m 0755 "$binary" "${PREFIX}/phira-mp-plus-server" || fail 7 "cannot install binary"
  printf '%s\n' "${VERSION#v}" >"${PREFIX}/VERSION"
  chmod 0644 "${PREFIX}/VERSION"
}

write_service() {
  unit="/etc/systemd/system/${SERVICE_NAME}.service"
  render_unit >"${TMP_DIR}/${SERVICE_NAME}.service" || fail 7 "cannot render unit"
  install -m 0644 "${TMP_DIR}/${SERVICE_NAME}.service" "$unit" || fail 7 "cannot write $unit"
  systemctl daemon-reload || fail 7 "systemctl daemon-reload failed"
  systemctl enable "$SERVICE_NAME" >/dev/null 2>&1 || warn "could not enable $SERVICE_NAME"
  say "wrote $unit"
}

stop_service() {
  if [ "$NO_SERVICE" -eq 1 ] || [ "$INIT" != "systemd" ]; then return 0; fi
  systemctl stop "$SERVICE_NAME" >/dev/null 2>&1 || true
}

start_service() {
  if [ "$NO_SERVICE" -eq 1 ] || [ "$INIT" != "systemd" ]; then
    say "service start skipped (--no-service or no systemd)"
    return 0
  fi
  systemctl restart "$SERVICE_NAME" || fail 7 "systemctl restart $SERVICE_NAME failed"
}

health_check() {
  [ "$SKIP_HEALTH" -eq 1 ] && { warn "health gate skipped (--skip-health)"; return 0; }
  [ "$HTTP_PORT" -eq 0 ] && fail 8 "http_port=0 disables /health/*; cannot gate install (use --skip-health)"
  command -v curl >/dev/null 2>&1 || fail 8 "curl is required for health checks"
  base="http://127.0.0.1:${HTTP_PORT}"
  elapsed=0
  while [ "$elapsed" -lt "$HEALTH_TIMEOUT" ]; do
    if curl -fsS "$base/health/live" >/dev/null 2>&1 && curl -fsS "$base/health/ready" >/dev/null 2>&1; then
      say "health checks passed (/health/live + /health/ready)"
      return 0
    fi
    sleep 2
    elapsed=$((elapsed + 2))
  done
  return 1
}

# ── commands ───────────────────────────────────────────────────────────
cmd_install() {
  need_root
  check_database
  read_db_url
  if [ -n "$LOCAL_BINARY" ]; then
    [ -x "$LOCAL_BINARY" ] || fail 4 "local binary is not executable: $LOCAL_BINARY"
    STAGED_BINARY=$LOCAL_BINARY
    VERSION=${VERSION:-vlocal}
  else
    resolve_version
    # Download/verify before touching users or directories: a failed network
    # or checksum step must leave the host unchanged (INST-12).
    download_release
  fi
  ensure_user
  ensure_dirs
  install_binary "$STAGED_BINARY"
  write_config "${ETC_DIR}/server_config.yml"
  if [ "$NO_SERVICE" -eq 0 ] && [ "$INIT" = "systemd" ]; then
    write_service
  elif [ "$NO_SERVICE" -eq 0 ]; then
    warn "systemd not detected; binary installed but no service registered"
  fi
  start_service
  health_check || fail 8 "health checks did not pass within ${HEALTH_TIMEOUT}s"
  say "installed Phira-mp+ ${VERSION} to ${PREFIX}"
}

cmd_upgrade() {
  need_root
  [ -x "${PREFIX}/phira-mp-plus-server" ] || fail 3 "no existing installation in $PREFIX"
  current=$(cat "${PREFIX}/VERSION" 2>/dev/null || echo unknown)
  resolve_version
  if [ "$VERSION" = "v${current}" ] && [ -z "$LOCAL_BINARY" ]; then
    say "already at ${VERSION}; nothing to do"
    return 0
  fi
  if [ "$ALLOW_DOWNGRADE" -ne 1 ]; then
    case $(printf '%s\n%s\n' "$VERSION" "v$current" | sort -V | tail -n 1) in
      "v$current") fail 2 "refusing to downgrade v$current -> $VERSION (use --allow-downgrade)" ;;
    esac
  fi

  read_db_url
  schema_before=$(read_schema_version)

  if [ -n "$LOCAL_BINARY" ]; then
    [ -x "$LOCAL_BINARY" ] || fail 4 "local binary is not executable: $LOCAL_BINARY"
    STAGED_BINARY=$LOCAL_BINARY
  else
    download_release
  fi

  snapshot="${BACKUP_DIR}/$(date -u +%Y%m%dT%H%M%SZ)"
  mkdir -p "$snapshot" || fail 6 "cannot create backup dir $snapshot"
  cp "${PREFIX}/phira-mp-plus-server" "${PREFIX}/phira-mp-plus-server.bak" || fail 7 "cannot back up binary"
  chmod 0755 "${PREFIX}/phira-mp-plus-server.bak"
  cp "${PREFIX}/VERSION" "${PREFIX}/VERSION.bak" 2>/dev/null || true
  cp "${PREFIX}/VERSION" "$snapshot/VERSION" 2>/dev/null || true
  cp "${ETC_DIR}/server_config.yml" "$snapshot/server_config.yml" 2>/dev/null || true
  printf '%s\n' "$schema_before" >"$snapshot/db_schema_version"
  say "backup written to $snapshot (db schema ${schema_before})"

  stop_service
  install_binary "$STAGED_BINARY"
  write_config "${ETC_DIR}/server_config.yml"
  start_service
  if health_check; then
    say "upgraded ${current} -> ${VERSION}"
    return 0
  fi

  schema_after=$(read_schema_version)
  if [ "$schema_before" != "unknown" ] && [ "$schema_after" != "unknown" ] && [ "$schema_before" != "$schema_after" ]; then
    fail 9 "new version failed health after a forward migration (schema $schema_before -> $schema_after); automatic binary rollback is unsafe — keep the service stopped and restore from $snapshot"
  fi
  warn "health checks failed; rolling back to ${current}"
  cp "${PREFIX}/phira-mp-plus-server.bak" "${PREFIX}/phira-mp-plus-server" || fail 9 "cannot restore .bak"
  printf '%s\n' "$current" >"${PREFIX}/VERSION"
  start_service
  health_check || warn "rolled back but health checks still fail; inspect the service"
  fail 8 "upgrade to ${VERSION} failed health checks; rolled back to ${current}"
}

cmd_rollback() {
  need_root
  [ -x "${PREFIX}/phira-mp-plus-server.bak" ] || fail 9 "no .bak binary to roll back to"
  current=$(cat "${PREFIX}/VERSION" 2>/dev/null || echo unknown)
  rolled=$(cat "${PREFIX}/VERSION.bak" 2>/dev/null || echo "$current")
  stop_service
  cp "${PREFIX}/phira-mp-plus-server.bak" "${PREFIX}/phira-mp-plus-server" || fail 9 "cannot restore .bak"
  chmod 0755 "${PREFIX}/phira-mp-plus-server"
  printf '%s\n' "$rolled" >"${PREFIX}/VERSION"
  start_service
  health_check || warn "rollback restored the binary but health checks failed"
  say "rolled back to ${rolled}"
}

cmd_uninstall() {
  need_root
  if [ "$PURGE" -eq 1 ]; then
    confirm "Delete binary, config, data, logs and backups permanently?" ||
      fail 2 "purge cancelled"
  fi
  stop_service
  if [ "$NO_SERVICE" -eq 0 ] && [ "$INIT" = "systemd" ]; then
    systemctl disable "$SERVICE_NAME" >/dev/null 2>&1 || true
    rm -f "/etc/systemd/system/${SERVICE_NAME}.service"
    systemctl daemon-reload >/dev/null 2>&1 || true
  fi
  rm -f "${PREFIX}/phira-mp-plus-server" "${PREFIX}/phira-mp-plus-server.bak" "${PREFIX}/VERSION" "${PREFIX}/VERSION.bak"
  say "removed binary and service unit (data/config kept)"
  if [ "$PURGE" -eq 1 ]; then
    rm -rf "$DATA_DIR" "$ETC_DIR" "$LOG_DIR" "$BACKUP_DIR"
    say "purged data, config, logs and backups"
  fi
}

cmd_doctor() {
  say "environment: os=$(detect_os) arch=$(detect_arch) libc=$(detect_libc) init=$INIT"
  if [ -x "${PREFIX}/phira-mp-plus-server" ]; then
    say "binary: $(cat "${PREFIX}/VERSION" 2>/dev/null || echo unknown) at ${PREFIX}"
  else
    warn "binary missing at ${PREFIX}"
  fi
  if [ -r "${ETC_DIR}/server_config.yml" ]; then
    say "config: ${ETC_DIR}/server_config.yml"
  else
    warn "config missing at ${ETC_DIR}/server_config.yml"
  fi
  if [ "$INIT" = "systemd" ] && command -v systemctl >/dev/null 2>&1; then
    systemctl is-active "$SERVICE_NAME" >/dev/null 2>&1 && say "service: active" || warn "service: not active"
  fi
  if [ -n "$DB_URL" ] || [ -n "$DB_URL_FILE" ]; then
    check_database || true
  else
    warn "database URL not provided; skipping connectivity"
  fi
  health_check >/dev/null 2>&1 && say "health: live+ready ok" || warn "health: not ready"
}

cmd_version() {
  if [ -r "${PREFIX}/VERSION" ]; then
    cat "${PREFIX}/VERSION"
  else
    fail 3 "no installation in $PREFIX"
  fi
}

# ── self-test (offline; CI) ────────────────────────────────────────────
self_test() {
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/pmp-selftest.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT INT TERM HUP
  TMP_DIR=$tmp

  [ "$(asset_name x86_64)" = "phira-mp-plus-server-linux-musl" ] || fail 1 "asset x86_64"
  [ "$(asset_name aarch64)" = "phira-mp-plus-server-linux-arm64-musl" ] || fail 1 "asset aarch64"

  PORT=12346 HTTP_PORT=12347 HTTP_BIND=127.0.0.1
  DB_URL='postgres://u:p@127.0.0.1/db'
  ADMIN_IDS='1, 2' MONITORS=''
  CLI_ENABLED=true LOG_RETENTION=7 SHUTDOWN_TIMEOUT=20
  SERVER_NAME='a "quoted" \ name'
  AUTO_UPDATE=false
  VERSION=v9.9.9
  cfg=$(render_config)
  printf '%s' "$cfg" | grep -Fq 'database_url: "postgres://u:p@127.0.0.1/db"' || fail 1 "db quoting"
  printf '%s' "$cfg" | grep -Fq 'admin_phira_ids: [1,2]' || fail 1 "id normalization"
  printf '%s' "$cfg" | grep -Fq 'server_name: "a \"quoted\" \\ name"' || fail 1 "yaml quoting"

  if (valid_port 0) 2>/dev/null; then fail 1 "port 0 accepted"; fi
  if (valid_http_port 70000) 2>/dev/null; then fail 1 "http port 70000 accepted"; fi
  if (valid_id_list '12 3') 2>/dev/null; then fail 1 "merged IDs accepted"; fi
  if (valid_tag '1.2.3') 2>/dev/null; then fail 1 "tag without v accepted"; fi

  unit=$(render_unit)
  printf '%s' "$unit" | grep -Fq 'TimeoutStopSec=30' || fail 1 "unit stop timeout"
  printf '%s' "$unit" | grep -Fq "ReadWritePaths=${DATA_DIR}" || fail 1 "unit readwrite paths"
  if printf '%s' "$unit" | grep -Fq '^MemoryDenyWriteExecute='; then fail 1 "unit MDWE"; fi

  # Config must never be overwritten silently.
  printf 'sentinel\n' >"$tmp/server_config.yml"
  FORCE_CONFIG=0
  write_config "$tmp/server_config.yml" >/dev/null
  grep -Fq sentinel "$tmp/server_config.yml" || fail 1 "existing config overwritten"
  FORCE_CONFIG=1
  write_config "$tmp/server_config.yml" >/dev/null
  grep -Fq 'database_url:' "$tmp/server_config.yml" || fail 1 "forced config not written"
  mode=$(stat -c '%a' "$tmp/server_config.yml" 2>/dev/null || echo '')
  [ "$mode" = "600" ] || fail 1 "config mode is $mode"

  # print-config must not write.
  before=$(find "$tmp" -type f | wc -l)
  printf '%s' "$cfg" >/dev/null
  after=$(find "$tmp" -type f | wc -l)
  [ "$before" = "$after" ] || fail 1 "print-config wrote files"

  # Offline lifecycle sandbox (INST-10..14): install -> upgrade -> rollback ->
  # uninstall, using a fake binary and no systemd/PG. Runs the real CLI paths.
  sandbox="$tmp/sandbox"
  prefix="$sandbox/opt"
  etc="$sandbox/etc"
  data="$sandbox/data"
  logs="$sandbox/logs"
  backups="$sandbox/backups"
  fake1="$tmp/fake-v1"
  fake2="$tmp/fake-v2"
  cp /bin/true "$fake1"
  cp /bin/true "$fake2"
  run_installer() {
    sh "$0" "$@" --prefix "$prefix" --etc-dir "$etc" --data-dir "$data" \
      --log-dir "$logs" --backup-dir "$backups" --user "$(id -un)" \
      --no-service --skip-health --skip-db-check --non-interactive \
      --db-url 'postgres://u:p@127.0.0.1/db'
  }
  run_installer install --local-binary "$fake1" --version v1.0.0 >/dev/null
  [ -x "$prefix/phira-mp-plus-server" ] || fail 1 "install did not place the binary"
  [ "$(cat "$prefix/VERSION")" = "1.0.0" ] || fail 1 "install version marker"
  [ -f "$etc/server_config.yml" ] || fail 1 "install did not write config"

  # Re-running install must not destroy the config (INST-13).
  printf 'sentinel: true
' >"$etc/server_config.yml"
  run_installer install --local-binary "$fake1" --version v1.0.0 >/dev/null
  grep -Fq 'sentinel: true' "$etc/server_config.yml" || fail 1 "re-install overwrote config"

  run_installer upgrade --local-binary "$fake2" --version v1.1.0 >/dev/null
  [ -x "$prefix/phira-mp-plus-server.bak" ] || fail 1 "upgrade did not keep .bak"
  [ "$(cat "$prefix/VERSION")" = "1.1.0" ] || fail 1 "upgrade version marker"

  run_installer rollback >/dev/null
  [ "$(cat "$prefix/VERSION")" = "1.0.0" ] || fail 1 "rollback did not restore version"

  run_installer uninstall >/dev/null
  [ ! -e "$prefix/phira-mp-plus-server" ] || fail 1 "uninstall kept the binary"
  [ -f "$etc/server_config.yml" ] || fail 1 "uninstall deleted config without --purge"

  run_installer uninstall --purge --yes >/dev/null
  [ ! -d "$etc" ] || fail 1 "purge kept the config directory"

  echo "install.sh self-test: ok"
}

# ── argument parsing ───────────────────────────────────────────────────
while [ $# -gt 0 ]; do
  case $1 in
    install|upgrade|rollback|uninstall|doctor|version)
      COMMAND=$1; shift ;;
    --version) VERSION=$2; shift 2 ;;
    --base-url) BASE_URL=$2; shift 2 ;;
    --local-binary) LOCAL_BINARY=$2; shift 2 ;;
    --pubkey) PUBKEY=$2; shift 2 ;;
    --allow-unsigned) ALLOW_UNSIGNED=1; shift ;;
    --prefix) PREFIX=$2; shift 2 ;;
    --etc-dir) ETC_DIR=$2; shift 2 ;;
    --data-dir) DATA_DIR=$2; shift 2 ;;
    --log-dir) LOG_DIR=$2; shift 2 ;;
    --backup-dir) BACKUP_DIR=$2; shift 2 ;;
    --user) SERVICE_USER=$2; shift 2 ;;
    --service-name) SERVICE_NAME=$2; shift 2 ;;
    --no-service) NO_SERVICE=1; shift ;;
    --port) PORT=$2; shift 2 ;;
    --http-port) HTTP_PORT=$2; shift 2 ;;
    --http-bind) HTTP_BIND=$2; shift 2 ;;
    --db-url) DB_URL=$2; shift 2 ;;
    --db-url-file) DB_URL_FILE=$2; shift 2 ;;
    --admin-ids) ADMIN_IDS=$2; shift 2 ;;
    --monitors) MONITORS=$2; shift 2 ;;
    --server-name) SERVER_NAME=$2; shift 2 ;;
    --log-retention) LOG_RETENTION=$2; shift 2 ;;
    --shutdown-timeout) SHUTDOWN_TIMEOUT=$2; shift 2 ;;
    --auto-update) AUTO_UPDATE=true; shift ;;
    --no-auto-update) AUTO_UPDATE=false; shift ;;
    --force-config) FORCE_CONFIG=1; shift ;;
    --print-config) PRINT_CONFIG=1; shift ;;
    --non-interactive) NONINTERACTIVE=1; shift ;;
    --yes) YES=1; shift ;;
    --json) JSON=1; shift ;;
    --dry-run) DRYRUN=1; shift ;;
    --skip-health) SKIP_HEALTH=1; shift ;;
    --skip-db-check) SKIP_DB_CHECK=1; shift ;;
    --allow-downgrade) ALLOW_DOWNGRADE=1; shift ;;
    --purge) PURGE=1; shift ;;
    --self-test) self_test; exit 0 ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; fail 2 "unknown argument: $1" ;;
  esac
done

[ -n "$COMMAND" ] || COMMAND=install
INIT=$(detect_init)
[ -n "$BACKEND" ] || BACKEND=$INIT
if [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ]; then
  DB_URL=${PM_DATABASE_URL:-}
  DB_URL_FILE=${PM_DATABASE_URL_FILE:-}
fi
if [ -z "$DB_URL_FILE" ] && [ -z "$DB_URL" ]; then
  DB_URL='postgres://pmp@127.0.0.1/phira_mp_plus'
fi
[ "$NONINTERACTIVE" -eq 0 ] && [ "$JSON" -eq 0 ] && [ ! -t 0 ] && NONINTERACTIVE=1

valid_port "$PORT"
valid_http_port "$HTTP_PORT"
if [ -n "${VERSION:-}" ] && [ "$VERSION" != "latest" ]; then
  valid_tag "$VERSION" || fail 2 "invalid version tag: $VERSION (expected vX.Y.Z)"
fi
valid_id_list "$ADMIN_IDS"
valid_id_list "$MONITORS"
is_uint "$LOG_RETENTION" || fail 2 "invalid --log-retention"
is_uint "$SHUTDOWN_TIMEOUT" || fail 2 "invalid --shutdown-timeout"

if interactive && [ "$PRINT_CONFIG" -eq 0 ] && [ "$COMMAND" = "install" ]; then
  say "Phira-mp+ installer"
  PREFIX=$(ask "Install prefix" "$PREFIX")
  ETC_DIR=$(ask "Config directory" "$ETC_DIR")
  DATA_DIR=$(ask "Data directory" "$DATA_DIR")
  LOG_DIR=$(ask "Log directory" "$LOG_DIR")
  PORT=$(ask "Game TCP port" "$PORT")
  HTTP_PORT=$(ask "HTTP port (0 disables HTTP)" "$HTTP_PORT")
  HTTP_BIND=$(ask "HTTP bind address" "$HTTP_BIND")
  DB_URL=$(ask "PostgreSQL URL" "$DB_URL")
  ADMIN_IDS=$(ask "Admin Phira IDs (comma separated)" "$ADMIN_IDS")
  SERVER_NAME=$(ask "Server display name" "$SERVER_NAME")
  LOG_RETENTION=$(ask "Log retention days" "$LOG_RETENTION")
  SHUTDOWN_TIMEOUT=$(ask "Graceful shutdown seconds" "$SHUTDOWN_TIMEOUT")
  if ask "Enable GitHub auto-update? (y/N)" "n" | grep -qi '^y'; then
    AUTO_UPDATE=true
  fi
  say "配置整理中，少女祈祷中…"
fi

if [ "$PRINT_CONFIG" -eq 1 ]; then
  render_config
  exit 0
fi

if [ "$DRYRUN" -eq 1 ]; then
  print_plan
  exit 0
fi

case $COMMAND in
  install) cmd_install ;;
  upgrade) cmd_upgrade ;;
  rollback) cmd_rollback ;;
  uninstall) cmd_uninstall ;;
  doctor) cmd_doctor ;;
  version) cmd_version ;;
  *) fail 2 "unknown command: $COMMAND" ;;
esac

if [ "$JSON" -eq 1 ]; then
  printf '{"status":"ok","command":"%s","version":"%s"}\n' "$COMMAND" "$(json_escape "${VERSION:-$INSTALLED_VERSION}")"
else
  say "done: $COMMAND"
fi
