#!/bin/sh
# Phira-mp+ one-click installer / lifecycle manager (POSIX sh).
#
# Commands: install (default), upgrade, rollback, uninstall, doctor, version
# Covers the installer acceptance matrix: environment detection, secure
# HTTPS download with SHA256SUMS verification, database checks,
# config/service generation, health gating, version pinning, upgrade/rollback,
# idempotent re-runs, safe uninstall, user-level (--user) install, JSON/
# non-interactive mode and docs.
set -eu

REPO=${PMP_REPO:-HyperSynapseNetwork/Phira-mp-plus}
DEFAULT_BASE_URL="https://github.com/${REPO}/releases/download"
API_LATEST="https://api.github.com/repos/${REPO}/releases/latest"
# Gitee mirror of the same releases: fallback download source and latest-version
# lookup when the GitHub endpoints are unreachable.
GITEE_REPO=${PMP_GITEE_REPO:-HyperSynapse-Network/Phira-mp-plus}
GITEE_BASE_URL="https://gitee.com/${GITEE_REPO}/releases/download"
GITEE_API_LATEST="https://gitee.com/api/v5/repos/${GITEE_REPO}/releases/latest"

PREFIX=${PMP_PREFIX:-/opt/pmpd}
ETC_DIR=${PMP_ETC_DIR:-/etc/pmpd}
DATA_DIR=${PMP_DATA_DIR:-/var/lib/pmpd}
LOG_DIR=${PMP_LOG_DIR:-/var/log/pmpd}
BACKUP_DIR=${PMP_BACKUP_DIR:-/var/lib/pmpd-backups}
SERVICE_NAME=${PMP_SERVICE_NAME:-pmpd}
SERVICE_USER=${PMP_USER:-pmp}
# Path overrides given through the environment keep priority over the --user
# defaults; explicit flags always win (applied after argument parsing).
PREFIX_ENV=0 ETC_DIR_ENV=0 DATA_DIR_ENV=0 LOG_DIR_ENV=0 BACKUP_DIR_ENV=0
[ -n "${PMP_PREFIX:-}" ] && PREFIX_ENV=1
[ -n "${PMP_ETC_DIR:-}" ] && ETC_DIR_ENV=1
[ -n "${PMP_DATA_DIR:-}" ] && DATA_DIR_ENV=1
[ -n "${PMP_LOG_DIR:-}" ] && LOG_DIR_ENV=1
[ -n "${PMP_BACKUP_DIR:-}" ] && BACKUP_DIR_ENV=1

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
BASE_URL=${PMP_BASE_URL:-$DEFAULT_BASE_URL}
FALLBACK_BASE_URL=""
LOCAL_BINARY=""
LOCAL_CLIENT=""
LOCAL_ADMIN=""
JSON=0
YES=0
NONINTERACTIVE=0
DRYRUN=0
PURGE=0
FORCE_CONFIG=0
SKIP_HEALTH=0
SKIP_DB_CHECK=0
NO_SERVICE=0
NO_DEPS=0
USER_MODE=0
NO_MODIFY_PATH=0
BACKEND=""
ALLOW_DOWNGRADE=0
ALLOW_SCHEMA_MISMATCH=0
HTTP_PORT_SET=0
HTTP_BIND_SET=0
PORT_SET=0
PRINT_CONFIG=0
HEALTH_TIMEOUT=${PMP_HEALTH_TIMEOUT:-60}

TMP_DIR=""
UPDATED=0
INSTALLED_VERSION=""
NO_FINAL_JSON=0
STAGED_ADMIN=""
STAGED_CLIENT=""
PG_PKG_MANAGER=""
BIN_DIR=""
PREFIX_SET=0
ETC_DIR_SET=0
DATA_DIR_SET=0
LOG_DIR_SET=0
BACKUP_DIR_SET=0
PATH_RC=""
PATH_RC_UPDATED=0
GITHUB_PATH_UPDATED=0

# ── output ──────────────────────────────────────────────────────────────
json_escape() {
  printf '%s' "$1" | sed -e ':a' -e 'N' -e '$!ba' -e 's/\\/\\\\/g' -e 's/"/\\"/g' -e 's/	/\\t/g' -e 's/\n/\\n/g'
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

# Fail with a stable exit code: 2 usage, 3 environment,
# 4 download/verification, 5 database/dependencies, 6 config, 7 service,
# 8 health, 9 rollback refused (irreversible migration).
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
用法: install.sh [命令] [选项]

命令（默认 install）:
  install       安装指定版本：二进制、目录、配置、systemd 服务与健康检查。
  upgrade       下载并校验新版本，备份后重启，健康失败自动回滚（前向迁移后拒绝回滚）。
  rollback      恢复上一份 .bak 二进制并重启。
  uninstall     停止并移除二进制/unit；默认保留 data/config/log。
  doctor        诊断环境、二进制、配置、服务、数据库与健康端点。
  version       打印已安装版本。

版本与来源:
  --version vX.Y.Z        精确版本；默认取 GitHub 最新 Release（GitHub 不可达时回退 Gitee）。
  --base-url URL          Release 下载基址（默认官方 GitHub Releases；必须 https）。
                          可用环境变量 PMP_BASE_URL 设置镜像/代理基址；
                          使用默认基址且 GitHub 下载失败时自动回退 Gitee 镜像。
  --local-binary PATH     离线安装/升级 pmpd（跳过下载）。
  --local-client PATH     离线安装 pmp 客户端（省略时尝试 local-binary 同目录）。
  --local-admin PATH      离线安装 pmp-admin（省略时尝试 local-binary 同目录）。

路径与身份:
  --prefix DIR            二进制与 VERSION 标记（默认 /opt/pmpd；--user 时 ~/.local）。
  --etc-dir DIR           server_config.yml（默认 /etc/pmpd；--user 时 ~/.config/pmpd）。
  --data-dir DIR          data（扩展数据等；默认 /var/lib/pmpd；--user 时 ~/.local/share/pmpd）。
  --log-dir DIR           日志目录（默认 /var/log/pmpd；--user 时 ~/.local/state/pmpd/log）。
  --backup-dir DIR        升级快照（默认 /var/lib/pmpd-backups；--user 时 ~/.local/state/pmpd/backups）。
  --user                  用户级安装：无需 root、不创建 systemd、不自动安装依赖/PostgreSQL；
                          二进制装入 DIR/bin，必须自备 --db-url/--db-url-file。
  --user NAME             系统级安装时指定服务账号（默认 pmp，不存在时创建）。
  --no-modify-path        --user 时不把 DIR/bin 写入 shell rc 与 $GITHUB_PATH。
  --service-name NAME     systemd unit 名称（默认 pmpd）。
  --no-service            不写/不启动 systemd（容器或测试环境）。

配置:
  --port N                游戏 TCP 端口（默认 12346）。
  --http-port N           HTTP 端口，0 表示关闭（默认 12347）。
  --http-bind ADDR        HTTP 绑定地址（默认 127.0.0.1）。
  --db-url URL            PostgreSQL URL（或 PM_DATABASE_URL）。
  --db-url-file PATH      从文件读取 URL（或 PM_DATABASE_URL_FILE）。
  --no-deps               跳过自动安装运行依赖与 PostgreSQL（仍须传 --db-url/--db-url-file；当前只写外部 PostgreSQL 配置）。
  --admin-ids LIST        管理员 Phira ID，逗号分隔。
  --monitors LIST         观战用户 ID，逗号分隔。
  --server-name NAME      服务器显示名（默认 Phira-mp+）。
  --log-retention N       日志保留天数（默认 7）。
  --shutdown-timeout N    优雅停机预算秒数（1-20，默认 20；unit 固定 30）。
  --auto-update / --no-auto-update
  --force-config          允许覆盖已有 server_config.yml（默认拒绝）。
  --print-config          仅打印生成的 YAML，不写文件。

行为:
  --non-interactive       不提示（stdin 非 TTY 自动启用）。
  --yes                   确认破坏性操作（uninstall --purge 必需）。
  --json                  机器可读 NDJSON，无中文提示污染。
  --dry-run               只校验并打印计划，不做任何修改。
  --skip-health           跳过 /health/live+ready 门禁。
  --skip-db-check         跳过 PostgreSQL 连通探测（离线安装）。
  --allow-downgrade       允许 upgrade 安装更旧版本。
  --purge                 uninstall 时同时删除 data/config/backups。
  --self-test             离线自检（CI 使用，含 pmp-admin 可执行断言）。
  -h, --help              显示本帮助。

默认 install 未指定 --db-url/--db-url-file 时，会自动识别 apt-get/dnf/yum/apk，
安装缺失的 curl、ca-certificates 与本机 PostgreSQL，启动数据库并创建
角色 pmp / 数据库 phira_mp_plus；随机密码写入
$ETC_DIR/database_url（0600，默认 /etc/pmpd/database_url）。
--no-deps 跳过自动依赖与自动建库，此时仍须显式传 --db-url/--db-url-file；--dry-run 只打印计划。

说明：pmpd 服务端默认使用内嵌 PostgreSQL（未配置外部 database_url 时自动管理
本地集群）；本安装器当前在未指定 --db-url/--db-url-file 时仍自动准备上述本机
外部 PostgreSQL，以兼容现有部署与升级路径。安装器默认切换为内嵌模式（仅安装
PostgreSQL 服务端二进制并写入内嵌配置，不创建系统角色/数据库）将在后续版本提供。

--user 模式不会执行上述自动依赖/建库步骤；缺少数据库 URL 时直接退出 5。
安装完成后会把 $PREFIX/bin 写入当前 shell 的 rc（bash/zsh/fish/sh/ash，
带 # pmpd 标记；GitHub Actions 写入 $GITHUB_PATH），并打印
source/新终端提示。发布产物为静态 musl；x86_64 为通用 baseline（不要求 AVX2），
仅支持 Linux x86_64/aarch64，不支持 macOS/Windows 服务端。

退出码: 0 成功, 2 用法, 3 环境, 4 下载/校验, 5 数据库/依赖, 6 配置,
        7 服务, 8 健康检查, 9 前向迁移后拒绝回滚。
USAGE
}
# ── environment detection ──────────────────────────────────────────────
# Read a top-level scalar from an existing server_config.yml without a YAML
# dependency; used so upgrade/doctor probe the installed listener and database.
config_value() {
  awk -v key="$1" '
    $1 == key ":" {
      sub(/^[^:]*:[ \t]*/, "");
      gsub(/^"|"$/, "");
      print;
      exit
    }' "$CONFIG_FILE"
}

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

# Release base URL: empty means the official GitHub Releases endpoint.
# Mirrors/proxies must use https and may carry a trailing slash.
normalize_base_url() {
  base_url_input=$1
  if [ -z "$base_url_input" ]; then
    printf '%s' "$DEFAULT_BASE_URL"
    return 0
  fi
  case $base_url_input in
    https://?*) ;;
    *) fail 2 "invalid download base URL: $base_url_input (must start with https:// and include a host)" ;;
  esac
  while [ "${base_url_input%/}" != "$base_url_input" ]; do
    base_url_input=${base_url_input%/}
  done
  case $base_url_input in
    https://?*) ;;
    *) fail 2 "invalid download base URL: $base_url_input (must start with https:// and include a host)" ;;
  esac
  printf '%s' "$base_url_input"
}

# Enable the Gitee mirror fallback only when the official GitHub base URL is
# in use; an explicit PMP_BASE_URL/--base-url is honored as-is.
configure_fallback_base_url() {
  FALLBACK_BASE_URL=""
  if [ "$BASE_URL" = "$DEFAULT_BASE_URL" ] && [ "$GITEE_BASE_URL" != "$BASE_URL" ]; then
    FALLBACK_BASE_URL=$GITEE_BASE_URL
  fi
}

# Shell startup file used for the user-mode PATH entry. $SHELL is the login
# shell the user will actually start, which is what we want to modify.
detect_shell_rc() {
  shell_name=${SHELL:-}
  shell_name=${shell_name##*/}
  case $shell_name in
    bash) printf '%s/.bashrc' "$HOME" ;;
    zsh) printf '%s/.zshrc' "$HOME" ;;
    fish) printf '%s/.config/fish/config.fish' "$HOME" ;;
    sh|ash|dash|ksh) printf '%s/.profile' "$HOME" ;;
    *) printf '' ;;
  esac
}

# x86_64 release binaries are built for the generic baseline. Some VPS CPUs
# still lack SSE4.2/POPCNT; warn without blocking the install.
cpu_baseline_ok() {
  cpuinfo_file=${1:-/proc/cpuinfo}
  [ -r "$cpuinfo_file" ] || return 2
  if grep -qw sse4_2 "$cpuinfo_file" && grep -qw popcnt "$cpuinfo_file"; then
    return 0
  fi
  return 1
}

print_platform_hint() {
  platform_arch=$(detect_arch)
  say "platform: linux/${platform_arch} ($(detect_libc)); release binary is static musl"
  [ "$platform_arch" = "x86_64" ] || return 0
  if cpu_baseline_ok; then
    say "cpu: sse4.2 + popcnt detected"
  else
    cpu_status=$?
    if [ "$cpu_status" -eq 2 ]; then
      warn "cpu: cannot read /proc/cpuinfo; skipping sse4.2/popcnt check (continuing)"
    else
      warn "cpu: sse4.2/popcnt not detected; PMP ships a generic x86_64 baseline build (no AVX2 required), continuing"
    fi
  fi
}

asset_name() {
  arch=$1
  case $arch in
    x86_64) printf 'pmpd-linux-musl' ;;
    aarch64) printf 'pmpd-linux-arm64-musl' ;;
    *) fail 3 "no release asset for $arch" ;;
  esac
}

client_asset_name() {
  arch=$1
  case $arch in
    x86_64) printf 'pmp-linux-musl' ;;
    aarch64) printf 'pmp-linux-arm64-musl' ;;
    *) fail 3 "no pmp client release asset for $arch" ;;
  esac
}

