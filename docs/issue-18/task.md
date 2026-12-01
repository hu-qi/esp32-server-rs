# Tasks: Issue #18

- [x] T1 `xz-server::text` 纯模块 + 单测（emoji 区间、标点白名单、首尾剥离、speaker JSON）
- [x] T2 `session.rs::run_turn` 接入 `sanitize_stt_text`，空文本不下发 stt 并 `debug!`
- [x] T3 `tts sentence_start.text` 接入 `strip_emoji`
- [x] T4 会话级测试：stt 清洗 / speaker JSON / 空文本静默 / sentence_start 去 emoji；修正既有断言
- [x] T5 文档同步：`docs/knowledge/02` §9.9/§9.10、`PROTOCOL_CONTRACT.md` D5/G5
- [x] T6 `cargo test --all`（77 passed）/ `clippy --all-targets -D warnings` / `fmt --check` 全绿
- [ ] T7 建 PR、Issue 评论、A2A QA