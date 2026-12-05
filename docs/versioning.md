# 六轴版本

PMP 的六个产品版本轴相互独立，`versioning.json` 是机器可读清单；`version` 命令与 `GET /api/version` 返回同一份数据。

| 轴 | 来源 | 规则 |
|---|---|---|
| `server` | `phira-mp-plus-server/Cargo.toml` | SemVer 2.0.0 |
| `plugin_sdk` | `phira-plugin-sdk/Cargo.toml` | 独立 SemVer（不随 server 联动） |
| `server_api` | `phira-mp-plus-server-api/Cargo.toml` | SemVer，公共 API 破坏性变更升 MAJOR |
| `wit_abi` | `wit/phira-plugin.wit` 的 `package phira:plugin@X.Y.Z` | MAJOR.MINOR 兼容矩阵，独立于 server |
| `wire_protocol` | `phira-mp-common/src/lib.rs` 的 `PROTOCOL_VERSION` | 当前 v1 冻结，破坏性变更升版本 |
| `db_schema` | `phira-mp-plus-server/migrations/` 最新时间戳 | 只能新增前向迁移，历史迁移不可修改 |

## 校验

```bash
python3 scripts/check-versioning.py --check   # CI 门禁
python3 scripts/check-versioning.py --json    # 机器可读
python3 scripts/check-versioning.py --write   # 同步 versioning.json
```

版本号自动递增（auto-patch）会同时重写 `versioning.json`；PR 的 `check` job 校验六轴一致。

## 运行时读取

- CLI：`version`（人类可读）或 `version --json`（完整清单）。
- HTTP：`GET /api/version` 返回 `versioning.json`，无需鉴权，便于客户端做兼容判断。
