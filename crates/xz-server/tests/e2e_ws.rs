//! 端到端 WS 黑盒回归（T4–T10）。
//!
//! 本测试**不**在进程内起 Router，而是连接一个已启动的真实服务进程：
//! `tests/e2e/protocol_smoke.sh` 负责起服务、塞临时配置并设置 `E2E_WS_URL`。
//! 未设置该环境变量时（例如 `cargo test --all` 的既有 test job），每个用例
//! 直接跳过并打印 SKIP，不产生假绿：e2e job 必须显式提供 URL 才会真正执行。
//!
//! 断言编号对齐 `docs/contracts/PROTOCOL_CONTRACT.md`：
//! - T4 → B2（缺 device-id 回固定文案后关闭）
//! - T5 → C1/C2/C4（小鸿 hello → server hello、回显、UUIDv4 session_id）
//! - T6 → C2（ESP32 24k/60 echo，不得回落服务端默认 16000/40）
//! - T7 → C3（未上报 audio_params 时才回落配置）
//! - T8 → D2/G2（listen/start 静默；abort 只补发一条 `tts stop`，连接保持）
//! - T9 记录型：未注册随机 device-id 在 auth.enabled=false 下的实测握手
//! - T10 空闲超时路径（临时配置 close_connection_no_voice_time=2）

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// e2e job 显式注入；未设置即跳过（保持既有 test job 语义不变）。
fn enabled() -> bool {
    std::env::var("E2E_WS_URL").is_ok()
}

/// `--negative` 演示模式：在 T5 把期望值故意写错，用于证明本套件真的会红。
fn negative_demo() -> bool {
    std::env::var("E2E_NEGATIVE")
        .map(|v| v == "1")
        .unwrap_or(false)
}

fn ws_url() -> String {
    std::env::var("E2E_WS_URL").unwrap_or_else(|_| "ws://127.0.0.1:18000/xiaozhi/v1/".into())
}

fn fallback_sample_rate() -> u64 {
    std::env::var("E2E_CONFIG_SAMPLE_RATE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24000)
}

fn fallback_frame_duration() -> u64 {
    std::env::var("E2E_CONFIG_FRAME_DURATION")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60)
}

/// 小鸿 hello：取自 `mongoose_protocol.c:221-238` / `ws_tls_protocol.c:107-124` 的真实形状。
const XIAOHONG_HELLO: &str = r#"{"type":"hello","version":1,"features":{"text_delta":true,"text_sentence":true},"transport":"websocket","audio_params":{"format":"opus","sample_rate":16000,"channels":1,"frame_duration":40}}"#;
/// ESP32 常见 hello：24kHz / 60ms，用于验证「回显设备值而非服务端默认」。
const ESP32_HELLO: &str = r#"{"type":"hello","version":1,"features":{"mcp":true,"aec":true},"transport":"websocket","audio_params":{"format":"opus","sample_rate":24000,"channels":1,"frame_duration":60}}"#;
/// 未上报 audio_params 的 hello。
const HELLO_WITHOUT_AUDIO: &str =
    r#"{"type":"hello","version":1,"features":{},"transport":"websocket"}"#;

async fn connect(device_id: Option<&str>) -> Client {
    let mut req = ws_url().into_client_request().expect("构造 WS 请求失败");
    if let Some(id) = device_id {
        req.headers_mut().insert(
            "device-id",
            HeaderValue::from_str(id).expect("device-id 头非法"),
        );
        req.headers_mut().insert(
            "client-id",
            HeaderValue::from_str(id).expect("client-id 头非法"),
        );
    }
    let (ws, resp) = connect_async(req).await.unwrap_or_else(|e| {
        panic!(
            "连接 {} 失败: {e}（先跑 tests/e2e/protocol_smoke.sh）",
            ws_url()
        )
    });
    assert_eq!(resp.status(), 101, "WS 升级必须返回 101");
    ws
}

async fn recv(ws: &mut Client, secs: u64) -> Option<Message> {
    match timeout(Duration::from_secs(secs), ws.next()).await {
        Ok(Some(Ok(m))) => Some(m),
        Ok(_) => None,
        Err(_) => panic!("{secs}s 内未收到任何消息"),
    }
}

fn text_of(m: Option<Message>) -> String {
    match m {
        Some(Message::Text(t)) => t.to_string(),
        other => panic!("期望文本帧，实际 {other:?}"),
    }
}

