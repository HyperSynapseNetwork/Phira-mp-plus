# Phira-mp+ 插件开发指南

> API 参考和 Capability 映射表见 [对外 API 文档](api.md)（手写概览，以 `wit/phira-plugin.wit` 为准）；逐接口参考见 [插件 API 参考](reference/plugin-api.md)。

## 快速开始

### 前置条件

```bash
rustup target add wasm32-unknown-unknown
cargo install wasm-tools
```

### 创建项目

```bash
cargo new my-plugin --lib
cd my-plugin
```

### Cargo.toml

```toml
[package]
name = "my-plugin"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
phira-plugin-sdk = { path = "../phira-plugin-sdk" }
serde_json = "1.0"
wit-bindgen = "0.57"
```

### 下载 SDK

```bash
wget https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/latest/download/phira-plugin-sdk.tar.gz
tar xzf phira-plugin-sdk.tar.gz
# 解压后得到 phira-plugin-sdk/ 和 wit/
```

### 编写插件

```rust
// src/lib.rs
// `wit_bindgen!` 生成 `Guest` trait、`export!` 宏与 `phira::plugin` 模块；
// 插件实现 `Guest`，再用 `export!` 导出。
phira_plugin_sdk::wit_bindgen!("phira-plugin-v3");
export!(MyPlugin);

use serde_json::{json, Value};
use crate::phira::plugin::phira_host;

struct MyPlugin;

fn host_api(method: &str, args: &[Value]) -> Result<Value, String> {
    let wit_args: Vec<JsonValue> = args.iter().map(json_value_to_wit).collect();
    match phira_host::api_call(method, &wit_args) {
        ApiResult::Ok(value) => Ok(wit_json_to_serde(&value)),
        ApiResult::Error(e) => Err(e),
    }
}

impl Guest for MyPlugin {
    fn init() -> Result<(), String> {
        Ok(())
    }

    fn get_info() -> PluginInfo {
        PluginInfo {
            name: "my-plugin".to_string(),
            version: "0.1.0".to_string(),
            author: "your-name".to_string(),
            description: "My plugin".to_string(),
        }
    }

    fn cleanup() {}
    fn on_event(_event: PluginEvent) -> Result<bool, String> { Ok(false) }
    fn on_api(method: String, args: Vec<JsonValue>) -> ApiResult {
        ApiResult::Ok(JsonValue::Null)
    }
}
```

> 该示例省略了 `json_value_to_wit` / `wit_json_to_serde` 等 JSON 转换辅助函数；
> 可直接编译的完整实现（含 helper）见
> `phira-mp-plus-server/tests/test-plugin/src/lib.rs`。

### 构建

```bash
cargo build --target wasm32-unknown-unknown --release
wasm-tools component new \
  target/wasm32-unknown-unknown/release/my_plugin.wasm \
  -o target/wasm32-unknown-unknown/release/my_plugin.component.wasm
```

### 部署

```bash
cp target/wasm32-unknown-unknown/release/my_plugin.component.wasm \
   /path/to/phira-mp-plus/plugins/my-plugin.wasm
```

manifest 若已内嵌为 wasm custom section `pmp-manifest`，无需再复制 manifest 文件；否则需同时放置同级 `<stem>.manifest.json`（或旧 `<stem>.capabilities.json` sidecar），详见下文「Manifest 与 Capabilities」。

启动服务器后插件自动加载。用 `pmp exec "plugin list"`（或 `pmp attach --write` 后输入 `plugin list`）确认。

---


## Capability 清单

宿主从 `phira-mp-plus-server/src/capabilities/mod.rs` 的**单一能力表**读取可声明能力、敏感标记、默认授予与 WIT/api-call 方法映射；内嵌 manifest、同级 manifest 文件与旧 sidecar 都按同一张表校验。推荐在 manifest v2 里声明所需能力并把它内嵌进 wasm 的 `pmp-manifest` custom section（也可以放在同级 `plugins/my-plugin.manifest.json`，见下文「Manifest 与 Capabilities」）；旧版 sidecar `plugins/my-plugin.capabilities.json` 仍兼容：

