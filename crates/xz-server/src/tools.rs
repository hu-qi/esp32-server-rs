//! 每连接会话状态：设备工具表、mcp 在途调用、iot 状态与能力描述。
//!
//! **每个 WS 连接一个 [`WsSession`]，随连接创建/销毁，禁止跨会话共享**：
//! 工具表来自该设备自己 hello 后的 `iot` / `mcp` 上报，跨设备共享等于把 A 设备的
//! 执行能力暴露给 B 设备的会话（见 Issue #5 边界「不实现跨设备工具共享」）。
//!
//! 本模块只做纯状态编排：不碰 socket、不碰 axum 类型，因此可以单测。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{oneshot, Mutex};
use tracing::{debug, info, warn};
use xz_protocol::iot::{IotCommand, IotDescriptor, IotDownlink, IotUplink};
use xz_protocol::json::{Features, ServerMessage};
use xz_protocol::mcp::{JsonRpc, MCP_TOOLS_CALL_ID_BASE, MCP_TOOLS_LIST_ID};
use xz_provider::{ToolCall, ToolSpec};

/// 工具调用等待设备回执的超时，与上游 `mcp_handler.py` 的默认 30s 对齐。
pub const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// server hello 之后按上游顺序补发的 MCP 初始化帧。
///
/// `initialize` 固定 id=1、`tools/list` 固定 id=2（契约 H4/H5）；设备未声明
/// `features.mcp`（小鸿固件即如此）时返回空，**不得下发任何 mcp 报文**。
pub fn mcp_bootstrap_frames(features: &Features) -> Vec<ServerMessage> {
    if !features.supports_mcp() {
        return Vec::new();
    }
    vec![
        ServerMessage::jsonrpc(JsonRpc::initialize(1)),
        ServerMessage::jsonrpc(JsonRpc::tools_list(MCP_TOOLS_LIST_ID)),
    ]
}

/// 工具名 → 执行路由。白名单校验的唯一入口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolRoute {
    /// 设备 IoT 方法：下行 `iot` 命令，结果取设备随后上报的 `states`。
    Iot { device: String, method: String },
    /// 设备 MCP 工具：下行 `tools/call`，原始工具名保留在设备侧。
    Mcp { name: String },
}

/// 设备声明的 mcp 工具（`tools/list` 的 `result.tools[]` 单项）。
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolDecl {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

impl McpToolDecl {
    pub fn from_value(v: &Value) -> Option<Self> {
        let name = v.get("name").and_then(Value::as_str)?.trim();
        if name.is_empty() {
            return None;
        }
        Some(Self {
            name: name.to_string(),
            description: v
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            input_schema: v
                .get("inputSchema")
                .filter(|s| s.is_object())
                .cloned()
                .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}})),
        })
    }
}

/// 每会话的设备工具表：清洗后的工具名 → 路由，以及供 LLM 使用的 ToolSpec 列表。
#[derive(Debug, Default)]
pub struct DeviceToolTable {
    routes: BTreeMap<String, ToolRoute>,
    specs: Vec<ToolSpec>,
}

impl DeviceToolTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个设备能力描述，返回新增的工具数。
    ///
    /// 只把 `methods` 映射成工具（上游控制类工具 `<device>_<method>`）；`properties`
    /// 仅用于状态校验与初值反推，不单独生成读工具。描述无任何能力时跳过。
    pub fn register_iot(&mut self, descriptor: &IotDescriptor) -> usize {
        if descriptor.name.is_empty() {
            return 0;
        }
        if descriptor.methods.is_empty() {
            return 0;
        }
        let mut added = 0;
        for (method, m) in &descriptor.methods {
            let base = sanitize_tool_name(&format!("{}_{}", descriptor.name, method));
            let name = self.unique_name(base);
            let description = if !m.description.is_empty() {
                m.description.clone()
            } else if !descriptor.description.is_empty() {
                descriptor.description.clone()
            } else {
                format!("{} 的 {}", descriptor.name, method)
            };
            self.routes.insert(
                name.clone(),
                ToolRoute::Iot {
                    device: descriptor.name.clone(),
                    method: method.clone(),
                },
            );
            self.specs.push(ToolSpec {
                name,
                description,
                parameters: m.parameters_schema(),
            });
            added += 1;
        }
        added
    }

    /// 注册一个 mcp 工具。同名冲突时新工具改用后缀名，避免覆盖已有路由。
    pub fn register_mcp(&mut self, tool: &McpToolDecl) {
        let name = self.unique_name(sanitize_tool_name(&tool.name));
        self.routes.insert(
            name.clone(),
            ToolRoute::Mcp {
                name: tool.name.clone(),
            },
        );
        self.specs.push(ToolSpec {
            name,
            description: tool.description.clone(),
            parameters: tool.input_schema.clone(),
        });
    }

    pub fn route(&self, name: &str) -> Option<&ToolRoute> {
        self.routes.get(name)
    }

    /// 供 `Llm::stream(..., tools)` 使用的工具描述。
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.specs.clone()
    }

    pub fn len(&self) -> usize {
        self.specs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    /// 同名冲突时追加 `_2`、`_3`…，保证「LLM 看到的工具名 → 路由」一一对应。
    fn unique_name(&self, base: String) -> String {
        if !self.routes.contains_key(&base) {
            return base;
        }
        let mut i = 2u32;
        loop {
            let candidate = format!("{base}_{i}");
            if !self.routes.contains_key(&candidate) {
                return candidate;
            }
            i += 1;
        }
    }
}

