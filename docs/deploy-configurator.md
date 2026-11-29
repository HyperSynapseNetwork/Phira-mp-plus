# Interactive deployment configurator (`install.sh`)

`install.sh` writes a reviewable `server_config.yml` (and optionally a
systemd unit) for a single-node Phira-mp+ deployment. It never touches
PostgreSQL itself: the server applies migrations on first start.

```bash
# interactive: prompts for every option, showing the default
./install.sh

# review the YAML without writing anything
./install.sh --print-config --non-interactive --port 12346

# unattended install with a systemd unit
sudo ./install.sh --non-interactive \
  --dir /opt/phira-mp-plus \
  --port 12346 --http-port 12347 --http-bind 127.0.0.1 \
  --db-url 'postgres://pmp@127.0.0.1/phira_mp_plus' \
  --admin-ids 10001,10002 \
  --log-retention 7 --shutdown-timeout 20 \
  --systemd --force
```

## Options

| Option | Default | Meaning / generated key |
|---|---|---|
| `--dir PATH` | `/opt/phira-mp-plus` | Where `server_config.yml`, `data/`, `plugins/` and `log/` live. |
| `--port N` | `12346` | Game TCP port.→ `port` |
| `--http-port N` | `12347` | HTTP/admin port; `0` disables HTTP.→ `http_port` |
| `--http-bind ADDR` | `127.0.0.1` | HTTP bind address. Keep loopback unless a reverse proxy fronts it.→ `http_bind_address` |
| `--db-url URL` | `postgres://pmp@127.0.0.1/phira_mp_plus` | PostgreSQL DSN (`postgres://` or `postgresql://`).→ `database_url` |
| `--admin-ids LIST` | empty | Comma-separated Phira IDs with admin rights.→ `admin_phira_ids` |
| `--monitors LIST` | empty | Comma-separated monitor user IDs.→ `monitors` |
| `--server-name NAME` | `Phira-mp+` | Display name.→ `server_name` |
| `--cli` / `--no-cli` | enabled | Management console.→ `cli_enabled` |
| `--log-retention N` | `7` | Days of log files retained.→ `log_retention_days` |
| `--shutdown-timeout N` | `20` | Graceful drain budget; keep the service manager stop timeout at 30s.→ `graceful_shutdown_timeout_secs` |
| `--auto-update` / `--no-auto-update` | disabled | GitHub auto-update.→ `auto_update.enabled` |
| `--systemd` | off | Write `phira-mp-plus.service` into `DIR`. |
| `--non-interactive` | off | Never prompt; invalid input fails instead of waiting. |
| `--print-config` | off | Print YAML to stdout and write nothing. |
| `--force` | off | Overwrite existing `server_config.yml`/unit. |
| `--self-test` | — | Run the built-in validation/normalization checks (used by CI). |
| `-h`, `--help` | — | Full flag reference. |

## Generated table_retention

The generated file contains an empty `table_retention: {}` plus commented
examples. Per-table pruning uses `days` or `max_rows`:

```yaml
table_retention:
  mp_events:  { days: 30 }
  mp_touches: { days: 7 }
  mp_judges:  { days: 7 }
```

Tables that are not listed are never pruned automatically.

## Systemd notes

The generated unit is a template: review `User`/`Group` and paths before
installing it into `/etc/systemd/system/`. It deliberately omits
`MemoryDenyWriteExecute` — Wasmtime's Cranelift JIT needs writable executable
pages — and grants write access to `data`, `plugins` and `log`.

## Docker

The installer only generates configuration. For containers use the repository
`Dockerfile`/`docker-compose.yml`; the compose file pins the HTTP port to
loopback, mounts `log/`, sets `stop_grace_period: 30s` and supports
`PM_DATABASE_URL_FILE` for secret files.
