# HTTP / SSE / WebSocket API 参考

> 本页从 [docs/api.md](../api.md) 的总览拆分而来；接口以源码为准（`src/plugin_http.rs` 等）。

> 这些端点只供可信反向代理或受控运维网络使用；生产部署不得直接把该端口开放给不可信客户端。

HTTP API 由 `plugin_http` 提供。

## SSE 事件流

### `GET /api/events`

SSE（Server-Sent Events）实时事件流。连接后推送 `ready` 事件，随后转发所有广播事件。心跳每 15 秒。

## WebSocket

### `GET /api/ws`

WebSocket 实时事件流。与 SSE 相同的事件内容，通过二进制 WebSocket 连接传输。

## 插件 SSE 端点

插件通过 `sse.register_stream` 注册 SSE 事件流后，宿主自动创建对应路由。
连接后推送 `ready` 事件，事件通过对应插件的 `on_api("sse:translate", ...)` 翻译后推送。
插件返回 `null` 的事件会被跳过。`event_types` 为空时接收全部事件，否则宿主会先按事件类型过滤。内置房间事件名为 `create_room`、`update_room`、`join_room`、`leave_room`、`start_round`。插件启用或重载后新增的 SSE 端点即时生效。心跳每 15 秒。

插件被卸载（从插件注册表移除）时，其注册的 SSE 端点会一并注销，之后的请求返回 404。

历史兼容示例（非通用契约）：HSNPhira 插件注册了 `/api/rooms/listen`。

## 插件路由

WASM 插件可在运行时通过 `http.register_route` 动态注册路由。路径缺少前导 `/` 时自动补全；可选的 `method` 字段把路由限定为单个 HTTP 方法（如 `"GET"`、`"POST"`），省略时匹配所有方法。同一路径可按方法注册多个处理器，方法限定路由优先于未限定路由；重复注册同一 `(路径, 方法)` 会替换旧处理器。插件重载后无需重启 HTTP 服务。插件被卸载时，其注册的所有 HTTP 路由会一并注销，之后的请求返回 404。插件注册的路由通过 `/{*path}` 通配符派发。

## 健康探针与可观测端点

- **`GET /health/live`**：存活探针；不访问 PostgreSQL 或持久化 worker，进程存活即返回 200。
- **`GET /health/ready`**：就绪探针；以下任一条件不满足返回 503：supervisor degraded、正在优雅停机、持久化 worker 降级或已关闭、PostgreSQL 探针失败（探针结果缓存 1s）。就绪返回 `{"status":"ready"}`，否则返回 `{"status":"not ready","issues":[...]}`。
- **`GET /api/version`**：六轴版本信息（JSON，对应 `versioning.json`），无需鉴权。
- **`GET /metrics`**：Prometheus 文本格式（`pmp_users_online`、`pmp_rooms_active`、`pmp_sessions_active`、`pmp_shutting_down`）；**仅当 `http_bind_address` 为 loopback（`127.0.0.1` / `::1` / `localhost`）时可用**，绑定对外地址（如 `0.0.0.0`）时返回 404，避免内部指标被意外公开。

---

## 插件状态查询补充

通过 `api-call`（Rust 绑定名 `api_call`）可调用以下认证统计方法（需要 `state.read`）：

| 方法 | 返回 |
|---|---|
| `auth.unique_visitor_count` | 唯一访客数（`mp_users` 行数，整数） |
| `auth.total_visit_count` | 总访问人次（`mp_user_visits` 行数，整数） |

插件 HTTP 路由返回错误时，可返回对象 `{"http_status": 4xx|5xx, "error": "..."}`；
宿主会把 `http_status` 映射为真实 HTTP 状态码，其余 JSON 仍按 200 返回。