/// 上游 `mcp_client.py:61-68` 的等价清洗：非 `[A-Za-z0-9_]` 一律替换为 `_`，
/// 并保证 OpenAI function name 合法（非空、不以数字开头）。
pub fn sanitize_tool_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 1);
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("tool");
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert_str(0, "tool_");
    }
    out
}

/// 工具调用的执行结果。
#[derive(Debug)]
pub struct ToolExecution {
    /// 需要发往设备的帧（未知工具时为空：不得下发任何成功帧）。
    pub outbound: Vec<ServerMessage>,
    pub outcome: ToolOutcome,
}

#[derive(Debug)]
pub enum ToolOutcome {
    /// 无需设备参与即可确定的结果（例如未知工具错误）。
    Ready(Value),
    /// 等待设备回执（iot states / mcp result）。
    Waiting(PendingToolCall),
}

/// 在途工具调用。超时即失败，不静默成功。
#[derive(Debug)]
pub struct PendingToolCall {
    rx: oneshot::Receiver<Result<Value, String>>,
}

impl PendingToolCall {
    /// 等待设备回执；超时/连接断开都返回 `{"success":false,...}`。
    pub async fn resolve(self, timeout: Duration) -> Value {
        match tokio::time::timeout(timeout, self.rx).await {
            Ok(Ok(Ok(result))) => tool_ok(result),
            Ok(Ok(Err(error))) => tool_error(error),
            Ok(Err(_)) => tool_error("tool call cancelled: connection closed"),
            Err(_) => tool_error(format!("tool call timeout after {}s", timeout.as_secs())),
        }
    }
}

/// 工具成功结果（回填给 LLM 的内部字段，不进入设备下行帧）。
pub fn tool_ok(result: Value) -> Value {
    serde_json::json!({"success": true, "result": result})
}

/// 工具失败结果。
pub fn tool_error(error: impl AsRef<str>) -> Value {
    serde_json::json!({"success": false, "error": error.as_ref()})
}

/// WS 会话状态。生命周期与单条连接绑定。
#[derive(Debug)]
pub struct WsSession {
    pub device_id: String,
    pub session_id: Option<String>,
    /// hello 上报的 features（至少记录 `mcp`，决定是否下发 mcp 报文）。
    pub features: Features,
    pub tools: DeviceToolTable,
    /// 设备已声明的能力描述，按设备名索引（state 校验与初值反推用）。
    pub descriptors: BTreeMap<String, IotDescriptor>,
    /// 设备最近一次上报的状态。
    pub device_states: BTreeMap<String, BTreeMap<String, Value>>,
    /// mcp `tools/call` 在途调用：JSON-RPC id → 等待者。
    pub pending: BTreeMap<u64, oneshot::Sender<Result<Value, String>>>,
    /// iot 命令在途等待：设备名 → 等待者（iot 下行协议没有关联 id，只能按设备名匹配）。
    pub pending_iot: BTreeMap<String, Vec<oneshot::Sender<Result<Value, String>>>>,
    /// 下一个 mcp `tools/call` 的 id，从 3 起自增。
    pub next_call_id: u64,
}

