# Spec: Issue #18 — 下行 stt.text 标点/emoji 清洗（契约 §9.9）

## 背景
`stt` 文本由设备直接上屏。当前服务端把 ASR 原文（含尾「。」）原样下发，与
`docs/knowledge/02` §9 第 9 条及上游参考实现不一致，属 PR #13 复核遗留的契约未闭项。

## 目标
下行 `stt.text` 与 `tts sentence_start.text` 按上游 `textUtils` 口径清洗，并给出
§9.10 去 emoji 的明确结论。

## 上游依据（只读参考，不引入 Python 代码）
- `core/utils/textUtils.py`
  - `get_string_no_punctuation_or_emoji`：剥除**首尾**空格/指定中英文标点/emoji，正文内部不动。
  - `is_punctuation_or_emoji`：标点集合 `，,。.！!“”"：:-－、[]【】` + `isspace()` + emoji 码点区间。
  - emoji 区间：`1F600-1F64F / 1F300-1F5FF / 1F680-1F6FF / 1F900-1F9FF / 1FA70-1FAFF / 2600-26FF / 2700-27BF`。
  - `check_emoji`：删除**全部** emoji 与 `\n`（用于 `tts` 文本字段）。
- `core/handle/sendAudioHandle.py::send_stt_message`：若文本 `trim` 后以 `{` 开头、`}` 结尾且能解析为
  含 `content` 的对象，则只显示 `content`；随后调用首尾清洗。
- 同文件 `send_tts_message`：`text` 字段一律经 `check_emoji`。

## 范围
### In
- 新增纯函数清洗模块（首尾清洗、整段去 emoji、speaker JSON 取 `content`）+ 单测。
- `session.rs::run_turn` 在发 `ServerMessage::Stt` 前接入首尾清洗；清洗后为空则不下发 `stt`。
- `tts sentence_start.text` 接入整段去 emoji（与上游 `check_emoji` 一致）。
- 同步 `docs/knowledge/02` §9 第 9/10 条与 `docs/contracts/PROTOCOL_CONTRACT.md` D5/G5。

### Out
- 不改 wire 格式、不改 provider 行为、不改 ASR/LLM 输入与会话历史原文。
- 不处理 `sentence_end`（服务端不下发）。
- 不保存 speaker 到连接态（当前 Rust 会话无此字段，且不影响下行协议）。

## 关键决策
| 决策 | 选择 | 理由 |
|---|---|---|
| 清洗位置 | `xz-server::text` 纯模块 | 展示层语义，避免给 `xz-core` 增加 `serde_json` 依赖（分层契约只列 serde/thiserror/tracing） |
| speaker JSON 非字符串 `content` | 回退原文 | 上游此处会抛错；Rust 侧不 panic、不丢文本 |
| 清洗后为空 | 不下发 `stt`，**整轮跳过**并 `debug!` | 纯标点/空白无展示意义，避免空轮次触发 LLM/TTS |
| 历史原文 | 保留未清洗的 ASR 文本 | 清洗只服务下行展示，不污染 LLM 上下文 |
| `sentence_start` | 整段去 emoji（`check_emoji` 等价） | 上游 `send_tts_message` 对 text 字段统一 `check_emoji` |

## 验收
- `你好，我是小鸿。` → `你好，我是小鸿`
- `🙂你好！` → `你好`
- 纯标点/空白（白名单内如 `。！，`、`"  "`、纯 emoji）→ 不 panic、不下发空 `stt`（同时不发 `tts`）；白名单外的 `。！？` 与上游一致保留 `？`（非空，正常下发）
- `{"speaker":"x","content":"y"}` → `y`
- `stt` 仍先于 `tts start`；`sentence_start` 去 emoji 有单测覆盖
- `cargo test --all`、`cargo clippy --all-targets -- -D warnings`、`cargo fmt --all -- --check` 全绿