admin_asset_name() {
  arch=$1
  case $arch in
    x86_64) printf 'pmp-admin-linux-musl' ;;
    aarch64) printf 'pmp-admin-linux-arm64-musl' ;;
    *) fail 3 "no pmp-admin release asset for $arch" ;;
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
  printf '%s' "$1" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$'
}

# True when $1 is strictly newer than $2 (v-prefixed, optional prerelease).
is_newer_version() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    sub(/^v/, "", a); sub(/^v/, "", b);
    split(a, A, "[.-]"); split(b, B, "[.-]");
    for (i = 1; i <= 3; i++) {
      x = A[i] + 0; y = B[i] + 0;
      if (x > y) exit 0;
      if (x < y) exit 1;
    }
    pa = (a ~ /-/); pb = (b ~ /-/);
    if (!pa && pb) exit 0;
    exit 1;
  }'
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

# ── config rendering ──────────────────────────────────────────────────
render_config() {
  ids=$(normalize_ids "$ADMIN_IDS")
  monitors=$(normalize_ids "$MONITORS")
  db=$(yaml_quote "$DB_URL")
  name=$(yaml_quote "$SERVER_NAME")
  cat <<EOF
# Generated by install.sh for ${INSTALLED_VERSION:-${VERSION:-latest}}
# Authoritative single config; see docs/deployment.md.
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
ExecStart=${PREFIX}/pmpd --config ${ETC_DIR}/server_config.yml
RuntimeDirectory=pmp
RuntimeDirectoryMode=0700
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
  plan_mode=system
  [ "$USER_MODE" -eq 1 ] && plan_mode=user
  if [ "$JSON" -eq 1 ]; then
    if [ "$COMMAND" = "install" ]; then
      plan_auto_deps=false
      plan_local_postgres=false
      plan_packages=""
      if [ "$NO_DEPS" -eq 0 ] && [ "$USER_MODE" -eq 0 ]; then
        plan_auto_deps=true
        plan_packages=$(dependency_packages)
        if [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ]; then
          plan_local_postgres=true
        fi
      fi
      printf '{"command":"%s","version":"%s","prefix":"%s","data":"%s","config":"%s","backend":"%s","dry_run":true,"mode":"%s","bin":"%s","base_url":"%s","auto_deps":%s,"local_postgres":%s,"packages":"%s"}\n' \
        "$COMMAND" "${VERSION:-latest}" "$(json_escape "$PREFIX")" "$(json_escape "$DATA_DIR")" \
        "$(json_escape "$ETC_DIR")" "${BACKEND:-$INIT}" "$plan_mode" "$(json_escape "$BIN_DIR")" \
        "$(json_escape "$BASE_URL")" "$plan_auto_deps" "$plan_local_postgres" \
        "$(json_escape "$plan_packages")"
      return 0
    fi
    printf '{"command":"%s","version":"%s","prefix":"%s","data":"%s","config":"%s","backend":"%s","dry_run":true,"mode":"%s","bin":"%s","base_url":"%s"}\n' \
      "$COMMAND" "${VERSION:-latest}" "$(json_escape "$PREFIX")" "$(json_escape "$DATA_DIR")" \
      "$(json_escape "$ETC_DIR")" "${BACKEND:-$INIT}" "$plan_mode" "$(json_escape "$BIN_DIR")" \
      "$(json_escape "$BASE_URL")"
  else
    say "plan: command=$COMMAND version=${VERSION:-latest} prefix=$PREFIX bin=$BIN_DIR data=$DATA_DIR backend=${BACKEND:-$INIT} mode=$plan_mode"
  fi
}

# ── secure download ───────────────────────────────────────────────────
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
  VERSION=""
  if api_out=$(curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 10 --retry 3 --retry-delay 2 "$API_LATEST" 2>/dev/null); then
    VERSION=$(printf '%s' "$api_out" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
  fi
  if ! valid_tag "${VERSION:-}"; then
    VERSION=""
    # Only mirror the official project when the default GitHub source is in
    # use; a custom mirror keeps its own version selection semantics.
    if [ -n "${FALLBACK_BASE_URL:-}" ] &&
      api_out=$(curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 10 --retry 3 --retry-delay 2 "$GITEE_API_LATEST" 2>/dev/null); then
      VERSION=$(printf '%s' "$api_out" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
      if valid_tag "${VERSION:-}"; then
        say "GitHub 最新 Release 查询失败，已回退 Gitee 镜像：${VERSION}"
      fi
    fi
  fi
  if ! valid_tag "${VERSION:-}"; then
    if [ -n "${FALLBACK_BASE_URL:-}" ]; then
      fail 4 "cannot query $API_LATEST or $GITEE_API_LATEST：大陆网络可设置 HTTPS_PROXY/系统代理，或使用 --version vX.Y.Z / --local-binary PATH 跳过在线查询"
    fi
    fail 4 "cannot query $API_LATEST：大陆网络可设置 HTTPS_PROXY/系统代理，或使用 --version vX.Y.Z / --local-binary PATH 跳过在线查询"
  fi
}

fetch_one() {
  # Interactive terminals get a progress bar on stderr; JSON/non-TTY output
  # stays quiet so logs and NDJSON consumers remain clean.
  if [ "$JSON" -eq 0 ] && [ -t 2 ]; then
    curl -fL --progress-bar --proto '=https' --tlsv1.2 --connect-timeout 10 --retry 3 --retry-delay 2 \
      -o "$2" "$1"
  else
    curl -fsSL --proto '=https' --tlsv1.2 --connect-timeout 10 --retry 3 --retry-delay 2 \
      -o "$2" "$1"
  fi
}

fetch() {
  url=$1
  out=$2
  command -v curl >/dev/null 2>&1 || fail 3 "curl is required for downloads"
  curl_status=0
  fetch_one "$url" "$out" || curl_status=$?
  if [ "$curl_status" -ne 0 ] && [ "$curl_status" -ne 23 ] && [ -n "${FALLBACK_BASE_URL:-}" ]; then
    case $url in
      "${BASE_URL}"/*)
        fallback_url="${FALLBACK_BASE_URL}${url#"${BASE_URL}"}"
        say "下载失败，改用 Gitee 镜像重试：${fallback_url}"
        rm -f "$out"
        curl_status=0
        fetch_one "$fallback_url" "$out" || curl_status=$?
        url=$fallback_url
        ;;
    esac
  fi
  if [ "$curl_status" -ne 0 ]; then
    rm -f "$out"
    if [ "$curl_status" -eq 23 ]; then
      fail 4 "download failed: no space left while writing ${TMP_DIR:-${TMPDIR:-/tmp}} (curl 23); free disk space or set TMPDIR to a larger filesystem"
    fi
    fail 4 "download failed: $url (curl ${curl_status})；大陆网络可设置 HTTPS_PROXY/系统代理或 PMP_BASE_URL 镜像；或先手动下载后用 --local-binary 安装"
  fi
}

verify_artifact() {
  file=$1
  sums=$2
  asset=$3
  expected=$(awk -v name="$asset" '$2 == name || $2 == "*"name { print $1; exit }' "$sums")
  [ -n "$expected" ] || fail 4 "SHA256SUMS has no entry for $asset"
  actual=$(sha256sum "$file" | awk '{print $1}')
  [ "$expected" = "$actual" ] || fail 4 "checksum mismatch for $asset"
  say "checksum verified: $asset"
}

download_release() {
  arch=$(detect_arch)
  asset=$(asset_name "$arch")
  client_asset=$(client_asset_name "$arch")
  admin_asset=$(admin_asset_name "$arch")
  TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/pmp-install.XXXXXX")
  trap 'cleanup_tmp' EXIT INT TERM HUP
  say "downloading ${VERSION} (${asset} + ${client_asset} + ${admin_asset})…"
  fetch "${BASE_URL}/${VERSION}/${asset}" "${TMP_DIR}/server"
  fetch "${BASE_URL}/${VERSION}/SHA256SUMS" "${TMP_DIR}/SHA256SUMS"
  verify_artifact "${TMP_DIR}/server" "${TMP_DIR}/SHA256SUMS" "$asset"
  fetch "${BASE_URL}/${VERSION}/${client_asset}" "${TMP_DIR}/pmp"
  verify_artifact "${TMP_DIR}/pmp" "${TMP_DIR}/SHA256SUMS" "$client_asset"
  fetch "${BASE_URL}/${VERSION}/${admin_asset}" "${TMP_DIR}/pmp-admin"
  verify_artifact "${TMP_DIR}/pmp-admin" "${TMP_DIR}/SHA256SUMS" "$admin_asset"
  chmod 0755 "${TMP_DIR}/server" "${TMP_DIR}/pmp" "${TMP_DIR}/pmp-admin"
  STAGED_BINARY="${TMP_DIR}/server"
  STAGED_CLIENT="${TMP_DIR}/pmp"
  STAGED_ADMIN="${TMP_DIR}/pmp-admin"
}

cleanup_tmp() {
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}

# ── database ──────────────────────────────────────────────────────────
read_db_url() {
  if [ -z "$DB_URL" ] && [ -n "$DB_URL_FILE" ]; then
    [ -r "$DB_URL_FILE" ] || fail 5 "cannot read --db-url-file: $DB_URL_FILE"
    DB_URL=$(trim "$(head -n 1 "$DB_URL_FILE")")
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

# ── dependency provisioning (install only) ─────────────────────────────
# Package manager preference: apt-get -> dnf -> yum -> apk.
detect_pkg_manager() {
  for pm in apt-get dnf yum apk; do
    if command -v "$pm" >/dev/null 2>&1; then
      printf '%s' "$pm"
      return 0
    fi
  done
  return 1
}

postgres_package_for() {
  case $1 in
    apt-get) printf 'postgresql' ;;
    dnf|yum) printf 'postgresql-server' ;;
    apk) printf 'postgresql' ;;
    *) return 1 ;;
  esac
}

ca_certificates_present() {
  for bundle in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt /etc/ssl/cert.pem; do
    if [ -s "$bundle" ]; then
      return 0
    fi
  done
  return 1
}

# PMP_PG_SERVER_BIN is an escape hatch for custom PostgreSQL installations and
# for the offline self-test (point it at a missing path to simulate absence).
postgres_server_present() {
  if [ -n "${PMP_PG_SERVER_BIN:-}" ]; then
    [ -x "$PMP_PG_SERVER_BIN" ]
    return $?
  fi
  if command -v postgres >/dev/null 2>&1; then
    return 0
  fi
  for candidate in /usr/lib/postgresql/*/bin/postgres /usr/pgsql-*/bin/postgres /usr/local/pgsql/bin/postgres; do
    if [ -x "$candidate" ]; then
      return 0
    fi
  done
  return 1
}

missing_runtime_packages() {
  dep_missing=""
  if ! command -v curl >/dev/null 2>&1; then
    dep_missing=curl
  fi
  if ! ca_certificates_present; then
    dep_missing="${dep_missing:+$dep_missing }ca-certificates"
  fi
  printf '%s' "$dep_missing"
}

# Packages the current plan would install. Never mutates the system.
dependency_packages() {
  dep_packages=$(missing_runtime_packages)
  if [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ] && ! postgres_server_present; then
    dep_pm=$(detect_pkg_manager || true)
    if [ -n "$dep_pm" ]; then
      dep_pg_pkg=$(postgres_package_for "$dep_pm")
    else
      dep_pg_pkg=postgresql
    fi
    dep_packages="${dep_packages:+$dep_packages }$dep_pg_pkg"
  fi
  printf '%s' "$dep_packages"
}

install_packages() {
  dep_manager=$1
  shift
  [ $# -gt 0 ] || return 0
  say "installing packages via ${dep_manager}: $*"
  case $dep_manager in
    apt-get)
      DEBIAN_FRONTEND=noninteractive apt-get update >&2 ||
        fail 5 "apt-get update failed; run it manually and retry"
      DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "$@" >&2 ||
        fail 5 "package installation failed; run manually: apt-get install -y $*"
      ;;
    dnf)
      dnf install -y "$@" >&2 ||
        fail 5 "package installation failed; run manually: dnf install -y $*"
      ;;
    yum)
      yum install -y "$@" >&2 ||
        fail 5 "package installation failed; run manually: yum install -y $*"
      ;;
    apk)
      apk add --no-cache "$@" >&2 ||
        fail 5 "package installation failed; run manually: apk add --no-cache $*"
      ;;
    *)
      fail 5 "unsupported package manager: $dep_manager"
      ;;
  esac
}

ensure_runtime_dependencies() {
  dep_missing=$(missing_runtime_packages)
  [ -n "$dep_missing" ] || return 0
  if [ "$(id -u)" -ne 0 ]; then
    fail 5 "missing runtime packages (${dep_missing}) require root; re-run with sudo, or pass --no-deps and install them manually"
  fi
  dep_manager=$(detect_pkg_manager) ||
    fail 5 "no supported package manager (apt-get/dnf/yum/apk) for ${dep_missing}; install them manually or pass --no-deps"
  install_packages "$dep_manager" $dep_missing
  command -v curl >/dev/null 2>&1 || fail 5 "curl is still missing after package installation"
  ca_certificates_present || fail 5 "ca-certificates bundle is still missing after package installation"
}

