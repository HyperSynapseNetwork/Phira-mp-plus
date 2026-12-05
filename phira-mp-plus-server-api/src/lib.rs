//! Phira-mp+ 服务端插件 API
//!
//! 定义插件系统公共接口，打破服务端与插件之间的循环依赖。
//! 服务端和插件都依赖此 crate。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

// ── 事件 ──

/// 插件事件
///
/// 该枚举会随宿主能力扩展而新增变体，因此标记为 `non_exhaustive`；
/// 插件侧匹配事件时需保留通配分支。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum PluginEvent {
    UserConnect {
        user_id: i32,
        user_name: String,
        user_ip: String,
    },
    UserDisconnect {
        user_id: i32,
        user_name: String,
    },
    RoomCreate {
        user_id: i32,
        room_id: String,
    },
    RoomJoin {
        user_id: i32,
        room_id: String,
        is_monitor: bool,
    },
    RoomLeave {
        user_id: i32,
        room_id: String,
    },
    RoomModify {
        user_id: i32,
        room_id: String,
        data: String,
    },
    GameStart {
        user_id: i32,
        room_id: String,
    },
    GameEnd {
        user_id: i32,
        user_name: String,
        room_id: String,
        score: i32,
        accuracy: f32,
        perfect: i32,
        good: i32,
        bad: i32,
        miss: i32,
        max_combo: i32,
        full_combo: bool,
    },
    PlayerTouches {
        user_id: i32,
        room_id: String,
        data: Vec<TouchEventPoint>,
    },
    PlayerJudges {
        user_id: i32,
        room_id: String,
        data: Vec<JudgeEventItem>,
    },
    /// 一轮游戏完成（所有玩家均已提交成绩）
    RoundComplete {
        room_id: String,
        chart_id: i32,
        chart_name: String,
    },
}

impl PluginEvent {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UserConnect { .. } => "user_connect",
            Self::UserDisconnect { .. } => "user_disconnect",
            Self::RoomCreate { .. } => "room_create",
            Self::RoomJoin { .. } => "room_join",
            Self::RoomLeave { .. } => "room_leave",
            Self::RoomModify { .. } => "room_modify",
            Self::GameStart { .. } => "game_start",
            Self::GameEnd { .. } => "game_end",
            Self::PlayerTouches { .. } => "player_touches",
            Self::PlayerJudges { .. } => "player_judges",
            Self::RoundComplete { .. } => "round_complete",
        }
    }
}

/// 单个触摸事件点。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TouchEventPoint {
    pub time: f32,
    pub finger: i8,
    pub x: f32,
    pub y: f32,
}

impl TouchEventPoint {
    pub fn new(time: f32, finger: i8, x: f32, y: f32) -> Self {
        Self { time, finger, x, y }
    }
}

/// 单个判定事件。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct JudgeEventItem {
    pub time: f32,
    pub line_id: u32,
    pub note_id: u32,
    pub judgement: String,
}

impl JudgeEventItem {
    pub fn new(time: f32, line_id: u32, note_id: u32, judgement: String) -> Self {
        Self {
            time,
            line_id,
            note_id,
            judgement,
        }
    }
}

// ── 元数据 ──

/// 插件元数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
}

impl PluginInfo {
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        author: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            author: author.into(),
            description: description.into(),
        }
    }
}

// ── HTTP 路由注册 ──

/// HTTP 处理器：接收 (请求体JSON, 路径参数) → 返回 JSON 或错误
pub type HttpHandler = Arc<
    dyn Fn(Option<serde_json::Value>, Vec<String>) -> Result<serde_json::Value, (u16, String)>
        + Send
        + Sync,
>;

/// HttpHandle 内部 trait（用于类型擦除）
pub trait HttpHandleInner: Send + Sync {
    fn register(&self, path: &str, handler: HttpHandler) -> Result<(), String>;
    /// Register a plugin-backed SSE stream.
    fn register_sse(
        &self,
        path: &str,
        plugin: &str,
        event_types: &[String],
    ) -> Result<(), String>;

    /// Register an HTTP route owned by `plugin`, optionally restricted to a
    /// single HTTP method. The host uses the ownership to revoke the route
    /// when the plugin is unloaded.
    ///
    /// The default implementation keeps older hosts working: it registers the
    /// route without ownership, so it cannot be revoked automatically.
    fn register_with_plugin(
        &self,
        plugin: &str,
        path: &str,
        method: Option<&str>,
        handler: HttpHandler,
    ) -> Result<(), String> {
        let _ = (plugin, method);
        self.register(path, handler)
    }

    /// Remove every HTTP route and SSE stream registered by `plugin`.
    ///
    /// Hosts that do not track ownership may leave the default no-op.
    fn unregister_plugin(&self, plugin: &str) {
        let _ = plugin;
    }
}

/// HTTP 服务器句柄（插件通过它注册路由）
#[derive(Clone)]
#[non_exhaustive]
pub struct HttpHandle {
    inner: Arc<dyn HttpHandleInner>,
}

impl HttpHandle {
    pub fn new(inner: impl HttpHandleInner + 'static) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    pub fn register_route(&self, path: &str, handler: HttpHandler) -> Result<(), String> {
        self.inner.register(path, handler)
    }

    /// Register a route attributed to `plugin`. `method` limits the route to a
    /// single HTTP method (`None` matches every method). The route is removed
    /// automatically when the plugin is unloaded.
    pub fn register_route_for_plugin(
        &self,
        plugin: &str,
        path: &str,
        method: Option<&str>,
        handler: HttpHandler,
    ) -> Result<(), String> {
        self.inner
            .register_with_plugin(plugin, path, method, handler)
    }

    pub fn register_sse_stream(
        &self,
        path: &str,
        plugin: &str,
        event_types: &[String],
    ) -> Result<(), String> {
        self.inner.register_sse(path, plugin, event_types)
    }

    /// Remove every HTTP route and SSE stream registered by `plugin`.
    pub fn unregister_plugin(&self, plugin: &str) {
        self.inner.unregister_plugin(plugin);
    }
}

// ── 插件间 API（WASM 插件互调用） ──

/// 插件 API 处理器：接收方法名和 JSON 参数 → 返回 JSON（异步）
pub type PluginApiHandler = Arc<
    dyn Fn(String, Vec<Value>) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>
        + Send
        + Sync,
>;

// ── 服务端状态查询 ──

/// 服务端状态查询句柄（插件通过它读取房间/用户数据）
#[derive(Clone)]
#[non_exhaustive]
pub struct ServerStateQuery {
    #[allow(clippy::type_complexity)]
    inner: Arc<dyn Fn(&str, &[Value]) -> Result<Value, String> + Send + Sync>,
}

impl ServerStateQuery {
    pub fn new(
        inner: impl Fn(&str, &[Value]) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    /// 调用查询。method: "rooms.list" / "rooms.info" / "rooms.by_user"
    /// 内部在新线程中执行（使用 try_read 自旋，无需 tokio 运行时）。
    ///
    /// 注意：各 handler 内部设有自己的超时保护（压测/查询都有），
    /// 因此外层不做超时限制，以免切断长时间运行的操作。
    pub fn call(&self, method: &str, args: &[Value]) -> Result<Value, String> {
        let inner = self.inner.clone();
        let method = method.to_string();
        let args = args.to_vec();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send((inner)(&method, &args));
        });
        rx.recv().unwrap_or(Err("query timeout".to_string()))
    }
}