/// RFC 4122 v4 形状校验（不引入 regex 依赖）。
fn assert_uuid_v4(sid: &str) {
    let parts: Vec<&str> = sid.split('-').collect();
    assert_eq!(parts.len(), 5, "session_id 必须是 UUID: {sid}");
    assert_eq!(
        parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
        vec![8, 4, 4, 4, 12],
        "UUID 分组长度不符: {sid}"
    );
    assert!(
        sid.chars().all(|c| c == '-' || c.is_ascii_hexdigit()),
        "UUID 只能是十六进制: {sid}"
    );
    assert!(parts[2].starts_with('4'), "必须是 v4: {sid}");
    assert!(
        matches!(parts[3].chars().next(), Some('8' | '9' | 'a' | 'b')),
        "variant 必须 10xx: {sid}"
    );
}

/// T4（B2）：不带 device-id 握手 → 固定文案后连接关闭，绝不 500。
#[tokio::test]
async fn t4_missing_device_id_returns_fixed_prompt_then_close() {
    if !enabled() {
        eprintln!("SKIP T4: E2E_WS_URL 未设置（e2e job 才设置）");
        return;
    }
    let mut ws = connect(None).await;
    let prompt = text_of(recv(&mut ws, 5).await);
    assert_eq!(
        prompt, "端口正常，如需测试连接，请启动digital-human测试",
        "缺 device-id 的文案必须逐字对齐上游"
    );
    let closed = matches!(recv(&mut ws, 5).await, None | Some(Message::Close(_)));
    assert!(closed, "回文案后服务端必须关闭连接");
    println!("E2E T4 PASS: 固定文案后连接关闭 (B2)");
}

/// T5（C1/C2/C4）：小鸿 hello → server hello 10s 内到达，回显 16k/40ms，UUIDv4 session_id。
#[tokio::test]
async fn t5_xiaohong_hello_gets_echoing_server_hello() {
    if !enabled() {
        eprintln!("SKIP T5: E2E_WS_URL 未设置");
        return;
    }
    let mut ws = connect(Some("F0:1A:2B:3C:4D:5E")).await;
    ws.send(Message::Text(XIAOHONG_HELLO.into()))
        .await
        .expect("发送 hello 失败");
    let raw = text_of(recv(&mut ws, 10).await);
    let v: Value = serde_json::from_str(&raw).expect("server hello 必须是合法 JSON");
    assert_eq!(v["type"], "hello", "type 必须是 hello: {raw}");
    // --negative 时故意期望 mqtt → 本用例必须失败，证明套件能红。
    let expect_transport = if negative_demo() { "mqtt" } else { "websocket" };
    assert_eq!(
        v["transport"], expect_transport,
        "transport 必须是 websocket: {raw}"
    );
    let sid = v["session_id"].as_str().expect("必须携带 session_id");
    assert_uuid_v4(sid);
    let p = &v["audio_params"];
    assert_eq!(p["sample_rate"], 16000, "必须回显设备 16k: {raw}");
    assert_eq!(p["channels"], 1, "必须回显单声道: {raw}");
    assert_eq!(p["frame_duration"], 40, "必须回显 40ms: {raw}");
    println!("E2E T5 PASS: server hello 回显 16000/1/40, session_id={sid} (C1/C2/C4)");
}

/// T6（C2）：ESP32 24k/60 hello → 回显 24k/60，不得被服务端默认 16k/40 覆盖。
#[tokio::test]
async fn t6_esp32_hello_echoes_24k_not_server_default() {
    if !enabled() {
        eprintln!("SKIP T6: E2E_WS_URL 未设置");
        return;
    }
    let mut ws = connect(Some("11:22:33:44:55:66")).await;
    ws.send(Message::Text(ESP32_HELLO.into()))
        .await
        .expect("发送 hello 失败");
    let raw = text_of(recv(&mut ws, 10).await);
    let v: Value = serde_json::from_str(&raw).expect("server hello 必须是合法 JSON");
    let p = &v["audio_params"];
    assert_eq!(
        (p["sample_rate"].as_u64(), p["frame_duration"].as_u64()),
        (Some(24000), Some(60)),
        "必须回显 ESP32 上报的 24k/60: {raw}"
    );
    println!("E2E T6 PASS: 回显 24000/60 而非服务端默认 (C2)");
}

/// T7（C3）：未上报 audio_params 才回落服务端配置（e2e 临时配置继承 config.yaml 的 24k/60）。
#[tokio::test]
async fn t7_hello_without_audio_params_falls_back_to_config() {
    if !enabled() {
        eprintln!("SKIP T7: E2E_WS_URL 未设置");
        return;
    }
    let mut ws = connect(Some("22:33:44:55:66:77")).await;
    ws.send(Message::Text(HELLO_WITHOUT_AUDIO.into()))
        .await
        .expect("发送 hello 失败");
    let raw = text_of(recv(&mut ws, 10).await);
    let v: Value = serde_json::from_str(&raw).expect("server hello 必须是合法 JSON");
    let p = &v["audio_params"];
    assert_eq!(
        (p["sample_rate"].as_u64(), p["frame_duration"].as_u64()),
        (
            Some(fallback_sample_rate()),
            Some(fallback_frame_duration())
        ),
        "未上报时必须回落服务端配置: {raw}"
    );
    println!("E2E T7 PASS: 缺省 audio_params 回落配置 (C3)");
}