```json
// plugins/my-plugin.capabilities.json（旧格式；只在没有内嵌/同级 manifest 时回退读取）
{
  "capabilities": ["state.read", "send", "http"]
}
```

允许值为 `state.read`、`send`、`ext`、`config`、`file.read`、`file.write`、`plugin.call`、`plugin.register`、`http`、`room.manage`、`admin`、`crypto`、`timer`、`tcp`、`room-state`、`handler`。未知值会拒绝加载。`room.manage`、`admin` 和 `http` 等能力必须显式授予；不要用可变的插件显示名称作为授权身份。

没有内嵌/同级 manifest 与 sidecar 时仅获得 `state.read`、`send`、`ext`、`config`、`timer`、`room-state`；其余能力必须显式授予。插件应提交最小 capability 清单，不要依赖默认集合。

`pmp capabilities [--json]` 打印该能力目录；`docs/api.md` 的 Capability 映射表列出每个能力覆盖的 WIT 方法（由 `scripts/check-docs.py` 与单一源做 drift 校验）。

## 资源与超时语义

- 每次 guest 调用有 fuel 预算，线性内存、实例、内存与表数量受 Store limiter 限制。
- 同一插件同时只执行一个 init/event/API 调用；并发请求会快速失败。
- 调用超过 `call_timeout_ms` 后插件会被 quarantine，后续调用被拒绝。
- quarantine 是故障隔离，不是线程强杀。若插件进入任意阻塞宿主函数，进程内运行时无法像独立进程一样强制终止它。
- 完全不可信插件应部署到独立进程/容器，不应只依赖 PMP 进程内沙箱。

## 注册 HTTP 路由

插件通过 `api-call` 注册 HTTP 路由：

```rust
fn init() -> Result<(), String> {
    host_api("http.register_route", &[json!({
        "path": "/api/hello",
        "method": "GET",
        "plugin": "my-plugin"
    })]);
    Ok(())
}
```

可选的 `method` 字段把路由限定为单个 HTTP 方法（如 `GET`、`POST`）；省略时匹配所有方法。同一路径可以为不同方法分别注册处理器，方法限定路由优先于未限定路由。重复注册同一 `(路径, 方法)` 会替换旧处理器。宿主始终使用调用插件的真实名称作为归属，`plugin` 字段不能冒充其他插件。

插件被卸载（从插件注册表移除）时，宿主会自动注销该插件注册的全部 HTTP 路由与 SSE 端点，无需插件手动清理。

请求到来时，宿主调用 `on_api(method, args)`：

```rust
fn on_api(method: String, args: Vec<JsonValue>) -> ApiResult {
    match method.as_str() {
        "/api/hello" => ApiResult::Ok(json_value_to_wit(&json!({"msg": "hello"}))),
        "/api/greet/:name" => {
            let name = args.get(0).and_then(|v| match v { JsonValue::Text(s) => Some(s.clone()), _ => None })
                .unwrap_or("world".to_string());
            ApiResult::Ok(json_value_to_wit(&json!({"greeting": format!("hello {name}")})))
        }
        _ => ApiResult::Error("unknown route".to_string()),
    }
}
```

## 注册 SSE 事件流

插件可以通过 `sse.register_stream` 注册 SSE（Server-Sent Events）端点。宿主自动为每个注册的流创建 HTTP 路由，客户端连接后事件会通过插件的 `on_api("sse:translate", …)` 翻译后推送：

```rust
fn init() -> Result<(), String> {
    host_api("sse.register_stream", &[json!({
        "path": "/api/rooms/listen",
        "plugin": "my-plugin",
        "event_types": ["create_room", "join_room", "leave_room", "start_round"],
    })]);
    Ok(())
}
```

注册后，客户端可连接 `GET /api/rooms/listen` 接收 SSE 事件。宿主收到每个 `MpEvent` 后调用插件 `on_api("sse:translate", &[json!({"event_type": ..., "data": ...})])`，插件返回翻译后的事件对象（或 `null` 跳过该事件）。
`event_types` 会在调用插件前由宿主执行过滤；空数组表示接收全部事件。内置房间事件名称为 `create_room`、`update_room`、`join_room`、`leave_room`、`start_round`。为兼容旧配置，`CreateRoom`/`RoomCreate` 等历史写法仍可识别。插件启用或重载后新增的 SSE 路由立即生效，不需要重启 HTTP 服务。

