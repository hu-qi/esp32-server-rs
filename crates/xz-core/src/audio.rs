use serde::{Deserialize, Serialize};

/// 音频参数。对应协议 hello 报文中的 `audio_params`。
///
/// 上游默认 24000Hz/单声道/60ms（ESP32 设备），小鸿设备固定 16000Hz/单声道/40ms，
/// 因此这里不写死默认值，由配置与设备 hello 协商决定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioParams {
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_duration: u32,
    #[serde(default = "default_format")]
    pub format: String,
}

fn default_format() -> String {
    "opus".to_string()
}

impl AudioParams {
    /// 每帧毫秒数对应的 PCM 采样点数（16bit 单声道）。
    pub fn samples_per_frame(&self) -> usize {
        (self.sample_rate as usize * self.frame_duration as usize) / 1000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_per_frame_matches_frame_duration() {
        let p = AudioParams {
            sample_rate: 16000,
            channels: 1,
            frame_duration: 40,
            format: "opus".into(),
        };
        assert_eq!(p.samples_per_frame(), 640);
        let p = AudioParams {
            sample_rate: 24000,
            channels: 1,
            frame_duration: 60,
            format: "opus".into(),
        };
        assert_eq!(p.samples_per_frame(), 1440);
    }
}
