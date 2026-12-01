# Plan: Issue #18

## 方案
1. 新增 `crates/xz-server/src/text.rs`（`pub mod text`）：
   - `is_emoji(char)`：与上游 `EMOJI_RANGES` 一致的 7 段码点区间。
   - `sanitize_stt_text(&str) -> String`：speaker JSON 取 `content`（失败回退原文）→ 剥首尾标点/空白/emoji。
   - `strip_emoji(&str) -> String`：删除全部 emoji 与 `\n`（上游 `check_emoji`）。
2. `crates/xz-server/src/session.rs`：
   - `run_turn` 开头清洗；空则 `debug!` 并整轮返回。
   - `Stt.text` 用清洗结果；`history` 仍 push 原文。
   - `tts sentence_start.text` 用 `strip_emoji`；`tts.synthesize` 仍用原句。
3. 测试：
   - 模块内单测覆盖首尾/中段/JSON/空串/emoji 区间边界。
   - 会话级用例：清洗后 stt、speaker JSON、纯标点整轮静默、sentence_start 去 emoji。
   - 既有 `你好，我是小鸿。` 断言改为清洗后文本。
4. 文档：`docs/knowledge/02` §9.9/§9.10 勾选与口径；`PROTOCOL_CONTRACT.md` D5/G5 补测试锚点。

## 兼容性
无 wire 变更；设备无感，仅展示文本变化。空 stt 跳过是相对上游的显式偏差（上游会发空串），已在文档与 PR 说明。