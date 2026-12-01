//! 设备端 MCP 通道的 JSON-RPC 2.0 报文构造。
//!
//! 外层永远是 `{"type":"mcp","payload":<JSON-RPC>}`（`core/providers/tools/device_mcp/mcp_handler.py`）。
//! 服务端只发三种请求：`initialize`(id=1)、`tools/list`(id=2)、`tools/call`(id>=3, 30s 超时)。
//! 这里用构造函数把方法名、协议版本、客户端信息收敛成常量，避免调用方各自拼字符串。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// MCP 协议版本，与上游 `mcp_handler.py:148-178` 下发的值一致。
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
/// `initialize` 中声明的客户端名，上游固定为 `XiaozhiClient`。
pub const MCP_CLIENT_NAME: &str = "XiaozhiClient";
/// `initialize` 中声明的客户端版本。
pub const MCP_CLIENT_VERSION: &str = "1.0.0";
/// `tools/list` 分页固定复用该 id（上游 `mcp_handler.py:194-203`）。
pub const MCP_TOOLS_LIST_ID: u64 = 2;
/// `tools/call` 的 id 从该值起自增（上游 `mcp_client.py:20-24`）。
pub const MCP_TOOLS_CALL_ID_BASE: u64 = 3;

/// JSON-RPC 2.0 请求报文。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpc {
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpc {
    fn new(id: u64, method: &str, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            method: method.into(),
            params,
        }
    }

    /// `initialize`。`capabilities.vision` 只在服务端配置了视觉解释端点时才带，
    /// 本仓库尚未实现 `/mcp/vision/explain`，故不下发该能力（设备端视为未提供）。
    pub fn initialize(id: u64) -> Self {
        Self::new(
            id,
            "initialize",
            Some(serde_json::json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {"roots": {"listChanged": true}, "sampling": {}},
                "clientInfo": {"name": MCP_CLIENT_NAME, "version": MCP_CLIENT_VERSION},
            })),
        )
    }

    /// `tools/list` 首页。
    pub fn tools_list(id: u64) -> Self {
        Self::new(id, "tools/list", None)
    }

    /// `tools/list` 翻页：复用 id 并带 `params.cursor`。
    pub fn tools_list_page(id: u64, cursor: &str) -> Self {
        Self::new(
            id,
            "tools/list",
            Some(serde_json::json!({"cursor": cursor})),
        )
    }

    /// `tools/call`。`name` 必须是设备 `tools/list` 返回的原始工具名（不是清洗后的名字）。
    pub fn tools_call(id: u64, name: &str, arguments: Value) -> Self {
        Self::new(
            id,
            "tools/call",
            Some(serde_json::json!({"name": name, "arguments": arguments})),
        )
    }

    /// 转成可塞进 `mcp` 帧 `payload` 的 JSON 值。
    pub fn into_value(self) -> Value {
        serde_json::to_value(self).expect("JsonRpc 序列化不会失败")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 报文形状对齐 `docs/knowledge/02-xiaozhi-protocol-spec.md:174-183` 的样例。
    #[test]
    fn initialize_matches_upstream_sample() {
        let rpc = JsonRpc::initialize(1);
        assert_eq!(
            serde_json::to_value(&rpc).unwrap(),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"roots": {"listChanged": true}, "sampling": {}},
                    "clientInfo": {"name": "XiaozhiClient", "version": "1.0.0"}
                }
            })
        );
    }

    #[test]
    fn tools_list_omits_empty_params_and_pagination_adds_cursor() {
        let first = serde_json::to_value(JsonRpc::tools_list(MCP_TOOLS_LIST_ID)).unwrap();
        assert_eq!(
            first,
            serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})
        );
        let page =
            serde_json::to_value(JsonRpc::tools_list_page(MCP_TOOLS_LIST_ID, "cursor-2")).unwrap();
        assert_eq!(page["params"]["cursor"], "cursor-2");
        assert_eq!(page["id"], 2);
    }

    #[test]
    fn tools_call_starts_at_id_three_and_keeps_original_name() {
        assert_eq!(MCP_TOOLS_CALL_ID_BASE, 3);
        let rpc = JsonRpc::tools_call(3, "原始 工具", serde_json::json!({"on": true}));
        let v = serde_json::to_value(&rpc).unwrap();
        assert_eq!(v["id"], 3);
        assert_eq!(v["method"], "tools/call");
        assert_eq!(v["params"]["name"], "原始 工具");
        assert_eq!(v["params"]["arguments"]["on"], true);
    }

    /// 包进 mcp 下行帧后仍只有一份 type 键，且 payload 就是 JSON-RPC 对象。
    #[test]
    fn mcp_frame_wraps_jsonrpc_in_payload() {
        let msg = crate::json::ServerMessage::mcp(JsonRpc::tools_list(2).into_value());
        let v = serde_json::to_value(&msg).unwrap();
        assert_eq!(v["type"], "mcp");
        assert_eq!(v["payload"]["jsonrpc"], "2.0");
        assert_eq!(v["payload"]["method"], "tools/list");
        let back: crate::json::ServerMessage = serde_json::from_value(v).unwrap();
        assert_eq!(back, msg);
    }
}