pg_data_initialized() {
  for pgdata in /var/lib/pgsql/data /var/lib/postgresql/data /var/lib/postgresql/*/main; do
    if [ -s "$pgdata/PG_VERSION" ]; then
      return 0
    fi
  done
  return 1
}

ensure_postgres_package() {
  postgres_server_present && return 0
  if [ "$(id -u)" -ne 0 ]; then
    fail 5 "local PostgreSQL server is missing and installing it requires root; re-run with sudo, or pass --db-url/--db-url-file"
  fi
  PG_PKG_MANAGER=$(detect_pkg_manager) ||
    fail 5 "no supported package manager (apt-get/dnf/yum/apk) for PostgreSQL; install it manually and pass --db-url, or use --no-deps"
  dep_pkg=$(postgres_package_for "$PG_PKG_MANAGER")
  install_packages "$PG_PKG_MANAGER" "$dep_pkg"
  postgres_server_present ||
    fail 5 "PostgreSQL server is still missing after installing ${dep_pkg}; install it manually and pass --db-url"
  command -v psql >/dev/null 2>&1 ||
    fail 5 "psql client is missing after installing ${dep_pkg}; install the PostgreSQL client package and retry"
}

start_postgres_service() {
  if command -v systemctl >/dev/null 2>&1; then
    systemctl enable --now postgresql >&2 ||
      fail 5 "failed to start PostgreSQL; run manually: sudo systemctl enable --now postgresql"
    say "enabled and started postgresql.service"
    return 0
  fi
  if command -v rc-service >/dev/null 2>&1; then
    rc-update add postgresql default >&2 ||
      fail 5 "failed to enable PostgreSQL; run manually: sudo rc-update add postgresql default"
    rc-service postgresql start >&2 ||
      fail 5 "failed to start PostgreSQL; run manually: sudo rc-service postgresql start"
    say "enabled and started Alpine postgresql service"
    return 0
  fi
  fail 5 "no supported service manager (systemctl/rc-service); start PostgreSQL manually and pass --db-url"
}

postgres_psql() {
  if [ "$(id -u)" -eq 0 ]; then
    su -s /bin/sh postgres -c 'psql -v ON_ERROR_STOP=1 -Atq'
  elif command -v sudo >/dev/null 2>&1; then
    sudo -u postgres psql -v ON_ERROR_STOP=1 -Atq
  else
    fail 5 "cannot administer local PostgreSQL: run as root or install sudo"
  fi
}

wait_for_local_postgres() {
  dep_elapsed=0
  while [ "$dep_elapsed" -lt 30 ]; do
    if printf 'select 1;\n' | postgres_psql >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
    dep_elapsed=$((dep_elapsed + 1))
  done
  fail 5 "PostgreSQL did not accept local admin connections within 30s; check: sudo systemctl status postgresql"
}

db_url_password() {
  dep_url=$1
  case $dep_url in
    postgres://*|postgresql://*) ;;
    *) return 1 ;;
  esac
  dep_rest=${dep_url#*://}
  dep_userinfo=${dep_rest%%@*}
  dep_user=${dep_userinfo%%:*}
  dep_password=${dep_userinfo#*:}
  [ "$dep_user" = "pmp" ] || return 1
  [ "$dep_password" != "$dep_userinfo" ] || return 1
  case $dep_password in
    ''|*[!A-Za-z0-9._~-]*) return 1 ;;
  esac
  printf '%s' "$dep_password"
}

generate_db_password() {
  dep_password=""
  if command -v openssl >/dev/null 2>&1; then
    dep_password=$(openssl rand -hex 24 2>/dev/null || true)
  fi
  if [ -z "$dep_password" ] && [ -r /dev/urandom ] && command -v od >/dev/null 2>&1; then
    dep_password=$(od -An -N24 -tx1 /dev/urandom | tr -d ' \n')
  fi
  case $dep_password in
    ''|*[!0-9a-fA-F]*) fail 5 "cannot generate a database password; install openssl or pass --db-url/--db-url-file" ;;
  esac
  printf '%s' "$dep_password"
}

write_db_url_file() {
  dep_url=$1
  mkdir -p "$ETC_DIR" || fail 6 "cannot create $ETC_DIR"
  chmod 0750 "$ETC_DIR" 2>/dev/null || true
  dep_tmp="${ETC_DIR}/.database_url.$$"
  if ! (umask 077 && printf '%s\n' "$dep_url" >"$dep_tmp"); then
    rm -f "$dep_tmp"
    fail 6 "cannot write $dep_tmp"
  fi
  chmod 0600 "$dep_tmp" || { rm -f "$dep_tmp"; fail 6 "cannot chmod $dep_tmp"; }
  if ! mv -f "$dep_tmp" "${ETC_DIR}/database_url"; then
    rm -f "$dep_tmp"
    fail 6 "cannot write ${ETC_DIR}/database_url"
  fi
  say "wrote ${ETC_DIR}/database_url (0600)"
}

ensure_local_database() {
  dep_db_file="${ETC_DIR}/database_url"
  dep_existing_url=""
  if [ -r "$dep_db_file" ]; then
    dep_existing_url=$(trim "$(head -n 1 "$dep_db_file")")
    case $dep_existing_url in
      postgres://*|postgresql://*) ;;
      *) fail 5 "existing ${dep_db_file} is not a PostgreSQL URL; fix it or pass --db-url/--db-url-file" ;;
    esac
  fi

  dep_role_exists=0
  dep_db_exists=0
  if printf "SELECT 1 FROM pg_roles WHERE rolname = 'pmp';\n" | postgres_psql 2>/dev/null | grep -qx 1; then
    dep_role_exists=1
  fi
  if printf "SELECT 1 FROM pg_database WHERE datname = 'phira_mp_plus';\n" | postgres_psql 2>/dev/null | grep -qx 1; then
    dep_db_exists=1
  fi

  if { [ "$dep_role_exists" -eq 1 ] || [ "$dep_db_exists" -eq 1 ]; } && [ -z "$dep_existing_url" ]; then
    fail 5 "PostgreSQL role 'pmp' or database 'phira_mp_plus' already exists, but ${dep_db_file} is missing or unreadable; re-run with --db-url/--db-url-file, or write the existing URL to ${dep_db_file} (0600)"
  fi

  if [ -n "$dep_existing_url" ]; then
    dep_url=$dep_existing_url
    if [ "$dep_role_exists" -eq 0 ]; then
      dep_password=$(db_url_password "$dep_existing_url") ||
        fail 5 "cannot read the pmp password from ${dep_db_file}; pass --db-url/--db-url-file explicitly"
    fi
  else
    dep_password=$(generate_db_password)
    dep_url="postgres://pmp:${dep_password}@127.0.0.1:5432/phira_mp_plus"
  fi

  if [ "$dep_role_exists" -eq 0 ]; then
    printf "CREATE ROLE pmp LOGIN PASSWORD '%s';\n" "$dep_password" | postgres_psql >/dev/null ||
      fail 5 "failed to create PostgreSQL role 'pmp'"
    say "created PostgreSQL role pmp"
  fi
  if [ "$dep_db_exists" -eq 0 ]; then
    printf "CREATE DATABASE phira_mp_plus OWNER pmp;\n" | postgres_psql >/dev/null ||
      fail 5 "failed to create PostgreSQL database 'phira_mp_plus'"
    say "created PostgreSQL database phira_mp_plus (owner pmp)"
  fi

  if [ -z "$dep_existing_url" ]; then
    write_db_url_file "$dep_url"
  else
    say "reusing database URL from ${dep_db_file}"
  fi
  DB_URL=$dep_url
  DB_URL_FILE=$dep_db_file
}

provision_local_postgres() {
  [ "$(id -u)" -eq 0 ] ||
    fail 5 "automatic local PostgreSQL setup requires root; re-run with sudo, or pass --db-url/--db-url-file (or --no-deps to install manually)"
  ensure_postgres_package
  command -v psql >/dev/null 2>&1 ||
    fail 5 "psql client is missing; install the PostgreSQL client package, or pass --db-url/--db-url-file"
  command -v su >/dev/null 2>&1 ||
    fail 5 "su is required to administer local PostgreSQL; install util-linux or pass --db-url/--db-url-file"
  dep_manager=${PG_PKG_MANAGER:-$(detect_pkg_manager || true)}
  if { [ "$dep_manager" = "dnf" ] || [ "$dep_manager" = "yum" ]; } &&
    command -v postgresql-setup >/dev/null 2>&1 && ! pg_data_initialized; then
    postgresql-setup --initdb >&2 ||
      fail 5 "postgresql-setup --initdb failed; run manually: sudo postgresql-setup --initdb"
    say "initialized the PostgreSQL data directory"
  fi
  start_postgres_service
  wait_for_local_postgres
  ensure_local_database
}

# Human-readable plan for --dry-run; performs reads only, never mutates.
print_dependency_plan() {
  if [ "$NO_DEPS" -eq 1 ]; then
    say "plan: automatic dependency installation disabled (--no-deps)"
    if [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ]; then
      say "plan: --no-deps without --db-url/--db-url-file would fail with exit 5"
    fi
    return 0
  fi
  dep_manager=$(detect_pkg_manager || true)
  if [ -n "$dep_manager" ]; then
    say "plan: package manager: ${dep_manager}"
  else
    say "plan: no supported package manager found (apt-get/dnf/yum/apk)"
  fi
  dep_missing=$(dependency_packages)
  if [ -n "$dep_missing" ]; then
    say "plan: would install packages: ${dep_missing}"
  else
    say "plan: runtime dependencies already present"
  fi
  if [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ]; then
    if postgres_server_present; then
      say "plan: local PostgreSQL server already present; would start it"
    elif [ -z "$dep_manager" ]; then
      say "plan: local PostgreSQL server missing and no package manager available"
    fi
    say "plan: would ensure role pmp and database phira_mp_plus, then write ${ETC_DIR}/database_url (0600)"
  else
    say "plan: local PostgreSQL setup skipped (database URL provided)"
  fi
}

read_schema_version() {
  if [ "$SKIP_DB_CHECK" -eq 1 ]; then
    printf 'unknown'
    return 0
  fi
  if [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ]; then
    printf 'unknown'
    return 0
  fi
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

# ── filesystem / identity ─────────────────────────────────────────────
need_root() {
  # --user and --no-service opt out of system integration (containers, CI,
  # user-owned prefixes); those callers only need write access to their paths.
  if [ "$USER_MODE" -eq 1 ] || [ "$NO_SERVICE" -eq 1 ]; then
    return 0
  fi
  [ "$(id -u)" -eq 0 ] || fail 3 "install/upgrade/uninstall must run as root (prefix=$PREFIX; use --user or --no-service for a user-owned prefix)"
}

ensure_user() {
  if [ "$USER_MODE" -eq 1 ]; then
    SERVICE_USER=$(id -un)
    return 0
  fi
  if id "$SERVICE_USER" >/dev/null 2>&1; then
    return 0
  fi
  if [ "$NO_SERVICE" -eq 1 ] && [ "$(id -u)" -ne 0 ]; then
    SERVICE_USER=$(id -un)
    warn "service user missing; --no-service without root uses current user ${SERVICE_USER}"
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
  for dir in "$BIN_DIR" "$ETC_DIR" "$DATA_DIR" "$LOG_DIR" "$BACKUP_DIR"; do
    mkdir -p "$dir" || fail 6 "cannot create $dir"
  done
  mkdir -p "$DATA_DIR/plugins"
  if [ "$USER_MODE" -eq 0 ]; then
    chown "$SERVICE_USER:$SERVICE_USER" "$DATA_DIR" "$DATA_DIR/plugins" "$LOG_DIR" 2>/dev/null || true
    chown "$SERVICE_USER:$SERVICE_USER" "$ETC_DIR" 2>/dev/null || true
  fi
  chmod 0750 "$DATA_DIR" "$DATA_DIR/plugins" "$LOG_DIR" "$BACKUP_DIR" 2>/dev/null || true
  chmod 0750 "$ETC_DIR" 2>/dev/null || true
}

# ── user-mode PATH integration ────────────────────────────────────────
# Idempotent: repeated installs with the same prefix do not add a second
# entry. The marker makes the managed line easy to find/remove manually.
path_entry_present() {
  path_rc=$1
  [ -f "$path_rc" ] || return 1
  grep -Fq '# pmpd' "$path_rc" && grep -Fq "$BIN_DIR" "$path_rc"
}

write_path_entry() {
  [ "$USER_MODE" -eq 1 ] || return 0
  if [ "$NO_MODIFY_PATH" -eq 1 ]; then
    say "PATH not modified (--no-modify-path); add ${BIN_DIR} to PATH manually"
    return 0
  fi

  if [ -n "${GITHUB_PATH:-}" ]; then
    if grep -qxF "$BIN_DIR" "$GITHUB_PATH" 2>/dev/null; then
      say "PATH already present in \$GITHUB_PATH"
    elif printf '%s\n' "$BIN_DIR" >>"$GITHUB_PATH"; then
      GITHUB_PATH_UPDATED=1
      say "added ${BIN_DIR} to \$GITHUB_PATH (effective for later CI steps)"
    else
      warn "cannot write \$GITHUB_PATH ($GITHUB_PATH); add ${BIN_DIR} to PATH manually"
    fi
  fi

  PATH_RC=$(detect_shell_rc)
  if [ -z "$PATH_RC" ]; then
    warn "unknown shell (SHELL=${SHELL:-unset}); add ${BIN_DIR} to PATH manually"
    return 0
  fi
  if path_entry_present "$PATH_RC"; then
    say "PATH already configured in ${PATH_RC}"
    PATH_RC_UPDATED=1
    return 0
  fi
  mkdir -p "$(dirname "$PATH_RC")" 2>/dev/null || true
  case ${SHELL##*/} in
    fish)
      if {
        printf '\n# pmpd\n'
        printf 'if not contains "%s" $PATH\n' "$BIN_DIR"
        printf '    set -gx PATH "%s" $PATH\n' "$BIN_DIR"
        printf 'end\n'
      } >>"$PATH_RC" 2>/dev/null; then
        PATH_RC_UPDATED=1
        say "added ${BIN_DIR} to PATH in ${PATH_RC}"
      else
        warn "cannot write ${PATH_RC}; add ${BIN_DIR} to PATH manually"
      fi
      ;;
    *)
      if {
        printf '\n# pmpd\n'
        printf 'export PATH="%s:$PATH"\n' "$BIN_DIR"
      } >>"$PATH_RC" 2>/dev/null; then
        PATH_RC_UPDATED=1
        say "added ${BIN_DIR} to PATH in ${PATH_RC}"
      else
        warn "cannot write ${PATH_RC}; add ${BIN_DIR} to PATH manually"
      fi
      ;;
  esac
}