插件 HTTP 路由返回错误时使用 `{"http_status": 4xx|5xx, "error": "..."}`；宿主会映射真实状态码。认证统计可用 `auth.unique_visitor_count` / `auth.total_visit_count`（需要 `state.read`）。

路由路径中支持 `:param`、`<param>`、`{param}` 参数占位符。路径缺少开头 `/` 时宿主会自动补全；重复注册同一 `(路径, 方法)` 会替换原处理器，同一路径的不同方法互不覆盖。普通 HTTP 路由与 SSE 路由均可在插件重载后即时生效，插件卸载时自动注销。

---

## SSE 翻译回调

宿主维护长连接，并通过 `on_api` 回调插件翻译事件。

```rust
fn init() -> Result<(), String> {
    host_api("sse.register_stream", &[json!({
        "path": "/api/events/rooms",
        "plugin": "my-plugin",
        "event_types": ["create_room", "join_room", "leave_room"],
    })]);
    Ok(())
}
```

事件发生时，宿主调用 `on_api("sse:translate", &[event_json])`：

```rust
fn on_api(method: String, args: Vec<JsonValue>) -> ApiResult {
    match method.as_str() {
        "sse:translate" => {
            let obj = wit_json_to_serde(&args[0]).as_object().cloned().unwrap_or_default();
            let raw_type = obj.get("event_type").and_then(|v| v.as_str()).unwrap_or("");
            let raw_data: Value = obj.get("data")
                .and_then(|v| v.as_str())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(json!({}));
            let translated = match raw_type {
                "join_room" => json!({"type": "join_room", "room": raw_data.get("room"), "user": raw_data.get("user")}),
                _ => json!(null), // null = 跳过此事件
            };
            ApiResult::Ok(json_value_to_wit(&translated))
        }
        _ => ApiResult::Error("unknown route".to_string()),
    }
}
```

**注意**：SSE 是长连接，插件本身不处理 HTTP 流式响应。宿主负责连接管理，插件只负责事件翻译。`on_api` 返回 `null` 时宿主跳过该事件不发送。

---

## WIT ABI 参考

ABI：`abi-wit-v3`。插件使用 WIT 接口与宿主通信。定义文件：`wit/phira-plugin.wit`，World：`phira-plugin-v3`。

### 插件导出（需实现）

| 函数 | 签名 | 说明 |
|------|------|------|
| `init` | `func() -> result<_, string>` | 初始化，返回 ok/error |
| `get-info` | `func() -> plugin-info` | 元数据（名称/版本/作者/描述） |
| `cleanup` | `func()` | 卸载时清理 |
| `on-event` | `func(event: plugin-event) -> result<bool, string>` | 事件处理 |
| `on-api` | `func(method: string, args: list<json-value>) -> api-result` | API 调用入口 |

### 宿主导入（16 个接口，72 个宿主函数）

#### phira-host

| 函数 | 说明 |
|------|------|
| `log(level, message)` | 日志 |
| `generate-uuid()` | UUID v4 |
| `current-time-ms()` | Unix 毫秒 |
| `api-call(method, args)` | 通用查询 |
| `send-chat(user-id, message)` | 聊天消息 |
| `http-request(url, method, headers, body)` | 沙箱 HTTP 请求 |

#### phira-query

`get-user` / `get-room` / `list-rooms` / `list-online-users` / `is-user-online` / `get-user-extra` / `set-user-extra` / `get-room-extra`

#### phira-room-mgmt

`create-empty-room` / `kick-from-room` / `transfer-host` / `set-host` / `set-room-lock` / `set-room-hidden` / `set-room-tournament` / `set-room-live` / `close-room` / `set-room-phira-api-endpoint`