impl WsSession {
    pub fn new(device_id: impl Into<String>) -> Self {
        Self {
            device_id: device_id.into(),
            session_id: None,
            features: Features::default(),
            tools: DeviceToolTable::new(),
            descriptors: BTreeMap::new(),
            device_states: BTreeMap::new(),
            pending: BTreeMap::new(),
            pending_iot: BTreeMap::new(),
            next_call_id: MCP_TOOLS_CALL_ID_BASE,
        }
    }

    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tools.tool_specs()
    }

    /// 处理上行 `iot`：注册能力 → 校验/更新状态 → 唤醒在途 iot 调用。
    pub fn handle_iot_uplink(&mut self, uplink: &IotUplink) {
        if uplink.descriptors.is_none() && uplink.states.is_none() {
            warn!(device_id = %self.device_id, "iot 帧既无 descriptors 也无 states，忽略");
            return;
        }
        for descriptor in uplink.parse_descriptors() {
            if descriptor.name.is_empty() {
                warn!(device_id = %self.device_id, "能力描述缺 name，跳过");
                continue;
            }
            let added = self.tools.register_iot(&descriptor);
            if added == 0 {
                debug!(
                    device_id = %self.device_id,
                    device = %descriptor.name,
                    "能力描述无可执行 methods（或为空），不注册工具"
                );
            } else {
                info!(
                    device_id = %self.device_id,
                    device = %descriptor.name,
                    tools = added,
                    "注册设备 IoT 能力"
                );
            }
            self.descriptors.insert(descriptor.name.clone(), descriptor);
        }

        for state in uplink.parse_states() {
            let Some(descriptor) = self.descriptors.get(&state.name) else {
                warn!(
                    device_id = %self.device_id,
                    device = %state.name,
                    "上报了未声明能力的设备状态，跳过"
                );
                continue;
            };
            let declared = descriptor.derived_properties();
            let mut accepted: BTreeMap<String, Value> = BTreeMap::new();
            for (prop, value) in state.state {
                match declared.get(&prop) {
                    Some(field) if field.accepts(&value) => {
                        accepted.insert(prop, value);
                    }
                    Some(_) => warn!(
                        device_id = %self.device_id,
                        device = %state.name,
                        property = %prop,
                        "状态值类型与描述不符，跳过"
                    ),
                    None => warn!(
                        device_id = %self.device_id,
                        device = %state.name,
                        property = %prop,
                        "状态属性未在描述中声明，跳过"
                    ),
                }
            }
            if accepted.is_empty() {
                continue;
            }
            self.device_states
                .insert(state.name.clone(), accepted.clone());
            if let Some(waiters) = self.pending_iot.remove(&state.name) {
                let payload = serde_json::json!({"name": state.name, "state": accepted});
                for tx in waiters {
                    let _ = tx.send(Ok(payload.clone()));
                }
            }
        }
    }

    /// 处理上行 `mcp`（设备对 JSON-RPC 的响应）。返回需要补发给设备的帧（仅翻页）。
    pub fn handle_mcp_message(&mut self, payload: &Value) -> Vec<ServerMessage> {
        let id = payload.get("id").and_then(Value::as_u64);
        match id {
            Some(1) => {
                let info = &payload["result"]["serverInfo"];
                info!(
                    device_id = %self.device_id,
                    name = info["name"].as_str().unwrap_or(""),
                    version = info["version"].as_str().unwrap_or(""),
                    "设备 MCP 初始化完成"
                );
                Vec::new()
            }
            Some(MCP_TOOLS_LIST_ID) => {
                let tools = payload["result"]["tools"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let mut added = 0usize;
                for tool in &tools {
                    if let Some(decl) = McpToolDecl::from_value(tool) {
                        self.tools.register_mcp(&decl);
                        added += 1;
                    }
                }
                info!(device_id = %self.device_id, tools = added, "设备 MCP 工具列表已注册");
                match payload["result"]["nextCursor"].as_str() {
                    // 上游翻页固定复用 id=2 并带 cursor
                    Some(cursor) if !cursor.is_empty() => vec![ServerMessage::jsonrpc(
                        JsonRpc::tools_list_page(MCP_TOOLS_LIST_ID, cursor),
                    )],
                    _ => Vec::new(),
                }
            }
            Some(call_id) if call_id >= MCP_TOOLS_CALL_ID_BASE => {
                let Some(tx) = self.pending.remove(&call_id) else {
                    warn!(
                        device_id = %self.device_id,
                        id = call_id,
                        "mcp 回执没有匹配的在途调用"
                    );
                    return Vec::new();
                };
                if let Some(error) = payload.get("error") {
                    let _ = tx.send(Err(format!("MCP错误: {error}")));
                } else {
                    let _ = tx.send(Ok(payload.get("result").cloned().unwrap_or(Value::Null)));
                }
                Vec::new()
            }
            _ => {
                debug!(
                    device_id = %self.device_id,
                    method = payload["method"].as_str().unwrap_or("?"),
                    "mcp 消息无匹配处理分支，仅记录"
                );
                Vec::new()
            }
        }
    }

    /// 执行一次 LLM 工具调用：白名单校验 → 生成下行帧 → 登记在途等待。
    ///
    /// 未知工具直接返回错误结果且 `outbound` 为空（验收第 2 条）。
    pub fn execute_tool_call(&mut self, call: &ToolCall) -> ToolExecution {
        let Some(route) = self.tools.route(&call.name).cloned() else {
            warn!(
                device_id = %self.device_id,
                tool = %call.name,
                "未在设备能力白名单中的工具，拒绝执行"
            );
            return ToolExecution {
                outbound: Vec::new(),
                outcome: ToolOutcome::Ready(tool_error(format!("unknown tool: {}", call.name))),
            };
        };

        match route {
            ToolRoute::Iot { device, method } => {
                let parameters = match &call.arguments {
                    Value::Object(map) if !map.is_empty() => Some(call.arguments.clone()),
                    _ => None,
                };
                let downlink = ServerMessage::Iot(IotDownlink {
                    commands: vec![IotCommand {
                        name: device.clone(),
                        method,
                        parameters,
                    }],
                });
                let (tx, rx) = oneshot::channel();
                self.pending_iot.entry(device).or_default().push(tx);
                ToolExecution {
                    outbound: vec![downlink],
                    outcome: ToolOutcome::Waiting(PendingToolCall { rx }),
                }
            }
            ToolRoute::Mcp { name } => {
                let id = self.next_call_id;
                self.next_call_id += 1;
                let frame =
                    ServerMessage::jsonrpc(JsonRpc::tools_call(id, &name, call.arguments.clone()));
                let (tx, rx) = oneshot::channel();
                self.pending.insert(id, tx);
                ToolExecution {
                    outbound: vec![frame],
                    outcome: ToolOutcome::Waiting(PendingToolCall { rx }),
                }
            }
        }
    }

    /// 连接断开时清理在途调用：所有等待者收到「连接已关闭」，避免调用方永久挂起。
    pub fn close(&mut self) {
        for (_, tx) in std::mem::take(&mut self.pending) {
            let _ = tx.send(Err("connection closed".into()));
        }
        for (_, waiters) in std::mem::take(&mut self.pending_iot) {
            for tx in waiters {
                let _ = tx.send(Err("connection closed".into()));
            }
        }
    }
}