print_next_steps() {
  [ "$USER_MODE" -eq 1 ] || return 0
  if [ "$NO_MODIFY_PATH" -eq 1 ]; then
    say "next: export PATH=\"${BIN_DIR}:\$PATH\" (or add it to your shell rc)"
  else
    if [ "$GITHUB_PATH_UPDATED" -eq 1 ]; then
      say "next: PATH is updated for later CI steps via \$GITHUB_PATH"
    fi
    if [ -n "$PATH_RC" ] && [ "$PATH_RC_UPDATED" -eq 1 ]; then
      next_shell=${SHELL:-}
      case ${next_shell##*/} in
        fish) say "next: source ${PATH_RC} (or open a new terminal)" ;;
        *) say "next: . \"${PATH_RC}\" (or open a new terminal)" ;;
      esac
    fi
  fi
  say "start: cd ${DATA_DIR} && ${BIN_DIR}/pmpd --config ${ETC_DIR}/server_config.yml"
  say "client: ${BIN_DIR}/pmp (attach over OpenUDS; default socket \$PMP_SOCKET / \$XDG_RUNTIME_DIR/pmp/pmp.sock / /run/pmp/pmp.sock)"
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
  if [ "$USER_MODE" -eq 0 ] && [ -n "${SERVICE_USER:-}" ] && id "$SERVICE_USER" >/dev/null 2>&1; then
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
  staged="${BIN_DIR}/.pmpd.$$"
  cp "$binary" "$staged" || fail 7 "cannot stage binary"
  chmod 0755 "$staged" || { rm -f "$staged"; fail 7 "cannot chmod staged binary"; }
  sync 2>/dev/null || true
  if ! mv -f "$staged" "${BIN_DIR}/pmpd"; then
    rm -f "$staged"
    fail 7 "cannot install binary"
  fi
  printf '%s\n' "${VERSION#v}" >"${BIN_DIR}/VERSION"
  chmod 0644 "${BIN_DIR}/VERSION"
}

install_admin_binary() {
  [ -n "$STAGED_ADMIN" ] || return 0
  staged="${BIN_DIR}/.pmp-admin.$$"
  cp "$STAGED_ADMIN" "$staged" || fail 7 "cannot stage pmp-admin"
  chmod 0755 "$staged" || { rm -f "$staged"; fail 7 "cannot chmod staged pmp-admin"; }
  sync 2>/dev/null || true
  if ! mv -f "$staged" "${BIN_DIR}/pmp-admin"; then
    rm -f "$staged"
    fail 7 "cannot install pmp-admin"
  fi
}

install_client_binary() {
  [ -n "$STAGED_CLIENT" ] || return 0
  staged="${BIN_DIR}/.pmp.$$"
  cp "$STAGED_CLIENT" "$staged" || fail 7 "cannot stage pmp client"
  chmod 0755 "$staged" || { rm -f "$staged"; fail 7 "cannot chmod staged pmp client"; }
  sync 2>/dev/null || true
  if ! mv -f "$staged" "${BIN_DIR}/pmp"; then
    rm -f "$staged"
    fail 7 "cannot install pmp client"
  fi
}

stage_local_client() {
  if [ -n "$LOCAL_CLIENT" ]; then
    [ -x "$LOCAL_CLIENT" ] || fail 4 "local pmp client binary is not executable: $LOCAL_CLIENT"
    STAGED_CLIENT=$LOCAL_CLIENT
    return 0
  fi
  if [ -n "$LOCAL_BINARY" ]; then
    candidate="$(dirname "$LOCAL_BINARY")/pmp"
    if [ -x "$candidate" ]; then
      STAGED_CLIENT=$candidate
      return 0
    fi
  fi
  warn "pmp client not provided (--local-client PATH); install the matching release asset to use the TUI/CLI"
}

stage_local_admin() {
  if [ -n "$LOCAL_ADMIN" ]; then
    [ -x "$LOCAL_ADMIN" ] || fail 4 "local pmp-admin binary is not executable: $LOCAL_ADMIN"
    STAGED_ADMIN=$LOCAL_ADMIN
    return 0
  fi
  if [ -n "$LOCAL_BINARY" ]; then
    candidate="$(dirname "$LOCAL_BINARY")/pmp-admin"
    if [ -x "$candidate" ]; then
      STAGED_ADMIN=$candidate
      return 0
    fi
  fi
  warn "pmp-admin not provided (--local-admin PATH); keeping any existing admin tool"
}

write_service() {
  unit="/etc/systemd/system/${SERVICE_NAME}.service"
  tmp_unit=$(mktemp "${TMPDIR:-/tmp}/pmp-unit.XXXXXX") || fail 7 "mktemp for unit failed"
  if ! render_unit >"$tmp_unit"; then
    rm -f "$tmp_unit"
    fail 7 "cannot render unit"
  fi
  if ! install -m 0644 "$tmp_unit" "$unit"; then
    rm -f "$tmp_unit"
    fail 7 "cannot write $unit"
  fi
  rm -f "$tmp_unit"
  systemctl daemon-reload || fail 7 "systemctl daemon-reload failed"
  systemctl enable "$SERVICE_NAME" >/dev/null 2>&1 || warn "could not enable $SERVICE_NAME"
  say "wrote $unit"
}

stop_service() {
  if [ "$NO_SERVICE" -eq 1 ] || [ "$INIT" != "systemd" ]; then return 0; fi
  systemctl stop "$SERVICE_NAME" >/dev/null 2>&1 || true
}

start_service() {
  if [ "$USER_MODE" -eq 1 ]; then
    say "service start skipped (--user: no systemd)"
    return 0
  fi
  if [ "$NO_SERVICE" -eq 1 ] || [ "$INIT" != "systemd" ]; then
    say "service start skipped (--no-service or no systemd)"
    return 0
  fi
  systemctl restart "$SERVICE_NAME"
}

health_check() {
  if [ "$USER_MODE" -eq 1 ]; then
    say "health gate skipped (--user: start the server manually)"
    return 0
  fi
  if [ "$NO_SERVICE" -eq 1 ] || [ "$INIT" != "systemd" ]; then
    warn "health gate skipped: no service manager (--no-service or non-systemd)"
    return 0
  fi
  [ "$SKIP_HEALTH" -eq 1 ] && { warn "health gate skipped (--skip-health)"; return 0; }
  if [ "$HTTP_PORT" -eq 0 ]; then
    warn "http_port=0 disables /health/*; health gate skipped"
    return 0
  fi
  command -v curl >/dev/null 2>&1 || { warn "curl is required for health checks"; return 1; }
  case $HTTP_BIND in
    0.0.0.0|::|'') probe_host=127.0.0.1 ;;
    '[::1]'|::1) probe_host='[::1]' ;;
    *) probe_host=$HTTP_BIND ;;
  esac
  base="http://${probe_host}:${HTTP_PORT}"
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
  print_platform_hint
  need_root
  if [ ! -x "${BIN_DIR}/pmpd" ]; then
    if port_in_use "$PORT"; then
      fail 3 "TCP port $PORT is already in use"
    fi
    if [ "$HTTP_PORT" -gt 0 ] && port_in_use "$HTTP_PORT"; then
      fail 3 "HTTP port $HTTP_PORT is already in use"
    fi
  fi
  if [ "$USER_MODE" -eq 1 ]; then
    if [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ]; then
      fail 5 "user-mode install requires --db-url/--db-url-file (or PM_DATABASE_URL); automatic PostgreSQL provisioning needs root. Use --db-url 'postgres://user:pass@host/db', or run a system-level install without --user"
    fi
  elif [ "$NO_DEPS" -eq 0 ]; then
    ensure_runtime_dependencies
  fi
  if [ "$USER_MODE" -eq 0 ] && [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ]; then
    if [ "$NO_DEPS" -eq 1 ]; then
      fail 5 "database URL missing: pass --db-url/--db-url-file, or run without --no-deps so the installer can provision local PostgreSQL"
    fi
    provision_local_postgres
  fi
  check_database
  read_db_url
  if [ -n "$LOCAL_BINARY" ]; then
    [ -x "$LOCAL_BINARY" ] || fail 4 "local binary is not executable: $LOCAL_BINARY"
    STAGED_BINARY=$LOCAL_BINARY
    VERSION=${VERSION:-vlocal}
    stage_local_client
    stage_local_admin
  else
    resolve_version
    # Download/verify before touching users or directories: a failed network
    # or checksum step must leave the host unchanged.
    download_release
  fi
  ensure_user
  ensure_dirs
  install_binary "$STAGED_BINARY"
  install_client_binary
  install_admin_binary
  write_config "${ETC_DIR}/server_config.yml"
  if [ "$NO_SERVICE" -eq 0 ] && [ "$INIT" = "systemd" ]; then
    write_service
  elif [ "$NO_SERVICE" -eq 0 ]; then
    warn "systemd not detected; binary installed but no service registered"
  fi
  if ! start_service; then
    stop_service
    fail 7 "systemctl restart ${SERVICE_NAME} failed; installation is not running"
  fi
  if ! health_check; then
    stop_service
    fail 8 "health checks did not pass within ${HEALTH_TIMEOUT}s; service stopped"
  fi
  write_path_entry
  say "installed Phira-mp+ ${VERSION} to ${BIN_DIR}"
  print_next_steps
}

cmd_upgrade() {
  need_root
  [ -x "${BIN_DIR}/pmpd" ] || fail 3 "no existing installation in $BIN_DIR"
  current=$(cat "${BIN_DIR}/VERSION" 2>/dev/null || echo unknown)
  resolve_version
  if [ "$VERSION" = "v${current}" ] && [ -z "$LOCAL_BINARY" ]; then
    say "already at ${VERSION}; nothing to do"
    return 0
  fi
  if [ "$ALLOW_DOWNGRADE" -ne 1 ] && [ "$VERSION" != "v$current" ]; then
    if ! is_newer_version "$VERSION" "v$current"; then
      fail 2 "refusing to downgrade v$current -> $VERSION (use --allow-downgrade)"
    fi
  fi

  read_db_url
  schema_before=$(read_schema_version)

  if [ -n "$LOCAL_BINARY" ]; then
    [ -x "$LOCAL_BINARY" ] || fail 4 "local binary is not executable: $LOCAL_BINARY"
    STAGED_BINARY=$LOCAL_BINARY
    stage_local_client
    stage_local_admin
  else
    download_release
  fi

  snapshot="${BACKUP_DIR}/$(date -u +%Y%m%dT%H%M%SZ)"
  mkdir -p "$snapshot" || fail 6 "cannot create backup dir $snapshot"
  cp "${BIN_DIR}/pmpd" "${BIN_DIR}/pmpd.bak" || fail 7 "cannot back up binary"
  chmod 0755 "${BIN_DIR}/pmpd.bak"
  if [ -x "${BIN_DIR}/pmp" ]; then
    cp "${BIN_DIR}/pmp" "${BIN_DIR}/pmp.bak" || fail 7 "cannot back up pmp client"
    chmod 0755 "${BIN_DIR}/pmp.bak"
  fi
  cp "${BIN_DIR}/VERSION" "${BIN_DIR}/VERSION.bak" 2>/dev/null || true
  cp "${BIN_DIR}/VERSION" "$snapshot/VERSION" 2>/dev/null || true
  cp "${ETC_DIR}/server_config.yml" "$snapshot/server_config.yml" 2>/dev/null || true
  # Record the local data layout so an operator can compare files before
  # restoring an older binary.
  if command -v find >/dev/null 2>&1; then
    find "$DATA_DIR" -maxdepth 3 -type f -printf '%p %s\n' 2>/dev/null \
      | sort >"$snapshot/data_manifest" || true
  fi
  printf '%s\n' "$schema_before" >"$snapshot/db_schema_version"
  say "backup written to $snapshot (db schema ${schema_before})"

  stop_service
  install_binary "$STAGED_BINARY"
  install_client_binary
  install_admin_binary
  write_config "${ETC_DIR}/server_config.yml"
  if [ "$USER_MODE" -eq 1 ]; then
    say "upgraded ${current} -> ${VERSION} in ${BIN_DIR}; restart the running server to use the new binary"
    return 0
  fi
  if ! start_service; then
    stop_service
    schema_after=$(read_schema_version)
    if [ "$schema_before" != "unknown" ] && [ "$schema_after" != "unknown" ] && [ "$schema_before" = "$schema_after" ]; then
      cp "${BIN_DIR}/pmpd.bak" "${BIN_DIR}/pmpd" || true
      if [ -x "${BIN_DIR}/pmp.bak" ]; then
        cp "${BIN_DIR}/pmp.bak" "${BIN_DIR}/pmp" || true
      fi
      printf '%s\n' "$current" >"${BIN_DIR}/VERSION"
      start_service || warn "service restart failed after restoring the previous binary"
    fi
    fail 7 "service restart failed after installing ${VERSION}"
  fi
  schema_after=$(read_schema_version)
  schema_guard() {
    if [ "$schema_before" = "unknown" ] || [ "$schema_after" = "unknown" ]; then
      stop_service
      fail 9 "cannot verify database schema (before=${schema_before}, after=${schema_after}); refusing automatic rollback"
    fi
    if [ "$schema_before" != "$schema_after" ]; then
      stop_service
      fail 9 "health failed after a forward migration (schema ${schema_before} -> ${schema_after}); refusing automatic rollback"
    fi
  }
  if health_check; then
    say "upgraded ${current} -> ${VERSION}"
    return 0
  fi

  schema_guard
  warn "health checks failed; rolling back to ${current}"
  stop_service
  cp "${BIN_DIR}/pmpd.bak" "${BIN_DIR}/pmpd" || fail 9 "cannot restore .bak"
  if [ -x "${BIN_DIR}/pmp.bak" ]; then
    cp "${BIN_DIR}/pmp.bak" "${BIN_DIR}/pmp" || fail 9 "cannot restore pmp client .bak"
    chmod 0755 "${BIN_DIR}/pmp"
  fi
  printf '%s\n' "$current" >"${BIN_DIR}/VERSION"
  start_service || warn "service restart failed after rollback"
  health_check || warn "rolled back but health checks still fail; inspect the service"
  fail 8 "upgrade to ${VERSION} failed health checks; rolled back to ${current}"
}