/// T8（D2/G2）：`listen/start` 不产生下行；`abort` 清队列后补发一条 `tts stop`，且连接保持（1.5s < 空闲 2s）。
#[tokio::test]
async fn t8_listen_start_silent_and_abort_replies_single_tts_stop() {
    if !enabled() {
        eprintln!("SKIP T8: E2E_WS_URL 未设置");
        return;
    }
    let mut ws = connect(Some("33:44:55:66:77:88")).await;
    ws.send(Message::Text(XIAOHONG_HELLO.into()))
        .await
        .expect("发送 hello 失败");
    let _ = recv(&mut ws, 10).await; // 消费 server hello
    ws.send(Message::Text(r#"{"type":"listen","state":"start"}"#.into()))
        .await
        .expect("发送 listen 失败");
    ws.send(Message::Text(
        r#"{"type":"abort","reason":"wake_word_detected"}"#.into(),
    ))
    .await
    .expect("发送 abort 失败");

    // G2（docs/knowledge/02 §9.8；上游 abortHandle.py:12-17）：abort 先清队列，
    // 再用新代次补发一条 `tts stop`，设备靠它离开 SPEAKING。listen/start 本身静默。
    let raw = text_of(recv(&mut ws, 2).await);
    let v: Value = serde_json::from_str(&raw).expect("abort 应答必须是合法 JSON");
    assert_eq!(v["type"], "tts", "abort 后首帧必须是 tts，收到 {raw}");
    assert_eq!(
        v["state"], "stop",
        "abort 后首帧必须是 tts/stop，收到 {raw}"
    );

    match timeout(Duration::from_millis(1500), ws.next()).await {
        Err(_) => {}
        Ok(Some(Ok(Message::Close(f)))) => {
            panic!("1.5s 静默窗口内连接被关闭（空闲配置应大于 2s）: {f:?}")
        }
        Ok(Some(Ok(other))) => panic!("abort 只应回一条 tts stop，不得再有下行: {other:?}"),
        Ok(Some(Err(e))) => panic!("读取失败: {e}"),
        Ok(None) => panic!("abort 后连接被服务端断开"),
    }
    println!("E2E T8 PASS: listen/start 静默；abort 只回一条 tts/stop 且连接保持 (D2/G2)");
}

/// T9（记录型）：auth.enabled=false 下，未注册的随机 device-id 也能握手成功并拿到 hello。
/// 本用例只记录实测行为，不把它当作契约断言——如与预期不符只开 Issue。
#[tokio::test]
async fn t9_random_device_id_handshake_is_recorded() {
    if !enabled() {
        eprintln!("SKIP T9: E2E_WS_URL 未设置");
        return;
    }
    let random_id = "E2:00:00:00:00:0A";
    let mut ws = connect(Some(random_id)).await;
    ws.send(Message::Text(ESP32_HELLO.into()))
        .await
        .expect("发送 hello 失败");
    let raw = text_of(recv(&mut ws, 10).await);
    let v: Value = serde_json::from_str(&raw).expect("server hello 必须是合法 JSON");
    println!(
        "E2E T9 PASS (record-only): auth.enabled -> false, device-id={random_id} → 握手 101, hello.type={} transport={}",
        v["type"], v["transport"]
    );
}

/// T10：close_connection_no_voice_time=2 时，hello 后静默 → 约 2s 收到 Close。
#[tokio::test]
async fn t10_idle_timeout_closes_connection() {
    if !enabled() {
        eprintln!("SKIP T10: E2E_WS_URL 未设置");
        return;
    }
    let mut ws = connect(Some("44:55:66:77:88:99")).await;
    ws.send(Message::Text(XIAOHONG_HELLO.into()))
        .await
        .expect("发送 hello 失败");
    let _ = recv(&mut ws, 10).await; // hello 应答
    let closed = matches!(recv(&mut ws, 8).await, None | Some(Message::Close(_)));
    assert!(
        closed,
        "临时配置 close_connection_no_voice_time=2 下，静默后必须收到 Close"
    );
    println!("E2E T10 PASS: 空闲 2s 后服务端发送 Close");
}