/// 一条连接上两个任务共享的同一份工具表。
///
/// 同一条 WS 连接里有两个任务需要访问工具表：
/// - socket 循环（`ws.rs`）收设备上行 `iot`/`mcp`、把回执唤醒在途调用；
/// - 会话 actor（`session.rs`）每轮 LLM 请求前取 `ToolSpec`、执行 `ToolCall`。
///
/// 句柄只是 [`WsSession`] 的 `Arc<Mutex<_>>` 包装，**生命周期仍与单条连接绑定**：
/// 连接创建时构造、连接结束时 `close()` 并丢弃，不跨连接共享（Issue #5 边界）。
/// 锁内不做任何 `await`（登记/唤醒都是同步操作），因此不会把设备等待串行化。
#[derive(Debug, Clone)]
pub struct SharedToolTable {
    inner: Arc<Mutex<WsSession>>,
}

impl SharedToolTable {
    pub fn new(session: WsSession) -> Self {
        Self {
            inner: Arc::new(Mutex::new(session)),
        }
    }

    pub async fn set_features(&self, features: Features) {
        self.inner.lock().await.features = features;
    }

    pub async fn set_session_id(&self, session_id: impl Into<String>) {
        self.inner.lock().await.session_id = Some(session_id.into());
    }

    /// server hello 之后重置 `tools/call` 的起始 id（契约 H4：从 3 起自增）。
    pub async fn reset_tool_call_ids(&self) {
        self.inner.lock().await.next_call_id = MCP_TOOLS_CALL_ID_BASE;
    }