cmd_rollback() {
  need_root
  [ -x "${BIN_DIR}/pmpd.bak" ] || fail 9 "no .bak binary to roll back to"
  if [ "$ALLOW_SCHEMA_MISMATCH" -ne 1 ]; then
    snapshot=$(ls -1d "${BACKUP_DIR}"/[0-9]* 2>/dev/null | sort | tail -n 1)
    if [ -n "$snapshot" ] && [ -r "$snapshot/db_schema_version" ]; then
      snapshot_schema=$(cat "$snapshot/db_schema_version")
      current_schema=$(read_schema_version)
      if [ "$snapshot_schema" != "unknown" ] && [ "$current_schema" != "unknown" ] \
        && [ "$snapshot_schema" != "$current_schema" ]; then
        fail 9 "database schema ${current_schema} differs from snapshot ${snapshot_schema}; refusing rollback (override with --allow-schema-mismatch)"
      fi
    fi
  fi
  current=$(cat "${BIN_DIR}/VERSION" 2>/dev/null || echo unknown)
  rolled=$(cat "${BIN_DIR}/VERSION.bak" 2>/dev/null || echo "$current")
  stop_service
  cp "${BIN_DIR}/pmpd.bak" "${BIN_DIR}/pmpd" || fail 9 "cannot restore .bak"
  chmod 0755 "${BIN_DIR}/pmpd"
  if [ -x "${BIN_DIR}/pmp.bak" ]; then
    cp "${BIN_DIR}/pmp.bak" "${BIN_DIR}/pmp" || fail 9 "cannot restore pmp client .bak"
    chmod 0755 "${BIN_DIR}/pmp"
  fi
  printf '%s\n' "$rolled" >"${BIN_DIR}/VERSION"
  if [ "$USER_MODE" -eq 1 ]; then
    say "rolled back to ${rolled} in ${BIN_DIR}; restart the running server to use the restored binary"
    return 0
  fi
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
  rm -f "${BIN_DIR}/pmpd" "${BIN_DIR}/pmpd.bak" "${BIN_DIR}/pmp" "${BIN_DIR}/pmp.bak" "${BIN_DIR}/pmp-admin" "${BIN_DIR}/VERSION" "${BIN_DIR}/VERSION.bak"
  if [ "$USER_MODE" -eq 1 ]; then
    say "removed binaries from ${BIN_DIR} (data/config kept; shell rc PATH entries left unchanged)"
  else
    say "removed binaries and service unit (data/config kept)"
  fi
  if [ "$PURGE" -eq 1 ]; then
    rm -rf "$DATA_DIR" "$ETC_DIR" "$LOG_DIR" "$BACKUP_DIR"
    say "purged data, config, logs and backups"
  fi
}

cmd_doctor() {
  doctor_mode=system
  [ "$USER_MODE" -eq 1 ] && doctor_mode=user
  say "environment: os=$(detect_os) arch=$(detect_arch) libc=$(detect_libc) init=$INIT mode=$doctor_mode"
  if [ -x "${BIN_DIR}/pmpd" ]; then
    say "binary: $(cat "${BIN_DIR}/VERSION" 2>/dev/null || echo unknown) at ${BIN_DIR}"
  else
    warn "binary missing at ${BIN_DIR}"
  fi
  if [ -x "${BIN_DIR}/pmp" ]; then
    say "client: ${BIN_DIR}/pmp"
  else
    warn "client missing at ${BIN_DIR}/pmp (TUI/CLI unavailable)"
  fi
  if [ -x "${BIN_DIR}/pmp-admin" ]; then
    say "admin tool: ${BIN_DIR}/pmp-admin"
  else
    warn "admin tool missing at ${BIN_DIR}/pmp-admin (backup/restore unavailable)"
  fi
  if [ -r "${ETC_DIR}/server_config.yml" ]; then
    say "config: ${ETC_DIR}/server_config.yml"
  else
    warn "config missing at ${ETC_DIR}/server_config.yml"
  fi
  if [ "$USER_MODE" -eq 0 ] && [ "$INIT" = "systemd" ] && command -v systemctl >/dev/null 2>&1; then
    systemctl is-active "$SERVICE_NAME" >/dev/null 2>&1 && say "service: active" || warn "service: not active"
  fi
  if [ -n "$DB_URL" ] || [ -n "$DB_URL_FILE" ]; then
    ( check_database ) || warn "database check failed"
  else
    warn "database URL not provided; skipping connectivity"
  fi
  if [ "$USER_MODE" -eq 1 ] || [ "$NO_SERVICE" -eq 1 ] || [ "$INIT" != "systemd" ]; then
    say "health: skipped (no service manager; start the server manually)"
  else
    ( health_check >/dev/null 2>&1 ) && say "health: live+ready ok" || warn "health: not ready"
  fi
}

cmd_version() {
  if [ ! -r "${BIN_DIR}/VERSION" ]; then
    fail 3 "no installation in $BIN_DIR"
  fi
  installed=$(cat "${BIN_DIR}/VERSION")
  if [ "$JSON" -eq 1 ]; then
    printf '{"status":"ok","command":"version","version":"%s"}\n' "$(json_escape "$installed")"
    NO_FINAL_JSON=1
  else
    printf '%s\n' "$installed"
  fi
}

