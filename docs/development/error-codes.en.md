# Error Codes & CLI Reference

## Exit Codes

| Code | Meaning | When |
|------|---------|------|
| `0` | Success | Normal shutdown |
| `1` | Runtime error | Startup failure, PostgreSQL init failure, invalid config, incomplete persistence |
| `2` | Usage error | Invalid CLI arguments |
| `10` | Restart requested | Auto-update applied; supervisor should restart the binary |
| `130` | Forced interrupt | Second SIGINT during shutdown |
| `101` | Panic | Unrecoverable internal error |

## CLI Command Reference

### Core Commands

| Command | Description |
|---------|-------------|
| `help [cmd]` | Show help for command or group |
| `exit` | Shut down server |
| `version [--json]` | Show server version / six-axis version info |
| `check-config` | Validate loaded config with redacted output |

### Room Management

| Command | Description |
|---------|-------------|
| `rooms` | List active rooms |
| `room info <id>` | Show room details |
| `room close <id>` | Force-close a room |
| `room kick <id> <user>` | Kick user from room |
| `room set <id> lock <true\|false>` | Lock/unlock room |
| `room set <id> cycle <true\|false>` | Toggle auto-cycle |

### Plugin Management

| Command | Description |
|---------|-------------|
| `plugin list` | List loaded plugins |
| `plugin info <name>` | Show plugin metadata |
| `plugin enable <name>` | Enable a disabled plugin |
| `plugin disable <name>` | Disable a plugin |
| `plugin reload` | Reload all plugins |
| `plugin remove <name>` | Delete plugin files + extension data (prompts on a TTY) |
| `plugin remove <name> -y` | Same, without prompting (OpenUDS/automation) |

### Runtime Diagnostics

| Command | Description |
|---------|-------------|
| `runtime` | Print all runtime diagnostic sections at once |

### Operations

| Command | Description |
|---------|-------------|
| `wal inspect` | WAL path and size |
| `dead-letter list [n]` | Show recent dead-letter entries |
| `dead-letter replay` | Re-queue dead-letter events |
| `config reload` | Hot-reload YAML config |

Backups are handled by the standalone `pmp-admin` binary, not the server console:

```bash
pmp-admin backup create [output_dir]
pmp-admin backup verify <path>
pmp-admin backup restore --dry-run <backup_dir>
pmp-admin backup restore <backup_dir> --yes [--overwrite] [--allow-running]
```

### Security

| Command | Description |
|---------|-------------|
| `ban <user_id> <reason>` | Ban a user |
| `unban <user_id>` | Unban a user |
| `banlist` | List banned users |

## Error Message Format

```
  ✗ <error description>
  ◆ <info message>
  ✓ <success message>
  ○ <neutral/status message>
```