#### phira-user-mgmt / phira-messaging / phira-persistence / phira-admin / phira-config / phira-crypto / phira-timer / phira-tcp / phira-room-state / phira-handler / phira-runtime

全部 72 个函数的详细签名见 [WIT 定义文件](https://github.com/HyperSynapseNetwork/Phira-mp-plus/blob/main/wit/phira-plugin.wit)。

---

## 参考插件

历史兼容示例（非通用契约）：[HSNPhira-v2-PMP-plugin](https://github.com/FireflyF09/HSNPhira-v2-PMP-plugin)。

---

## 参考

### 生命周期

PMP 插件状态机：`加载 → 验证 → 启用 → 运行 → 禁用 → 移除`

**加载**：启动时扫描 `plugins_dir/*.wasm`，`pmp exec "plugin reload"`（或 attach 后输入 `plugin reload`）手动重载。

**资源限制**：

| 限制 | 默认值 | 说明 |
|------|--------|------|
| 燃料 | 10,000,000 | 每次调用消耗，耗尽后 trap |
| 内存 | 64 MB | 线性内存上限 |
| 超时 | 2000 ms | 同步调用超时 |
| 并发 | 8 | 同事件内最大并行插件数 |

**故障隔离 (Quarantine)**：连续超时或 trap 后进入隔离状态，不再接收新事件。

### Manifest 与 Capabilities

插件用 **manifest v2** 声明身份与能力。同一份 JSON 文档有两种交付方式（推荐内嵌）：

- **内嵌到 wasm**：把 manifest JSON 作为顶层 custom section `pmp-manifest` 追加到 `.wasm` / component 二进制末尾；manifest 随 `plugin update` 校验的 wasm 字节一起分发，不需要额外文件。
- **同级文件**：在 `<stem>.wasm` 同目录放置 `<stem>.manifest.json`。

```json
{
  "schema_version": 2,
  "name": "my-plugin",
  "version": "1.0.0",
  "api_version": 3,
  "author": "…",
  "description": "…",
  "capabilities": ["state.read", "send", "http"]
}
```

| 字段 | 必填 | 说明 |
|---|---|---|
| `schema_version` | 是 | 必须为 `2`；其他版本拒绝加载 |
| `name` | 是 | 稳定插件名（1–128 字符，字母/数字/`_`/`-`/`.`） |
| `version` | 是 | SemVer（`major.minor.patch`，可带 `-pre`/`+build`） |
| `api_version` | 是 | 必须为 `3`（WIT ABI v3） |
| `author` / `description` | 否 | 展示信息 |
| `entry` | 否 | 入口 `.wasm` 文件名；同级 manifest 缺省由 manifest 文件 stem 推导。内嵌 manifest 绑定在 wasm 字节内，`entry` 可省略；若填写仍按 schema 校验，但不要求与安装后的文件名一致 |
| `capabilities` | 否 | 请求的能力名数组；空/缺省 = 仅默认授予；重复或未知能力拒绝加载 |
| `update.repository` | 否 | `owner/repo` 形式的更新来源（当前只做格式校验；`plugin update` 只支持本地文件） |

能力声明解析顺序：**wasm 内嵌 `pmp-manifest` custom section → 同级 `<stem>.manifest.json` → 旧版 `<stem>.capabilities.json` sidecar → 默认授予**（`state.read`、`send`、`ext`、`config`、`timer`、`room-state`）。

- 内嵌 manifest 与同级 manifest、旧 sidecar 同时存在时以**内嵌为准**；`plugin update --manifest <json>` 显式指定的 manifest 会覆盖同级 `<stem>.manifest.json`，但同样不会覆盖内嵌声明（内嵌声明随已校验的 wasm 字节一起分发）。
- 内嵌 section 损坏（section 表截断/超长、非法 UTF-8、非法 JSON、schema/api 版本不符、未知或重复能力）会**直接拒绝加载或更新**，不会静默回退到同级文件。解析器只扫描顶层 section 表，非 `pmp-manifest` 的 custom section（如 `component-name`、`producers`）会被忽略；同一个二进制里出现多个 `pmp-manifest` section 也会被拒绝。
- 同级 manifest 存在时以 manifest 为准；sidecar 继续兼容旧插件。HTTP、TCP、文件、加密、handler、插件调用、房间管理和管理员能力必须显式授予。**动态**能力请求（`request-capability`）默认拒绝（并且需要 `handler` 能力）。

#### 内嵌 manifest（`pmp-manifest` custom section）

`pmp-manifest` section 的内容就是与 `<stem>.manifest.json` 完全相同的 UTF-8 JSON 文档；section 编码为 `0x00`（custom section id）+ LEB128(section 剩余长度) + LEB128(name 长度) + `pmp-manifest` + manifest JSON（其中 section 剩余长度 = name 长度字段 + name + manifest JSON 的总字节数）。核心 wasm module 与 component 二进制都支持，追加在二进制末尾即可。可在构建后用一个小脚本完成内嵌：

```python
#!/usr/bin/env python3
"""Append a pmp-manifest custom section to a wasm module or component."""
import sys


def leb128(value: int) -> bytes:
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            byte |= 0x80
        out.append(byte)
        if not value:
            return bytes(out)


def append_manifest(wasm_path: str, manifest_path: str, out_path: str) -> None:
    with open(wasm_path, "rb") as handle:
        wasm = handle.read()
    if wasm[:4] != b"\0asm":
        raise SystemExit(f"{wasm_path}: not a WebAssembly binary")
    with open(manifest_path, "rb") as handle:
        payload = handle.read()
    name = b"pmp-manifest"
    body = leb128(len(name)) + name + payload
    section = b"\x00" + leb128(len(body)) + body
    with open(out_path, "wb") as handle:
        handle.write(wasm + section)


if __name__ == "__main__":
    append_manifest(sys.argv[1], sys.argv[2], sys.argv[3])
```

把脚本保存为 `embed_manifest.py` 后：

```bash
python3 embed_manifest.py my_plugin.component.wasm my_plugin.manifest.json embedded.wasm
```

发布时应**先内嵌 manifest、再计算 `plugin update --sha256` 使用的摘要**，保证摘要覆盖内嵌后的字节（追加 custom section 会改变 wasm 的 SHA-256）。

**更新、审批与回滚**：

- `plugin update <name> --file <wasm> --sha256 <hex> [--manifest <json>]`：从本地文件安装更新并校验 SHA-256。资产 wasm 可内嵌 `pmp-manifest`（优先于同级 manifest 与 `--manifest`）；若新版本**新增敏感能力**，更新进入待审批：**旧版本继续服务**，`plugin list` / `plugin info` 展示待审批版本；`plugin approve <name>` 批准并切换，`plugin reject <name>` 丢弃待审批更新。安装带内嵌 manifest 的版本时不会写入同级 manifest，并会清理旧的 `<stem>.manifest.json` / `<stem>.capabilities.json`。
- 应用更新/回滚前保留当前版本备份（最多保留最近 3 个版本）；`plugin versions <name>` 查看当前/待审批/备份版本，`plugin rollback <name>` 回滚到上一个备份版本。
- 插件 API/事件调用按插件实例串行执行，不支持配置并发上限；`max_concurrent_calls` 不会被读取，设置它没有任何效果。

### 构建与部署

```bash
cargo build --target wasm32-unknown-unknown --release
wasm-tools component new \
  target/wasm32-unknown-unknown/release/my_plugin.wasm \
  -o my_plugin.component.wasm
# 推荐：把 manifest v2 内嵌为 wasm custom section `pmp-manifest`（脚本见上文）
python3 embed_manifest.py \
  my_plugin.component.wasm my_plugin.manifest.json my_plugin.component.wasm
cp my_plugin.component.wasm plugins/my-plugin.wasm
# 替代做法：manifest 与 wasm 同级存放，文件名与 wasm 的 stem 保持一致
# cp my_plugin.manifest.json plugins/my-plugin.manifest.json
# 旧插件仍可放 my-plugin.capabilities.json（仅在没有内嵌/同级 manifest 时回退读取）
```

热加载：`plugin reload`

### 插件配置

服务器可通过 `server_config.yml` 为插件提供全局配置：

```yaml
wasm_runtime:
  max_memory_mb: 64
  fuel_per_call: 10000000
  http_timeout_secs: 10
  max_http_response_bytes: 2097152
  event_queue_capacity: 2048
```

插件内通过 API 读取配置：

```rust
let config = self.api_call("config.get".into(), vec![json!("my_key")]);
```

### 插件管理命令

经 `pmp exec "<命令>"`（或 `pmp attach --write` 的控制台输入）执行，例如 `pmp exec "plugin list"`：

```bash
plugin list                    # 列出所有插件
plugin info <name>             # 查看插件详情
plugin enable <name>           # 启用
plugin disable <name>          # 禁用
plugin reload                  # 重载全部插件
plugin remove <name>           # 卸载并删除插件文件与扩展数据
plugin remove <name> -y        # 跳过交互确认
```

`plugin remove` 会删除插件文件与扩展数据；`-y` 供非交互调用。

### SDK Cookbook

SDK 宏路径：`phira_plugin_sdk::wit_bindgen!("phira-plugin-v3")`

```rust
// 原生 SDK 用法（在 PMP 仓库外开发时）
wit_bindgen::generate!({
    path: "path/to/wit/phira-plugin.wit",
    world: "phira-plugin-v3",
});
```

完整 host API 列表见 [WIT 定义文件](https://github.com/HyperSynapseNetwork/Phira-mp-plus/blob/main/wit/phira-plugin.wit)。

---

# 插件示例


## 欢迎插件

当玩家加入房间时发送系统消息：

```rust
fn on_event(&mut self, event: PluginEvent) -> Result<bool, String> {
    match event {
        PluginEvent::RoomJoin(info) => {
            let msg = format!("欢迎 {} 加入房间！", info.user_id);
            self.api_call("send".into(), vec![
                json!(0),    // user_id = 0 (system)
                json!(msg),
            ]);
            Ok(true)
        }
        _ => Ok(false),
    }
}
```

## 游玩时间追踪

通过 `ext`（扩展 KV 存储）跨会话累加游玩时间：

```rust
fn on_api(&mut self, method: String, args: Vec<JsonValue>) -> ApiResult {
    match method.as_str() {
        "playtime.get" => {
            let uid = args[0].as_i64().unwrap_or(0);
            let key = format!("playtime:{}", uid);
            let data = self.api_call("ext.get".into(), vec![json!(key)]);
            ApiResult::Ok(data)
        }
        _ => ApiResult::Error("unknown method".into()),
    }
}
```

## 轮次结果输出

游戏结束后将结果写入文件：

```rust
fn on_event(&mut self, event: PluginEvent) -> Result<bool, String> {
    if let PluginEvent::RoundComplete(info) = event {
        let filename = format!("round_{}.json", info.round_id);
        let content = serde_json::to_string(&info).unwrap_or_default();
        self.api_call("file.write".into(), vec![
            json!(filename),
            json!(content),
        ]);
    }
    Ok(false)
}
```

## 房间信息 Web API

注册 `/api/rooms/info` 端点返回房间状态：

```rust
fn init(&mut self) -> Result<(), String> {
    self.register_route("GET", "/api/rooms/info")?;
    Ok(())
}

fn on_api(&mut self, method: String, _args: Vec<JsonValue>) -> ApiResult {
    if method == "room_info" {
        let info = self.api_call("get_room_info".into(), vec![]);
        return ApiResult::Ok(info);
    }
    ApiResult::Error("not found".into())
}
```

## 玩家触控追踪

通过 `player_touches` 事件追踪实时触控数据：

```rust
fn on_event(&mut self, event: PluginEvent) -> Result<bool, String> {
    if let PluginEvent::PlayerTouches(info) = event {
        let total = info.data.len();
        println!("玩家 {} 发送了 {} 个触控点", info.user_id, total);
    }
    Ok(false)
}
```

> 历史兼容示例（非通用契约）：[HSNPhira-v2-PMP-plugin](https://github.com/FireflyF09/HSNPhira-v2-PMP-plugin)