# ── self-test (offline; CI) ────────────────────────────────────────────
self_test() {
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/pmp-selftest.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT INT TERM HUP
  TMP_DIR=$tmp

  [ "$(asset_name x86_64)" = "pmpd-linux-musl" ] || fail 1 "asset x86_64"
  [ "$(asset_name aarch64)" = "pmpd-linux-arm64-musl" ] || fail 1 "asset aarch64"
  [ "$(client_asset_name x86_64)" = "pmp-linux-musl" ] || fail 1 "client asset x86_64"
  [ "$(client_asset_name aarch64)" = "pmp-linux-arm64-musl" ] || fail 1 "client asset aarch64"
  [ "$(admin_asset_name x86_64)" = "pmp-admin-linux-musl" ] || fail 1 "admin asset x86_64"
  [ "$(admin_asset_name aarch64)" = "pmp-admin-linux-arm64-musl" ] || fail 1 "admin asset aarch64"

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
  if (valid_tag 'v1.2.3/../evil') 2>/dev/null; then fail 1 "path-like tag accepted"; fi
  if is_newer_version v1.0.0-rc.1 v1.0.0; then fail 1 "prerelease treated as newer"; fi
  is_newer_version v1.0.1 v1.0.0 || fail 1 "newer patch not detected"
  is_newer_version v1.0.0 v1.0.0-rc.1 || fail 1 "release older than rc"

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

  # Installed config values are read back for upgrade/doctor.
  printf 'http_port: 13000\nhttp_bind_address: "127.0.0.9"\ndatabase_url: "postgres://u:p@db.example/app"\n' >"$tmp/installed.yml"
  CONFIG_FILE="$tmp/installed.yml"
  [ "$(config_value http_port)" = "13000" ] || fail 1 "config http_port read"
  [ "$(config_value http_bind_address)" = "127.0.0.9" ] || fail 1 "config bind read"
  [ "$(config_value database_url)" = "postgres://u:p@db.example/app" ] || fail 1 "config db read"

  # print-config must not write.
  before=$(find "$tmp" -type f | wc -l)
  printf '%s' "$cfg" >/dev/null
  after=$(find "$tmp" -type f | wc -l)
  [ "$before" = "$after" ] || fail 1 "print-config wrote files"

  # Offline lifecycle sandbox: install -> upgrade -> rollback ->
  # uninstall, using a fake binary and no systemd/PG. Runs the real CLI paths.
  sandbox="$tmp/sandbox"
  prefix="$sandbox/opt"
  etc="$sandbox/etc"
  data="$sandbox/data"
  logs="$sandbox/logs"
  backups="$sandbox/backups"
  fake1="$tmp/fake-v1"
  fake2="$tmp/fake-v2"
  fake_client="$tmp/fake-pmp"
  fake_admin="$tmp/fake-admin"
  cp /bin/true "$fake1"
  cp /bin/true "$fake2"
  cp /bin/true "$fake_client"
  cp /bin/true "$fake_admin"
  run_installer() {
    sh "$0" "$@" --prefix "$prefix" --etc-dir "$etc" --data-dir "$data" \
      --log-dir "$logs" --backup-dir "$backups" --user "$(id -un)" \
      --local-client "$fake_client" \
      --local-admin "$fake_admin" \
      --no-service --no-deps --skip-health --skip-db-check --non-interactive \
      --db-url 'postgres://u:p@127.0.0.1/db'
  }
  if (run_installer --shutdown-timeout 21 --print-config) >/dev/null 2>&1; then
    fail 1 "--shutdown-timeout 21 accepted"
  fi
  if (run_installer --shutdown-timeout 0 --print-config) >/dev/null 2>&1; then
    fail 1 "--shutdown-timeout 0 accepted"
  fi
  before=$(find "$tmp" -type f | wc -l)
  run_installer --print-config >/dev/null
  after=$(find "$tmp" -type f | wc -l)
  [ "$before" = "$after" ] || fail 1 "print-config wrote files"

  dry=$(run_installer --dry-run --json 2>/dev/null)
  printf '%s' "$dry" | python3 -c 'import json,sys; json.loads(sys.stdin.read())' 2>/dev/null ||
    fail 1 "dry-run --json is not valid JSON"

  run_installer install --local-binary "$fake1" --version v1.0.0 >/dev/null
  [ -x "$prefix/pmpd" ] || fail 1 "install did not place the binary"
  [ -x "$prefix/pmp" ] || fail 1 "install did not place the pmp client"
  [ -x "$prefix/pmp-admin" ] || fail 1 "install did not place pmp-admin"
  "$prefix/pmp-admin" >/dev/null 2>&1 || fail 1 "installed pmp-admin is not executable"
  [ "$(cat "$prefix/VERSION")" = "1.0.0" ] || fail 1 "install version marker"
  [ -f "$etc/server_config.yml" ] || fail 1 "install did not write config"

  # Re-running install must not destroy the config.
  printf 'sentinel: true
' >"$etc/server_config.yml"
  run_installer install --local-binary "$fake1" --version v1.0.0 >/dev/null
  grep -Fq 'sentinel: true' "$etc/server_config.yml" || fail 1 "re-install overwrote config"

  run_installer upgrade --local-binary "$fake2" --version v1.1.0 >/dev/null
  [ -x "$prefix/pmpd.bak" ] || fail 1 "upgrade did not keep .bak"
  [ -x "$prefix/pmp.bak" ] || fail 1 "upgrade did not keep the client .bak"
  latest_snapshot=$(ls -1d "$backups"/* 2>/dev/null | sort | tail -n 1)
  [ -r "$latest_snapshot/db_schema_version" ] || fail 1 "upgrade did not record schema"
  [ -f "$latest_snapshot/data_manifest" ] || fail 1 "upgrade did not record data layout"
  [ "$(cat "$prefix/VERSION")" = "1.1.0" ] || fail 1 "upgrade version marker"

  run_installer rollback >/dev/null
  [ "$(cat "$prefix/VERSION")" = "1.0.0" ] || fail 1 "rollback did not restore version"

  run_installer uninstall >/dev/null
  [ ! -e "$prefix/pmpd" ] || fail 1 "uninstall kept the binary"
  [ ! -e "$prefix/pmp" ] || fail 1 "uninstall kept the pmp client"
  [ ! -e "$prefix/pmp-admin" ] || fail 1 "uninstall kept pmp-admin"
  [ -f "$etc/server_config.yml" ] || fail 1 "uninstall deleted config without --purge"

  run_installer uninstall --purge --yes >/dev/null
  [ ! -d "$etc" ] || fail 1 "purge kept the config directory"

  # ── automatic dependency provisioning (offline, PATH-injected) ──────
  # Package mapping must stay aligned with distro package names.
  [ "$(postgres_package_for apt-get)" = "postgresql" ] || fail 1 "apt PostgreSQL package"
  [ "$(postgres_package_for dnf)" = "postgresql-server" ] || fail 1 "dnf PostgreSQL package"
  [ "$(postgres_package_for yum)" = "postgresql-server" ] || fail 1 "yum PostgreSQL package"
  [ "$(postgres_package_for apk)" = "postgresql" ] || fail 1 "apk PostgreSQL package"
  [ "$(db_url_password 'postgres://pmp:abc123@127.0.0.1:5432/phira_mp_plus')" = "abc123" ] ||
    fail 1 "database URL password parsing"
  if (db_url_password 'postgres://pmp:bad/pass@127.0.0.1:5432/phira_mp_plus') >/dev/null 2>&1; then
    fail 1 "unsafe database URL password accepted"
  fi

  # Package manager preference and dry-run package detection with a
  # PATH-only fake toolchain: no real package manager or network is touched.
  pm_root="$tmp/pkgmanagers"
  mkdir -p "$pm_root/apt" "$pm_root/dnf" "$pm_root/yum" "$pm_root/apk" "$pm_root/none" "$pm_root/with-curl"
  for pm_pair in apt:apt-get dnf:dnf yum:yum apk:apk; do
    pm_dir=${pm_pair%%:*}
    pm_name=${pm_pair#*:}
    printf '#!/bin/sh\nexit 0\n' >"$pm_root/$pm_dir/$pm_name"
    chmod 0755 "$pm_root/$pm_dir/$pm_name"
  done
  printf '#!/bin/sh\nexit 0\n' >"$pm_root/apt/dnf"
  chmod 0755 "$pm_root/apt/dnf"
  printf '#!/bin/sh\nexit 0\n' >"$pm_root/with-curl/curl"
  chmod 0755 "$pm_root/with-curl/curl"

  [ "$(PATH="$pm_root/apt" detect_pkg_manager)" = "apt-get" ] || fail 1 "apt-get preference"
  [ "$(PATH="$pm_root/dnf" detect_pkg_manager)" = "dnf" ] || fail 1 "dnf detection"
  [ "$(PATH="$pm_root/yum" detect_pkg_manager)" = "yum" ] || fail 1 "yum detection"
  [ "$(PATH="$pm_root/apk" detect_pkg_manager)" = "apk" ] || fail 1 "apk detection"
  if (PATH="$pm_root/none" detect_pkg_manager) >/dev/null 2>&1; then
    fail 1 "package manager detected in an empty PATH"
  fi
  case $(PATH="$pm_root/none" missing_runtime_packages) in
    *curl*) ;;
    *) fail 1 "missing curl not detected" ;;
  esac
  case $(PATH="$pm_root/with-curl" missing_runtime_packages) in
    *curl*) fail 1 "present curl reported missing" ;;
  esac

  plan_install() {
    plan_pm_dir=$1
    shift
    PATH="$plan_pm_dir" PMP_PG_SERVER_BIN=/nonexistent /bin/sh "$0" install \
      --dry-run --non-interactive --no-service \
      --prefix "$tmp/plan/opt" --etc-dir "$tmp/plan/etc" --data-dir "$tmp/plan/data" \
      --log-dir "$tmp/plan/log" --backup-dir "$tmp/plan/backup" --user root "$@"
  }
  plan_out=$(plan_install "$pm_root/apt") || fail 1 "apt dry-run plan failed"
  printf '%s' "$plan_out" | grep -Fq 'plan: package manager: apt-get' || fail 1 "plan apt manager"
  printf '%s' "$plan_out" | grep -Fq 'plan: would install packages: curl postgresql' ||
    fail 1 "plan apt packages"
  plan_out=$(plan_install "$pm_root/dnf") || fail 1 "dnf dry-run plan failed"
  printf '%s' "$plan_out" | grep -Fq 'postgresql-server' || fail 1 "plan dnf package"
  plan_out=$(plan_install "$pm_root/yum") || fail 1 "yum dry-run plan failed"
  printf '%s' "$plan_out" | grep -Fq 'postgresql-server' || fail 1 "plan yum package"
  plan_out=$(plan_install "$pm_root/apk") || fail 1 "apk dry-run plan failed"
  printf '%s' "$plan_out" | grep -Fq 'plan: package manager: apk' || fail 1 "plan apk manager"
  printf '%s' "$plan_out" | grep -Fq 'postgresql' || fail 1 "plan apk package"
  if printf '%s' "$plan_out" | grep -Fq 'postgresql-server'; then
    fail 1 "apk plan used the RHEL package"
  fi
  plan_out=$(plan_install "$pm_root/with-curl") || fail 1 "with-curl dry-run plan failed"
  if printf '%s' "$plan_out" | grep -F 'plan: would install packages:' | grep -Fq curl; then
    fail 1 "present curl still planned for installation"
  fi
  plan_out=$(plan_install "$pm_root/none") || fail 1 "no-manager dry-run plan failed"
  printf '%s' "$plan_out" | grep -Fq 'no supported package manager' ||
    fail 1 "missing package manager not reported"
  if [ -e "$tmp/plan/etc/database_url" ]; then fail 1 "dry-run wrote database_url"; fi
  if [ -d "$tmp/plan/opt" ] || [ -d "$tmp/plan/etc" ]; then fail 1 "dry-run created install directories"; fi

  # Package installation command shapes go through fake package managers.
  invoke_bin="$tmp/invoke-bin"
  invoke_log="$tmp/invoke.log"
  mkdir -p "$invoke_bin"
  cat >"$invoke_bin/apt-get" <<'EOF'
#!/bin/sh
printf 'apt-get %s\n' "$*" >>"$FAKE_LOG"
exit 0
EOF
  cat >"$invoke_bin/apk" <<'EOF'
#!/bin/sh
printf 'apk %s\n' "$*" >>"$FAKE_LOG"
exit 0
EOF
  chmod 0755 "$invoke_bin/apt-get" "$invoke_bin/apk"
  (
    PATH="$invoke_bin:$PATH"
    FAKE_LOG="$invoke_log"
    export PATH FAKE_LOG
    install_packages apt-get curl postgresql
    install_packages apk postgresql
  ) >/dev/null 2>&1 || fail 1 "fake package installation failed"
  grep -Fq 'apt-get install -y --no-install-recommends curl postgresql' "$invoke_log" ||
    fail 1 "apt-get install command"
  grep -Fq 'apk add --no-cache postgresql' "$invoke_log" || fail 1 "apk add command"

  # Full local-PostgreSQL bootstrap against fake apt/systemctl/su/psql.
  # Every side effect is confined to $tmp.
  sim="$tmp/sim"
  sim_bin="$sim/bin"
  sim_state="$sim/state"
  sim_log="$sim/apt.log"
  mkdir -p "$sim_bin" "$sim_state"
  real_id=$(command -v id)
  {
    printf '#!/bin/sh\n'
    printf 'case "$1" in\n'
    printf '  -u) echo 0 ;;\n'
    printf '  -un) echo root ;;\n'
    printf '  *) exec %s "$@" ;;\n' "$real_id"
    printf 'esac\n'
  } >"$sim_bin/id"
  cat >"$sim_bin/apt-get" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"$FAKE_LOG"
exit 0
EOF
  cat >"$sim_bin/systemctl" <<'EOF'
#!/bin/sh
exit 0
EOF
  cat >"$sim_bin/curl" <<'EOF'
#!/bin/sh
exit 0
EOF
  cat >"$sim_bin/postgres" <<'EOF'
#!/bin/sh
exit 0
EOF
  cat >"$sim_bin/su" <<'EOF'
#!/bin/sh
while [ $# -gt 0 ]; do
  case "$1" in
    -c)
      shift
      exec /bin/sh -c "$1"
      ;;
  esac
  shift
done
exit 1
EOF
  cat >"$sim_bin/psql" <<'EOF'
#!/bin/sh
sql=""
want_sql=0
for arg in "$@"; do
  if [ "$want_sql" -eq 1 ]; then
    sql=$arg
    want_sql=0
    continue
  fi
  case "$arg" in
    -c) want_sql=1 ;;
  esac
done
if [ -z "$sql" ]; then
  sql=$(cat)
fi
case "$sql" in
  *pg_roles*) if [ -f "$FAKE_PG_STATE/role" ]; then printf '1\n'; fi ;;
  *pg_database*) if [ -f "$FAKE_PG_STATE/db" ]; then printf '1\n'; fi ;;
  *"CREATE ROLE"*) printf '%s\n' "$sql" >>"$FAKE_PG_STATE/created"; : >"$FAKE_PG_STATE/role" ;;
  *"CREATE DATABASE"*) printf '%s\n' "$sql" >>"$FAKE_PG_STATE/created"; : >"$FAKE_PG_STATE/db" ;;
esac
exit 0
EOF
  chmod 0755 "$sim_bin"/*

  run_sim_in() {
    sim_path=$1
    sim_state_dir=$2
    shift 2
    PATH="$sim_bin:$PATH" FAKE_LOG="$sim_log" FAKE_PG_STATE="$sim_state_dir" \
      PMP_PG_SERVER_BIN="$sim_bin/postgres" \
      /bin/sh "$0" install --local-binary "$fake1" --local-admin "$fake_admin" \
        --prefix "$sim_path/opt" --etc-dir "$sim_path/etc" --data-dir "$sim_path/data" \
        --log-dir "$sim_path/log" --backup-dir "$sim_path/backup" --user root \
        --no-service --skip-health --skip-db-check --non-interactive "$@"
  }

  run_sim_in "$sim" "$sim_state" >/dev/null 2>&1 || fail 1 "local PostgreSQL bootstrap failed"
  [ -f "$sim/etc/database_url" ] || fail 1 "database_url was not written"
  [ "$(stat -c '%a' "$sim/etc/database_url" 2>/dev/null || echo '')" = "600" ] ||
    fail 1 "database_url mode"
  sim_url=$(cat "$sim/etc/database_url")
  case $sim_url in
    postgres://pmp:*@127.0.0.1:5432/phira_mp_plus) ;;
    *) fail 1 "unexpected database URL: $sim_url" ;;
  esac
  sim_password=${sim_url#postgres://pmp:}
  sim_password=${sim_password%%@*}
  [ ${#sim_password} -eq 48 ] || fail 1 "generated password length"
  case $sim_password in
    *[!0-9a-f]*) fail 1 "generated password is not hex" ;;
  esac
  grep -Fq 'CREATE ROLE pmp' "$sim_state/created" || fail 1 "role was not created"
  grep -Fq 'CREATE DATABASE phira_mp_plus' "$sim_state/created" ||
    fail 1 "database was not created"
  [ ! -s "$sim_log" ] || fail 1 "package steps ran despite present dependencies"

  # Re-running must reuse the password file and existing role/database.
  # Drop the rendered config so the installer must consult database_url.
  rm -f "$sim/etc/server_config.yml"
  run_sim_in "$sim" "$sim_state" >/dev/null 2>&1 || fail 1 "repeat local PostgreSQL bootstrap failed"
  [ "$(cat "$sim/etc/database_url")" = "$sim_url" ] || fail 1 "reused database URL changed"
  [ "$(grep -c 'CREATE ROLE pmp' "$sim_state/created")" = "1" ] ||
    fail 1 "existing role was recreated"

  # A readable URL is reused as-is when the role already exists even if its
  # password needs URL escaping (no password parsing is required).
  escaped_url='postgres://pmp:p%40ss@127.0.0.1:5432/phira_mp_plus'
  printf '%s\n' "$escaped_url" >"$sim/etc/database_url"
  chmod 0600 "$sim/etc/database_url"
  rm -f "$sim/etc/server_config.yml"
  run_sim_in "$sim" "$sim_state" >/dev/null 2>&1 || fail 1 "escaped URL reuse failed"
  [ "$(cat "$sim/etc/database_url")" = "$escaped_url" ] || fail 1 "escaped database URL was not reused"

  # An existing role without a readable password file must fail closed (5).
  rm -f "$sim/etc/server_config.yml" "$sim/etc/database_url"
  dep_status=0
  run_sim_in "$sim" "$sim_state" >"$tmp/existing-role.out" 2>&1 || dep_status=$?
  [ "$dep_status" -eq 5 ] || fail 1 "existing role without password file exited $dep_status (want 5)"
  grep -Fq 'already exists' "$tmp/existing-role.out" || fail 1 "missing existing-role guidance"
  [ ! -e "$sim/etc/database_url" ] || fail 1 "password file was recreated for an existing role"

  # The database-only variant must fail closed as well.
  rm -f "$sim_state/role"
  dep_status=0
  run_sim_in "$sim" "$sim_state" >"$tmp/existing-db.out" 2>&1 || dep_status=$?
  [ "$dep_status" -eq 5 ] || fail 1 "existing database without password file exited $dep_status (want 5)"
  grep -Fq 'already exists' "$tmp/existing-db.out" || fail 1 "missing existing-database guidance"
  [ ! -e "$sim/etc/database_url" ] || fail 1 "password file was recreated for an existing database"

  # --no-deps without a URL must fail with exit 5 before touching the system.
  dep_status=0
  run_sim_in "$sim" "$sim_state" --no-deps >"$tmp/no-deps.out" 2>&1 || dep_status=$?
  [ "$dep_status" -eq 5 ] || fail 1 "--no-deps without database URL exited $dep_status (want 5)"
  grep -Fq 'database URL missing' "$tmp/no-deps.out" || fail 1 "missing --no-deps guidance"
  [ ! -e "$sim/etc/database_url" ] || fail 1 "--no-deps wrote database_url"

  # An explicit --db-url must skip local role/database creation.
  sim2="$tmp/sim2"
  sim2_state="$tmp/sim2-state"
  mkdir -p "$sim2_state"
  run_sim_in "$sim2" "$sim2_state" --db-url 'postgres://u:p@127.0.0.1/db' >/dev/null 2>&1 ||
    fail 1 "install with --db-url failed"
  [ ! -e "$sim2_state/role" ] || fail 1 "--db-url created a local role"
  [ ! -e "$sim2_state/db" ] || fail 1 "--db-url created a local database"
  [ ! -e "$sim2/etc/database_url" ] || fail 1 "--db-url wrote a local database_url"

  # Missing root must fail with exit 5 and actionable guidance.
  nonroot_bin="$tmp/nonroot-bin"
  mkdir -p "$nonroot_bin"
  cat >"$nonroot_bin/id" <<'EOF'
#!/bin/sh
case "$1" in
  -u) echo 1000 ;;
  *) echo user ;;
esac
EOF
  chmod 0755 "$nonroot_bin/id"
  dep_status=0
  PATH="$nonroot_bin:$PATH" PMP_PG_SERVER_BIN=/nonexistent \
    /bin/sh "$0" install --local-binary "$fake1" --local-admin "$fake_admin" \
      --prefix "$tmp/nonroot/opt" --etc-dir "$tmp/nonroot/etc" --data-dir "$tmp/nonroot/data" \
      --log-dir "$tmp/nonroot/log" --backup-dir "$tmp/nonroot/backup" --user root \
      --no-service --skip-health --skip-db-check --non-interactive \
      >"$tmp/nonroot.out" 2>&1 || dep_status=$?
  [ "$dep_status" -eq 5 ] || fail 1 "non-root auto dependency setup exited $dep_status (want 5)"
  grep -Fq 'root' "$tmp/nonroot.out" || fail 1 "missing non-root guidance"

  # ── release base URL: PMP_BASE_URL normalization/validation ─────────
  [ "$(normalize_base_url 'https://mirror.example/pmp/')" = 'https://mirror.example/pmp' ] ||
    fail 1 "trailing slash not normalized"
  [ "$(normalize_base_url 'https://mirror.example/pmp///')" = 'https://mirror.example/pmp' ] ||
    fail 1 "multiple trailing slashes not normalized"
  [ "$(normalize_base_url '')" = "$DEFAULT_BASE_URL" ] ||
    fail 1 "empty base URL did not fall back to the default"
  if (normalize_base_url 'http://mirror.example/pmp') >/dev/null 2>&1; then
    fail 1 "http base URL was accepted"
  fi
  if (normalize_base_url 'https://') >/dev/null 2>&1; then
    fail 1 "https:// without a host was accepted"
  fi
  base_status=0
  PMP_BASE_URL='http://mirror.example/pmp' /bin/sh "$0" --dry-run --json --non-interactive \
    >"$tmp/base-http.out" 2>&1 || base_status=$?
  [ "$base_status" -eq 2 ] || fail 1 "http PMP_BASE_URL exited $base_status (want 2)"
  base_plan=$(PMP_BASE_URL='https://mirror.example/pmp/' /bin/sh "$0" --dry-run --json --non-interactive) ||
    fail 1 "https PMP_BASE_URL dry-run failed"
  printf '%s' "$base_plan" | python3 -c \
    'import json,sys; d=json.load(sys.stdin); assert d["base_url"] == "https://mirror.example/pmp", d["base_url"]' 2>/dev/null ||
    fail 1 "normalized base URL missing from plan"
  base_plan=$(PMP_BASE_URL='' /bin/sh "$0" --dry-run --json --non-interactive) ||
    fail 1 "empty PMP_BASE_URL dry-run failed"
  printf '%s' "$base_plan" | python3 -c \
    'import json,sys; d=json.load(sys.stdin); assert d["base_url"].startswith("https://github.com/"), d["base_url"]' 2>/dev/null ||
    fail 1 "empty PMP_BASE_URL did not use GitHub releases"

  # ── Gitee mirror fallback: default base only, version lookup, download ──
  BASE_URL=$DEFAULT_BASE_URL
  configure_fallback_base_url
  [ "$FALLBACK_BASE_URL" = "$GITEE_BASE_URL" ] ||
    fail 1 "default base URL did not enable Gitee fallback"
  BASE_URL='https://mirror.example/pmp'
  configure_fallback_base_url
  [ -z "$FALLBACK_BASE_URL" ] || fail 1 "custom base URL enabled Gitee fallback"
  fakebin="$tmp/fakebin"
  mkdir -p "$fakebin"
  cat >"$fakebin/curl" <<'FAKE_CURL'
#!/bin/sh
out=""
url=""
while [ "$#" -gt 0 ]; do
  case $1 in
    -o) out=$2; shift 2 ;;
    -*) shift ;;
    *) url=$1; shift ;;
  esac
done
case $url in
  *api.github.com*) exit 22 ;;
  *gitee.com/api/v5/repos/*/releases/latest) printf '%s\n' '{"tag_name":"v9.9.9"}'; exit 0 ;;
  *gitee.com/*/releases/download/*) printf 'gitee-payload\n' >"$out"; exit 0 ;;
  *) exit 22 ;;
esac
FAKE_CURL
  chmod 0755 "$fakebin/curl"
  saved_path=$PATH
  saved_base=$BASE_URL
  saved_fallback=$FALLBACK_BASE_URL
  saved_version=$VERSION
  PATH="$fakebin:$PATH"
  BASE_URL=$DEFAULT_BASE_URL
  FALLBACK_BASE_URL=$GITEE_BASE_URL
  VERSION=""
  resolve_version >/dev/null
  [ "$VERSION" = "v9.9.9" ] || fail 1 "Gitee latest-version fallback returned ${VERSION:-nothing}"
  : >"$tmp/gitee-asset"
  fetch "${DEFAULT_BASE_URL}/v9.9.9/pmpd-linux-musl" "$tmp/gitee-asset" >/dev/null
  [ "$(cat "$tmp/gitee-asset")" = "gitee-payload" ] ||
    fail 1 "Gitee download fallback wrote wrong content"
  FALLBACK_BASE_URL=""
  VERSION=""
  fallback_status=0
  ( resolve_version ) >/dev/null 2>&1 || fallback_status=$?
  [ "$fallback_status" -eq 4 ] ||
    fail 1 "resolve_version without fallback exited $fallback_status (want 4)"
  fallback_status=0
  ( fetch "${DEFAULT_BASE_URL}/v9.9.9/pmpd-linux-musl" "$tmp/no-fallback" ) >/dev/null 2>&1 ||
    fallback_status=$?
  [ "$fallback_status" -eq 4 ] ||
    fail 1 "fetch without fallback exited $fallback_status (want 4)"
  PATH=$saved_path
  BASE_URL=$saved_base
  FALLBACK_BASE_URL=$saved_fallback
  VERSION=$saved_version

  # ── release verification: HTTPS download + SHA256SUMS only ──────────
  command -v sha256sum >/dev/null 2>&1 || fail 1 "sha256sum is required for the self-test"
  asset_file="$tmp/asset"
  sums_file="$tmp/SHA256SUMS"
  printf 'release payload\n' >"$asset_file"
  asset_sum=$(sha256sum "$asset_file" | awk '{print $1}')
  printf '%s  %s\n' "$asset_sum" pmpd-linux-musl >"$sums_file"
  verify_artifact "$asset_file" "$sums_file" pmpd-linux-musl >/dev/null ||
    fail 1 "checksum verification rejected a matching asset"
  check_status=0
  ( verify_artifact "$asset_file" "$sums_file" pmp-admin-linux-musl ) >/dev/null 2>&1 || check_status=$?
  [ "$check_status" -eq 4 ] || fail 1 "missing checksum entry exited $check_status (want 4)"
  printf 'tampered payload\n' >"$asset_file"
  check_status=0
  ( verify_artifact "$asset_file" "$sums_file" pmpd-linux-musl ) >/dev/null 2>&1 || check_status=$?
  [ "$check_status" -eq 4 ] || fail 1 "checksum mismatch exited $check_status (want 4)"
  unknown_status=0
  /bin/sh "$0" --unsupported-option --dry-run --non-interactive >/dev/null 2>&1 || unknown_status=$?
  [ "$unknown_status" -eq 2 ] || fail 1 "unknown option was accepted (exit $unknown_status)"

  # ── user-mode lifecycle (fake HOME/non-root/offline) ────────────────
  user_tools="$tmp/user-tools"
  user_tool_log="$tmp/user-tools.log"
  mkdir -p "$user_tools"
  cat >"$user_tools/id" <<EOF
#!/bin/sh
case "\$1" in
  -u) echo 1000 ;;
  -un) echo tester ;;
  *) exec $real_id "\$@" ;;
esac
EOF
  cat >"$user_tools/systemctl" <<'EOF'
#!/bin/sh
printf 'systemctl %s\n' "$*" >>"$USER_TOOL_LOG"
exit 0
EOF
  for fake_pm in apt-get dnf yum apk; do
    cat >"$user_tools/$fake_pm" <<'EOF'
#!/bin/sh
printf '%s %s\n' "$(basename "$0")" "$*" >>"$USER_TOOL_LOG"
exit 0
EOF
    chmod 0755 "$user_tools/$fake_pm"
  done
  chmod 0755 "$user_tools/id" "$user_tools/systemctl"

  user_run_github_path=""
  run_user_installer() {
    user_run_home=$1
    user_run_shell=$2
    shift 2
    HOME="$user_run_home" SHELL="$user_run_shell" GITHUB_PATH="$user_run_github_path" \
      PM_DATABASE_URL= PM_DATABASE_URL_FILE= \
      PATH="$user_tools:$PATH" USER_TOOL_LOG="$user_tool_log" \
      PMP_PG_SERVER_BIN=/nonexistent \
      /bin/sh "$0" --user --local-binary "$fake1" --local-client "$fake_client" \
        --local-admin "$fake_admin" \
        --version v1.0.0 --db-url 'postgres://u:p@127.0.0.1/db' --skip-db-check --skip-health \
        --non-interactive "$@"
  }

  user_home="$tmp/user-home"
  mkdir -p "$user_home"
  run_user_installer "$user_home" /bin/bash install >/dev/null ||
    fail 1 "user-mode install failed"
  [ -x "$user_home/.local/bin/pmpd" ] || fail 1 "user-mode server binary missing"
  [ -x "$user_home/.local/bin/pmp" ] || fail 1 "user-mode pmp client missing"
  [ -x "$user_home/.local/bin/pmp-admin" ] || fail 1 "user-mode pmp-admin missing"
  [ -f "$user_home/.config/pmpd/server_config.yml" ] || fail 1 "user-mode config missing"
  [ -d "$user_home/.local/share/pmpd" ] || fail 1 "user-mode data dir missing"
  [ -d "$user_home/.local/state/pmpd/log" ] || fail 1 "user-mode log dir missing"
  [ -d "$user_home/.local/state/pmpd/backups" ] || fail 1 "user-mode backup dir missing"
  [ "$(cat "$user_home/.local/bin/VERSION")" = "1.0.0" ] || fail 1 "user-mode version marker"
  grep -Fq '# pmpd' "$user_home/.bashrc" || fail 1 "bashrc marker missing"
  grep -Fq "$user_home/.local/bin" "$user_home/.bashrc" || fail 1 "bashrc PATH missing"
  [ "$(grep -c '# pmpd' "$user_home/.bashrc")" = "1" ] || fail 1 "bashrc marker duplicated"

  # Second install is idempotent and must not call systemctl/package managers.
  run_user_installer "$user_home" /bin/bash install >/dev/null ||
    fail 1 "repeat user-mode install failed"
  [ "$(grep -c '# pmpd' "$user_home/.bashrc")" = "1" ] ||
    fail 1 "repeat install duplicated the PATH entry"
  [ ! -s "$user_tool_log" ] || fail 1 "user-mode install invoked systemctl or a package manager"

  # Explicit path flags override the --user defaults.
  user_custom="$tmp/user-custom"
  user_home_custom="$tmp/user-home-custom"
  mkdir -p "$user_home_custom"
  run_user_installer "$user_home_custom" /bin/bash install --prefix "$user_custom" >/dev/null ||
    fail 1 "user-mode install with --prefix failed"
  [ -x "$user_custom/bin/pmpd" ] || fail 1 "--prefix was not honored in user mode"

  # Upgrade keeps .bak; rollback restores it; uninstall keeps config by default.
  run_user_installer "$user_home" /bin/bash upgrade --local-binary "$fake2" --version v1.1.0 >/dev/null ||
    fail 1 "user-mode upgrade failed"
  [ "$(cat "$user_home/.local/bin/VERSION")" = "1.1.0" ] || fail 1 "user-mode upgrade version"
  [ -x "$user_home/.local/bin/pmpd.bak" ] || fail 1 "user-mode upgrade kept no .bak"
  run_user_installer "$user_home" /bin/bash rollback >/dev/null || fail 1 "user-mode rollback failed"
  [ "$(cat "$user_home/.local/bin/VERSION")" = "1.0.0" ] || fail 1 "user-mode rollback version"
  run_user_installer "$user_home" /bin/bash doctor >"$tmp/user-doctor.out" ||
    fail 1 "user-mode doctor failed"
  grep -Fq 'mode=user' "$tmp/user-doctor.out" || fail 1 "doctor did not report user mode"
  grep -Fq 'health: skipped' "$tmp/user-doctor.out" || fail 1 "doctor claimed a service health check"
  run_user_installer "$user_home" /bin/bash uninstall >/dev/null || fail 1 "user-mode uninstall failed"
  [ ! -e "$user_home/.local/bin/pmpd" ] || fail 1 "user uninstall kept the binary"
  [ ! -e "$user_home/.local/bin/pmp" ] || fail 1 "user uninstall kept the pmp client"
  [ ! -e "$user_home/.local/bin/pmp-admin" ] || fail 1 "user uninstall kept pmp-admin"
  [ -f "$user_home/.config/pmpd/server_config.yml" ] || fail 1 "user uninstall deleted config"
  [ ! -s "$user_tool_log" ] || fail 1 "user-mode lifecycle invoked systemctl or a package manager"

  # --no-modify-path leaves shell rc files untouched.
  user_home_np="$tmp/user-home-nopath"
  mkdir -p "$user_home_np"
  run_user_installer "$user_home_np" /bin/bash install --no-modify-path >/dev/null ||
    fail 1 "user-mode install with --no-modify-path failed"
  if [ -e "$user_home_np/.bashrc" ] && grep -Fq '# pmpd' "$user_home_np/.bashrc"; then
    fail 1 "--no-modify-path still wrote the shell rc"
  fi

  # GitHub Actions writes $GITHUB_PATH instead of an rc file.
  user_home_gh="$tmp/user-home-gh"
  gh_path_file="$tmp/github-path"
  mkdir -p "$user_home_gh"
  : >"$gh_path_file"
  user_run_github_path=$gh_path_file
  run_user_installer "$user_home_gh" /bin/bash install >/dev/null ||
    fail 1 "user-mode install with GITHUB_PATH failed"
  grep -qxF "$user_home_gh/.local/bin" "$gh_path_file" || fail 1 "GITHUB_PATH entry missing"
  run_user_installer "$user_home_gh" /bin/bash install >/dev/null ||
    fail 1 "repeat user-mode install with GITHUB_PATH failed"
  [ "$(grep -cxF "$user_home_gh/.local/bin" "$gh_path_file")" = "1" ] ||
    fail 1 "GITHUB_PATH entry duplicated"
  grep -Fq '# pmpd' "$user_home_gh/.bashrc" ||
    fail 1 "GITHUB_PATH mode did not also write the shell rc"
  [ "$(grep -c '# pmpd' "$user_home_gh/.bashrc")" = "1" ] ||
    fail 1 "GITHUB_PATH mode duplicated the shell rc entry"
  user_run_github_path=""

  # zsh/fish/sh/ash select their own startup files.
  for shell_spec in zsh:/bin/zsh:.zshrc fish:/usr/bin/fish:.config/fish/config.fish sh:/bin/sh:.profile ash:/bin/ash:.profile; do
    us_name=${shell_spec%%:*}
    us_rest=${shell_spec#*:}
    us_shell=${us_rest%%:*}
    us_rc=${us_rest#*:}
    us_home="$tmp/user-home-$us_name"
    mkdir -p "$us_home"
    run_user_installer "$us_home" "$us_shell" install >/dev/null ||
      fail 1 "user-mode install for $us_name failed"
    grep -Fq '# pmpd' "$us_home/$us_rc" || fail 1 "$us_name rc marker missing"
    grep -Fq "$us_home/.local/bin" "$us_home/$us_rc" || fail 1 "$us_name PATH missing"
  done

  # --user without a database URL fails closed with exit 5.
  user_home_nodb="$tmp/user-home-nodb"
  mkdir -p "$user_home_nodb"
  user_db_status=0
  HOME="$user_home_nodb" SHELL=/bin/bash GITHUB_PATH="" PM_DATABASE_URL= PM_DATABASE_URL_FILE= \
    PATH="$user_tools:$PATH" USER_TOOL_LOG="$user_tool_log" PMP_PG_SERVER_BIN=/nonexistent \
    /bin/sh "$0" install --user --local-binary "$fake1" --local-admin "$fake_admin" \
      --skip-db-check --skip-health --non-interactive \
      >"$tmp/user-nodb.out" 2>&1 || user_db_status=$?
  [ "$user_db_status" -eq 5 ] || fail 1 "--user without database URL exited $user_db_status (want 5)"
  grep -Fq -- '--db-url' "$tmp/user-nodb.out" || fail 1 "missing --user database guidance"
  [ ! -e "$user_home_nodb/.local/bin/pmpd" ] ||
    fail 1 "--user without database URL still installed a binary"

  # CPU baseline probe must warn, not abort, on missing flags.
  printf 'flags : sse4_2 popcnt\n' >"$tmp/cpu-good"
  cpu_baseline_ok "$tmp/cpu-good" || fail 1 "cpu baseline probe rejected known-good flags"
  printf 'flags : sse2\n' >"$tmp/cpu-bad"
  if cpu_baseline_ok "$tmp/cpu-bad"; then fail 1 "cpu baseline probe accepted missing flags"; fi
  cpu_probe_status=0
  cpu_baseline_ok "$tmp/cpu-missing" || cpu_probe_status=$?
  [ "$cpu_probe_status" -eq 2 ] || fail 1 "cpu baseline probe did not report an unreadable file"

  # System mode keeps automatic dependencies and never writes a shell rc.
  system_plan=$(PATH="$pm_root/apt:$PATH" PMP_PG_SERVER_BIN=/nonexistent /bin/sh "$0" install \
    --dry-run --json --non-interactive --prefix "$tmp/system-plan/opt" \
    --etc-dir "$tmp/system-plan/etc" --data-dir "$tmp/system-plan/data" \
    --log-dir "$tmp/system-plan/log" --backup-dir "$tmp/system-plan/backup")
  printf '%s' "$system_plan" | python3 -c \
    'import json,sys; d=json.load(sys.stdin); assert d["mode"] == "system"; assert d["auto_deps"] is True' 2>/dev/null ||
    fail 1 "system-mode plan regressed"

  echo "install.sh self-test: ok"
}

# ── argument parsing ───────────────────────────────────────────────────
while [ $# -gt 0 ]; do
  case $1 in
    --version|--base-url|--local-binary|--local-client|--local-admin|--prefix|--etc-dir|--data-dir|--log-dir|--backup-dir|--service-name|--port|--http-port|--http-bind|--db-url|--db-url-file|--admin-ids|--monitors|--server-name|--log-retention|--shutdown-timeout)
      [ $# -ge 2 ] || fail 2 "missing value for $1" ;;
  esac
  case $1 in
    install|upgrade|rollback|uninstall|doctor|version)
      COMMAND=$1; shift ;;
    --version) VERSION=$2; shift 2 ;;
    --base-url) BASE_URL=$2; shift 2 ;;
    --local-binary) LOCAL_BINARY=$2; shift 2 ;;
    --local-client) LOCAL_CLIENT=$2; shift 2 ;;
    --local-admin) LOCAL_ADMIN=$2; shift 2 ;;
    --prefix) PREFIX=$2; PREFIX_SET=1; shift 2 ;;
    --etc-dir) ETC_DIR=$2; ETC_DIR_SET=1; shift 2 ;;
    --data-dir) DATA_DIR=$2; DATA_DIR_SET=1; shift 2 ;;
    --log-dir) LOG_DIR=$2; LOG_DIR_SET=1; shift 2 ;;
    --backup-dir) BACKUP_DIR=$2; BACKUP_DIR_SET=1; shift 2 ;;
    --user)
      # `--user` alone selects user-mode installation. `--user NAME` keeps the
      # historical system-level service-account meaning (system mode only).
      if [ $# -ge 2 ]; then
        case $2 in
          -*) USER_MODE=1; shift ;;
          install|upgrade|rollback|uninstall|doctor|version) USER_MODE=1; shift ;;
          *) SERVICE_USER=$2; shift 2 ;;
        esac
      else
        USER_MODE=1; shift
      fi
      ;;
    --user=*) SERVICE_USER=${1#--user=}; shift ;;
    --no-modify-path) NO_MODIFY_PATH=1; shift ;;
    --service-name) SERVICE_NAME=$2; shift 2 ;;
    --no-service) NO_SERVICE=1; shift ;;
    --port) PORT=$2; PORT_SET=1; shift 2 ;;
    --http-port) HTTP_PORT=$2; HTTP_PORT_SET=1; shift 2 ;;
    --http-bind) HTTP_BIND=$2; HTTP_BIND_SET=1; shift 2 ;;
    --db-url) DB_URL=$2; shift 2 ;;
    --db-url-file) DB_URL_FILE=$2; shift 2 ;;
    --no-deps) NO_DEPS=1; shift ;;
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
    --allow-schema-mismatch) ALLOW_SCHEMA_MISMATCH=1; shift ;;
    --purge) PURGE=1; shift ;;
    --self-test) self_test; exit 0 ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; fail 2 "unknown argument: $1" ;;
  esac
done

[ -n "$COMMAND" ] || COMMAND=install

# User-mode defaults apply only when neither the environment nor an explicit
# flag supplied the path; --user never escalates or registers system services.
if [ "$USER_MODE" -eq 1 ]; then
  [ -n "${HOME:-}" ] || fail 3 "--user requires HOME to resolve default directories"
  [ "$PREFIX_SET" -eq 0 ] && [ "$PREFIX_ENV" -eq 0 ] && PREFIX="$HOME/.local"
  [ "$ETC_DIR_SET" -eq 0 ] && [ "$ETC_DIR_ENV" -eq 0 ] && ETC_DIR="$HOME/.config/pmpd"
  [ "$DATA_DIR_SET" -eq 0 ] && [ "$DATA_DIR_ENV" -eq 0 ] && DATA_DIR="$HOME/.local/share/pmpd"
  [ "$LOG_DIR_SET" -eq 0 ] && [ "$LOG_DIR_ENV" -eq 0 ] && LOG_DIR="$HOME/.local/state/pmpd/log"
  [ "$BACKUP_DIR_SET" -eq 0 ] && [ "$BACKUP_DIR_ENV" -eq 0 ] && BACKUP_DIR="$HOME/.local/state/pmpd/backups"
  NO_SERVICE=1
fi
BIN_DIR=$PREFIX
[ "$USER_MODE" -eq 1 ] && BIN_DIR="${PREFIX}/bin"
BASE_URL=$(normalize_base_url "$BASE_URL")
configure_fallback_base_url

INIT=$(detect_init)
[ -n "$BACKEND" ] || BACKEND=$INIT
if [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ]; then
  DB_URL=${PM_DATABASE_URL:-}
  DB_URL_FILE=${PM_DATABASE_URL_FILE:-}
fi
CONFIG_FILE="${ETC_DIR}/server_config.yml"
if [ -r "$CONFIG_FILE" ]; then
  if [ "$HTTP_PORT_SET" -eq 0 ]; then
    cfg_port=$(config_value http_port)
    [ -n "$cfg_port" ] && HTTP_PORT=$cfg_port
  fi
  if [ "$HTTP_BIND_SET" -eq 0 ]; then
    cfg_bind=$(config_value http_bind_address)
    [ -n "$cfg_bind" ] && HTTP_BIND=$cfg_bind
  fi
  if [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ]; then
    cfg_db=$(config_value database_url)
    [ -n "$cfg_db" ] && DB_URL=$cfg_db
  fi
fi
if [ -z "$DB_URL_FILE" ] && [ -z "$DB_URL" ]; then
  if [ "$PRINT_CONFIG" -eq 1 ]; then
    # Preview only: install provisions a generated URL and writes
    # $ETC_DIR/database_url before rendering the real config.
    DB_URL='postgres://pmp@127.0.0.1:5432/phira_mp_plus'
  elif [ "$COMMAND" != "install" ] && [ "$USER_MODE" -eq 0 ]; then
    # Upgrade/rollback/doctor keep the historical local default when no config
    # or flag is present; install instead provisions PostgreSQL or fails 5.
    DB_URL='postgres://pmp@127.0.0.1:5432/phira_mp_plus'
  fi
fi
[ "$NONINTERACTIVE" -eq 0 ] && [ "$JSON" -eq 0 ] && [ ! -t 0 ] && NONINTERACTIVE=1

validate_inputs() {
  valid_port "$PORT"
  valid_http_port "$HTTP_PORT"
  if [ -n "${VERSION:-}" ] && [ "$VERSION" != "latest" ]; then
    valid_tag "$VERSION" || fail 2 "invalid version tag: $VERSION (expected vX.Y.Z)"
  fi
  valid_id_list "$ADMIN_IDS"
  valid_id_list "$MONITORS"
  is_uint "$LOG_RETENTION" || fail 2 "invalid --log-retention"
  is_uint "$SHUTDOWN_TIMEOUT" || fail 2 "invalid --shutdown-timeout"
  if [ "$SHUTDOWN_TIMEOUT" -lt 1 ] || [ "$SHUTDOWN_TIMEOUT" -gt 20 ]; then
    fail 2 "invalid --shutdown-timeout: $SHUTDOWN_TIMEOUT (1-20)"
  fi
}

validate_inputs

if interactive && [ "$PRINT_CONFIG" -eq 0 ] && [ "$DRYRUN" -eq 0 ] && [ "$COMMAND" = "install" ]; then
  say "Phira-mp+ 安装器"
  PREFIX=$(ask "安装目录" "$PREFIX")
  ETC_DIR=$(ask "配置目录" "$ETC_DIR")
  DATA_DIR=$(ask "数据目录" "$DATA_DIR")
  LOG_DIR=$(ask "日志目录" "$LOG_DIR")
  PORT=$(ask "游戏 TCP 端口" "$PORT")
  HTTP_PORT=$(ask "HTTP 端口（0 关闭 HTTP）" "$HTTP_PORT")
  HTTP_BIND=$(ask "HTTP 绑定地址" "$HTTP_BIND")
  DB_URL=$(ask "PostgreSQL URL" "$DB_URL")
  ADMIN_IDS=$(ask "管理员 Phira ID（逗号分隔）" "$ADMIN_IDS")
  SERVER_NAME=$(ask "服务器显示名" "$SERVER_NAME")
  LOG_RETENTION=$(ask "日志保留天数" "$LOG_RETENTION")
  SHUTDOWN_TIMEOUT=$(ask "优雅停机秒数" "$SHUTDOWN_TIMEOUT")
  if ask "启用 GitHub 自动更新？（systemd 托管会自动拒绝自替换，仅自管进程适用；y/N）" "n" | grep -qi '^y'; then
    AUTO_UPDATE=true
  fi
  say "配置整理中，少女祈祷中…"
fi

validate_inputs

if [ "$PRINT_CONFIG" -eq 1 ]; then
  if [ "$JSON" -eq 1 ]; then
    printf '{"status":"ok","command":"print-config","config":"%s"}\n' "$(render_config | sed -e ':a' -e 'N' -e '$!ba' -e 's/\\/\\\\/g' -e 's/"/\\"/g' -e 's/\n/\\n/g')"
  else
    render_config
  fi
  exit 0
fi

if [ "$DRYRUN" -eq 1 ]; then
  if [ "$JSON" -eq 0 ] && [ "$COMMAND" = "install" ]; then
    if [ "$USER_MODE" -eq 1 ]; then
      say "plan: user-mode install (no root, no systemd, no package installation)"
      if [ -z "$DB_URL" ] && [ -z "$DB_URL_FILE" ]; then
        say "plan: --user without --db-url/--db-url-file would fail with exit 5"
      else
        say "plan: external database configured (no local PostgreSQL provisioning)"
      fi
    else
      print_dependency_plan
    fi
  fi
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

if [ "$JSON" -eq 1 ] && [ "$NO_FINAL_JSON" -eq 0 ]; then
  printf '{"status":"ok","command":"%s","version":"%s"}\n' "$COMMAND" "$(json_escape "${VERSION:-$INSTALLED_VERSION}")"
else
  say "done: $COMMAND"
fi
