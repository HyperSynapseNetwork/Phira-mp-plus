# 六轴版本

四个代码轴使用 SemVer 2.0.0；`wire_protocol` 是整数协议版本，`db_schema` 是迁移时间戳，二者不使用 SemVer。

| 轴 | 来源 | 规则 |
|---|---|---|
| `server` | `phira-mp-plus-server/Cargo.toml` | SemVer 2.0.0 |
| `plugin_sdk` | `phira-plugin-sdk/Cargo.toml` | 独立 SemVer |
| `server_api` | `phira-mp-plus-server-api/Cargo.toml` | SemVer；公共 API 破坏性变更升 MAJOR |
| `wit_abi` | `wit/phira-plugin.wit` 的 `package phira:plugin@X.Y.Z` | SemVer；兼容范围由 MAJOR.MINOR 决定 |
| `wire_protocol` | `phira-mp-common/src/lib.rs` 的 `PROTOCOL_VERSION` | 整数；当前 v1，破坏性变更才升 |
| `db_schema` | `phira-mp-plus-server/migrations/` 最新时间戳 | 只新增前向迁移，历史迁移不可修改 |

## 版本规则

- 版本号在改动它的 PR 中显式修改，CI 校验源码、`Cargo.lock` 与 `versioning.json` 一致；合并后不再自动 +1 patch。
- 发布：运行 **Bump Version**（默认 `patch`，需要时选 `minor`/`major`），它会提交版本、打 `v<server>` tag 并触发 Release。
- `server`：MAJOR 用于破坏性变更，MINOR 用于新功能，PATCH 用于兼容修复。
- `plugin_sdk` / `server_api` / `wit_abi` 各自独立递增，不跟随 `server`。
- `wire_protocol` 与 `db_schema` 只在协议或迁移发生变化时更新。

```bash
python3 scripts/check-versioning.py --check   # CI 门禁
python3 scripts/check-versioning.py --json
python3 scripts/check-versioning.py --write
python3 scripts/sync-workspace-version.py --package <package> <version>
```

## 运行时读取

- CLI：`version` 或 `version --json`。
- HTTP：`GET /api/version`，无需鉴权。
