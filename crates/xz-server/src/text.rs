//! 下行展示文本清洗。
//!
//! 对齐上游 `core/utils/textUtils.py`（`textUtils.py:31-83`）与
//! `core/handle/sendAudioHandle.py::send_stt_message` / `send_tts_message`：
//! - `stt.text`：若 ASR 文本是含 `content` 的 speaker JSON，只显示 `content`；
//!   再剥除**首尾**空白、指定中英文标点与 emoji（`get_string_no_punctuation_or_emoji`）。
//! - `tts sentence_start.text`：删除**全部** emoji 与换行（`check_emoji`）。
//!
//! 纯函数、无 IO；清洗只服务下行展示，不改变会话历史与 LLM 输入。

/// 上游 `EMOJI_RANGES`：按 Unicode 码点区间判定 emoji。
const EMOJI_RANGES: [(u32, u32); 7] = [
    (0x1F600, 0x1F64F),
    (0x1F300, 0x1F5FF),
    (0x1F680, 0x1F6FF),
    (0x1F900, 0x1F9FF),
    (0x1FA70, 0x1FAFF),
    (0x2600, 0x26FF),
    (0x2700, 0x27BF),
];

/// 上游 `is_punctuation_or_emoji` 的标点集合（中英文全角/半角）。
const PUNCTUATION: [char; 18] = [
    '，', ',', '。', '.', '！', '!', '“', '”', '"', '：', ':', '-', '－', '、', '[', ']', '【',
    '】',
];

/// 字符是否落在上游 emoji 码点区间内。
fn is_emoji(ch: char) -> bool {
    let cp = ch as u32;
    EMOJI_RANGES.iter().any(|&(lo, hi)| lo <= cp && cp <= hi)
}

fn is_punctuation_or_emoji(ch: char) -> bool {
    ch.is_whitespace() || PUNCTUATION.contains(&ch) || is_emoji(ch)
}

/// speaker JSON（`{"speaker":..,"content":..}`）中 `content` 的字符串值。
///
/// 上游只在 `trim` 后以 `{` 开头、`}` 结尾时尝试解析；解析失败或 `content` 不是字符串时
/// 回退原文（上游对非字符串 `content` 会抛 `TypeError`，这里显式选择容错）。
fn speaker_content(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Object(map)) => map
            .get("content")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        _ => None,
    }
}

/// 计算下行 `stt.text`：speaker JSON 取 `content`，再剥除首尾空白/标点/emoji。
///
/// 返回值可能为空（输入全是标点/空白/emoji），调用方负责丢弃空结果。
pub fn sanitize_stt_text(raw: &str) -> String {
    let display = speaker_content(raw).unwrap_or_else(|| raw.to_string());
    let chars: Vec<char> = display.chars().collect();
    let start = chars
        .iter()
        .position(|ch| !is_punctuation_or_emoji(*ch))
        .unwrap_or(chars.len());
    let end = chars
        .iter()
        .rposition(|ch| !is_punctuation_or_emoji(*ch))
        .map_or(start, |idx| idx + 1);
    chars[start..end].iter().collect()
}

/// 删除文本中全部 emoji 与 `\n`（上游 `check_emoji`），用于 `tts` 的 `text` 字段。
pub fn strip_emoji(text: &str) -> String {
    text.chars()
        .filter(|ch| !is_emoji(*ch) && *ch != '\n')
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_trailing_chinese_period() {
        assert_eq!(sanitize_stt_text("你好，我是小鸿。"), "你好，我是小鸿");
    }

    #[test]
    fn strips_leading_emoji_and_trailing_bang() {
        assert_eq!(sanitize_stt_text("🙂你好！"), "你好");
    }

    #[test]
    fn keeps_interior_punctuation_and_emoji() {
        assert_eq!(sanitize_stt_text("你好，世界。"), "你好，世界");
        assert_eq!(sanitize_stt_text("你🙂好"), "你🙂好");
    }

    #[test]
    fn punctuation_or_whitespace_only_becomes_empty() {
        for raw in ["。！，", "\"  \"", "  。，!  ", "\t\n", "🙂", ""] {
            assert_eq!(sanitize_stt_text(raw), "", "raw={raw:?}");
        }
    }

    /// 上游标点集合是白名单，`？`/`；`/`…` 不在其中：`。！？` 清洗后保留 `？`（非空）。
    /// 该边界必须与上游逐字一致，不得擅自扩大集合（docs/knowledge/02 §9.9）。
    #[test]
    fn punctuation_set_matches_upstream_whitelist_exactly() {
        assert_eq!(sanitize_stt_text("。！？"), "？");
        assert_eq!(sanitize_stt_text("！？"), "？");
        assert_eq!(
            sanitize_stt_text("「好」"),
            "「好」",
            "直角引号不在上游集合内"
        );
    }

    #[test]
    fn speaker_json_only_keeps_content() {
        assert_eq!(sanitize_stt_text(r#"{"speaker":"x","content":"y"}"#), "y");
        assert_eq!(
            sanitize_stt_text(r#"{"speaker":"小明","content":"你好，我是小鸿。"}"#),
            "你好，我是小鸿"
        );
    }

    #[test]
    fn malformed_or_incomplete_json_falls_back_to_raw_text() {
        assert_eq!(sanitize_stt_text("{不是JSON}"), "{不是JSON}");
        assert_eq!(
            sanitize_stt_text(r#"{"speaker":"x"}"#),
            r#"{"speaker":"x"}"#
        );
        assert_eq!(
            sanitize_stt_text(r#"{"speaker":"x","content":123}"#),
            r#"{"speaker":"x","content":123}"#
        );
    }

    #[test]
    fn emoji_range_boundaries_match_upstream() {
        for ch in [
            '\u{1F642}',
            '\u{1F300}',
            '\u{1F680}',
            '\u{1F900}',
            '\u{1FA70}',
            '\u{2600}',
            '\u{2700}',
        ] {
            assert!(is_emoji(ch), "{ch:?} 应判为 emoji");
        }
        for ch in ['a', '你', '。', '\u{1F200}', '\u{2100}'] {
            assert!(!is_emoji(ch), "{ch:?} 不应判为 emoji");
        }
    }

    #[test]
    fn strip_emoji_removes_all_emoji_and_newlines() {
        assert_eq!(strip_emoji("你好🙂"), "你好");
        assert_eq!(strip_emoji("第一行\n第二行"), "第一行第二行");
        assert_eq!(strip_emoji("🙂完全是表情😭"), "完全是表情");
        assert_eq!(
            strip_emoji("你好！"),
            "你好！",
            "标点不在 check_emoji 范围内"
        );
    }
}