    /// 供 `Llm::stream(..., tools)` 使用的工具描述（契约 H6）。
    pub async fn tool_specs(&self) -> Vec<ToolSpec> {
        self.inner.lock().await.tool_specs()
    }

    pub async fn handle_iot_uplink(&self, uplink: &IotUplink) {
        self.inner.lock().await.handle_iot_uplink(uplink);
    }

    pub async fn handle_mcp_message(&self, payload: &Value) -> Vec<ServerMessage> {
        self.inner.lock().await.handle_mcp_message(payload)
    }

    pub async fn execute_tool_call(&self, call: &ToolCall) -> ToolExecution {
        self.inner.lock().await.execute_tool_call(call)
    }

    /// 连接断开：在途调用一律以「连接已关闭」结束，不静默成功也不永久挂起。
    pub async fn close(&self) {
        self.inner.lock().await.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 契约 H5：未声明 `features.mcp`（小鸿固件即如此）时不得产生任何 mcp 引导帧。
    #[test]
    fn mcp_bootstrap_frames_is_empty_without_mcp_feature() {
        let features = Features {
            text_delta: true,
            text_sentence: true,
            ..Features::default()
        };
        assert!(mcp_bootstrap_frames(&features).is_empty());
    }

    /// 契约 H5：声明 `features.mcp` 时按序补发 initialize(id=1) 与 tools/list(id=2)。
    #[test]
    fn mcp_bootstrap_frames_sends_initialize_then_tools_list() {
        let features = Features {
            mcp: true,
            ..Features::default()
        };
        let frames = mcp_bootstrap_frames(&features);
        assert_eq!(
            frames.len(),
            2,
            "server hello 后只补发 initialize + tools/list"
        );
        let ids: Vec<(u64, String)> = frames
            .iter()
            .map(|f| match f {
                ServerMessage::Mcp(m) => {
                    let p = m.payload.as_ref().expect("mcp 帧必须带 payload");
                    (
                        p["id"].as_u64().expect("id 必须是整数"),
                        p["method"].as_str().expect("method 必须是字符串").into(),
                    )
                }
                other => panic!("引导帧必须是 mcp: {other:?}"),
            })
            .collect();
        assert_eq!(
            ids,
            vec![
                (1, "initialize".to_string()),
                (MCP_TOOLS_LIST_ID, "tools/list".to_string())
            ]
        );
    }

    fn descriptors() -> IotUplink {
        serde_json::from_value(serde_json::json!({
            "descriptors": [
                {
                    "name": "speaker",
                    "description": "扬声器",
                    "properties": {"volume": {"description": "音量", "type": "number"}},
                    "methods": {"set_volume": {
                        "description": "设置音量",
                        "parameters": {"volume": {"description": "0-100", "type": "number"}}
                    }}
                },
                {
                    "name": "lamp",
                    "description": "台灯",
                    "methods": {"set_power": {
                        "description": "开关灯",
                        "parameters": {"on": {"description": "是否打开", "type": "boolean"}}
                    }}
                }
            ]
        }))
        .unwrap()
    }

    fn session_with_two_capabilities() -> WsSession {
        let mut session = WsSession::new("aa:bb:cc:dd:ee:ff");
        session.handle_iot_uplink(&descriptors());
        session
    }

    /// 验收第 1 条：设备声明 2 个 IoT 能力 → LLM 请求里出现对应 2 个 ToolSpec。
    #[test]
    fn two_declared_capabilities_generate_two_tool_specs() {
        let session = session_with_two_capabilities();
        let specs = session.tool_specs();
        assert_eq!(specs.len(), 2, "{specs:#?}");

        let speaker = &specs[0];
        assert_eq!(speaker.name, "speaker_set_volume");
        assert_eq!(speaker.description, "设置音量");
        assert_eq!(
            speaker.parameters,
            serde_json::json!({
                "type": "object",
                "properties": {"volume": {"type": "number", "description": "0-100"}},
                "required": ["volume"]
            })
        );

        let lamp = &specs[1];
        assert_eq!(lamp.name, "lamp_set_power");
        assert_eq!(lamp.parameters["properties"]["on"]["type"], "boolean");
        assert_eq!(lamp.parameters["type"], "object");
    }

    /// 验收第 2 条：`tools/call` 未知工具 → 返回 error，且不产生下行成功帧。
    #[test]
    fn unknown_tool_call_returns_error_without_outbound_frames() {
        let mut session = session_with_two_capabilities();
        let call = ToolCall {
            id: "call_x".into(),
            name: "speaker_explode".into(),
            arguments: serde_json::json!({}),
        };
        let exec = session.execute_tool_call(&call);
        assert!(exec.outbound.is_empty(), "未知工具不得下发任何帧");
        let ToolOutcome::Ready(value) = exec.outcome else {
            panic!("未知工具必须立即返回错误");
        };
        assert_eq!(value["success"], false);
        assert_eq!(value["error"], "unknown tool: speaker_explode");
    }

    /// iot 调用：下发 `commands`，设备回 states 后完成；帧内不得带 success/payload。
    #[tokio::test]
    async fn iot_tool_call_dispatches_command_and_resolves_on_states() {
        let mut session = session_with_two_capabilities();
        let call = ToolCall {
            id: "call_1".into(),
            name: "speaker_set_volume".into(),
            arguments: serde_json::json!({"volume": 60}),
        };
        let exec = session.execute_tool_call(&call);
        assert_eq!(exec.outbound.len(), 1);
        let json = serde_json::to_value(&exec.outbound[0]).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "iot",
                "commands": [{"name": "speaker", "method": "set_volume", "parameters": {"volume": 60}}]
            })
        );
        assert!(json.get("success").is_none(), "下行 iot 帧不得带 success");
        assert!(json.get("payload").is_none(), "下行 iot 帧不得带 payload");

        let ToolOutcome::Waiting(pending) = exec.outcome else {
            panic!("应等待设备回执");
        };
        // 设备回传状态
        let states: IotUplink = serde_json::from_value(serde_json::json!({
            "states": [{"name": "speaker", "state": {"volume": 60}}]
        }))
        .unwrap();
        session.handle_iot_uplink(&states);

        let result = pending.resolve(Duration::from_millis(50)).await;
        assert_eq!(result["success"], true);
        assert_eq!(result["result"]["state"]["volume"], 60);
    }

    /// 超时按失败处理，不得静默成功；超时常量与上游 30s 对齐。
    #[tokio::test]
    async fn iot_tool_call_times_out_as_failure() {
        assert_eq!(TOOL_CALL_TIMEOUT, Duration::from_secs(30));
        let mut session = session_with_two_capabilities();
        let call = ToolCall {
            id: "call_1".into(),
            name: "lamp_set_power".into(),
            arguments: serde_json::json!({"on": true}),
        };
        let ToolOutcome::Waiting(pending) = session.execute_tool_call(&call).outcome else {
            panic!("应等待设备回执");
        };
        let result = pending.resolve(Duration::from_millis(20)).await;
        assert_eq!(result["success"], false);
        assert!(result["error"].as_str().unwrap().contains("timeout"));
    }

    /// 状态类型与描述不符时 warn + 跳过，不写入状态。
    #[test]
    fn mismatched_state_type_is_skipped() {
        let mut session = session_with_two_capabilities();
        let states: IotUplink = serde_json::from_value(serde_json::json!({
            "states": [{"name": "speaker", "state": {"volume": "很大"}}]
        }))
        .unwrap();
        session.handle_iot_uplink(&states);
        assert!(!session.device_states.contains_key("speaker"));
    }

    /// hello 未声明 mcp 时不会注册 mcp 工具，也不会产生 mcp 帧（由 ws 层断言下发帧）。
    #[test]
    fn mcp_tools_list_registers_tools_and_follows_cursor() {
        let mut session = WsSession::new("dev");
        let frames = session.handle_mcp_message(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "tools": [{
                    "name": "get_weather",
                    "description": "查询天气",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"city": {"type": "string"}},
                        "required": ["city"]
                    }
                }],
                "nextCursor": "page-2"
            }
        }));
        assert_eq!(session.tool_specs().len(), 1);
        assert_eq!(session.tool_specs()[0].name, "get_weather");
        assert_eq!(frames.len(), 1, "有 nextCursor 时必须继续翻页");
        let v = serde_json::to_value(&frames[0]).unwrap();
        assert_eq!(v["payload"]["id"], 2);
        assert_eq!(v["payload"]["params"]["cursor"], "page-2");
    }

    #[tokio::test]
    async fn mcp_tool_call_uses_id_three_and_resolves_result() {
        let mut session = WsSession::new("dev");
        session.handle_mcp_message(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {"tools": [{"name": "get weather", "description": "", "inputSchema": {"type": "object"}}]}
        }));
        let call = ToolCall {
            id: "call_1".into(),
            name: "get_weather".into(),
            arguments: serde_json::json!({"city": "深圳"}),
        };
        let exec = session.execute_tool_call(&call);
        let v = serde_json::to_value(&exec.outbound[0]).unwrap();
        assert_eq!(v["type"], "mcp");
        assert_eq!(v["payload"]["id"], 3);
        assert_eq!(v["payload"]["params"]["name"], "get weather");
        let ToolOutcome::Waiting(pending) = exec.outcome else {
            panic!("应等待设备回执");
        };
        session.handle_mcp_message(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {"content": [{"type": "text", "text": "晴"}]}
        }));
        let result = pending.resolve(Duration::from_millis(50)).await;
        assert_eq!(result["success"], true);
        assert_eq!(result["result"]["content"][0]["text"], "晴");
        assert_eq!(session.next_call_id, 4, "id 必须自增");
    }

    #[test]
    fn mcp_error_response_resolves_as_failure() {
        let mut session = WsSession::new("dev");
        let (tx, rx) = oneshot::channel();
        session.pending.insert(3, tx);
        session.handle_mcp_message(
            &serde_json::json!({"jsonrpc":"2.0","id":3,"error":{"code":-32601,"message":"nope"}}),
        );
        let err = rx.blocking_recv().unwrap();
        assert!(
            err.unwrap_err().starts_with("MCP错误"),
            "mcp error 必须把在途调用以错误结束"
        );
    }

    /// 同名工具（不同设备）不得互相覆盖：追加后缀且路由各自独立。
    #[test]
    fn duplicate_tool_names_get_suffix_and_stay_routed() {
        let mut session = session_with_two_capabilities();
        session.handle_mcp_message(&serde_json::json!({
            "jsonrpc": "2.0", "id": 2,
            "result": {"tools": [{"name": "speaker_set_volume"}]}
        }));
        let names: Vec<String> = session
            .tool_specs()
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(
            names,
            vec![
                "speaker_set_volume",
                "lamp_set_power",
                "speaker_set_volume_2"
            ]
        );
        assert!(matches!(
            session.tools.route("speaker_set_volume_2"),
            Some(ToolRoute::Mcp { .. })
        ));
    }

    #[test]
    fn sanitize_keeps_openai_function_name_legal() {
        assert_eq!(sanitize_tool_name("get weather"), "get_weather");
        assert_eq!(sanitize_tool_name("9 lives!"), "tool_9_lives_");
        assert_eq!(sanitize_tool_name(""), "tool");
    }

    /// 共享句柄是同一份工具表：会话层取 `tool_specs()` 与接入层执行调用看到同一状态。
    #[tokio::test]
    async fn shared_tool_table_exposes_same_table_to_both_tasks() {
        let tools = SharedToolTable::new(session_with_two_capabilities());
        assert_eq!(tools.tool_specs().await.len(), 2);
        let call = ToolCall {
            id: "call_1".into(),
            name: "speaker_set_volume".into(),
            arguments: serde_json::json!({"volume": 60}),
        };
        assert_eq!(tools.execute_tool_call(&call).await.outbound.len(), 1);

        // 设备回执经另一个（接入层）句柄写入，会话层句柄能看到同一份状态。
        let states: IotUplink = serde_json::from_value(serde_json::json!({
            "states": [{"name": "speaker", "state": {"volume": 60}}]
        }))
        .unwrap();
        let access = tools.clone();
        tokio::spawn(async move { access.handle_iot_uplink(&states).await })
            .await
            .unwrap();
        assert_eq!(
            tools.inner.lock().await.device_states["speaker"]["volume"],
            60
        );
    }

    /// 连接断开时 `close()` 必须让在途调用以失败结束（不静默成功、不永久挂起）。
    #[tokio::test]
    async fn shared_tool_table_close_fails_pending_calls() {
        let tools = SharedToolTable::new(WsSession::new("dev"));
        let (tx, rx) = oneshot::channel();
        tools.inner.lock().await.pending.insert(3, tx);
        let resolve = tokio::spawn(async move {
            // 超时远大于断言窗口：只有 close() 才能让它立刻返回。
            PendingToolCall { rx }
                .resolve(Duration::from_secs(30))
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        tools.close().await;
        let result = resolve.await.unwrap();
        assert_eq!(result["success"], false);
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains("connection closed"),
            "连接关闭必须可诊断: {result}"
        );
    }
}
