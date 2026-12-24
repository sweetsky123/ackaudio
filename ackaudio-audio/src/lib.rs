//! 发送端音频处理管线。
//!
//! 输入任意常见采样率的 S16 立体声，输出固定 48 kHz S16 立体声。
//! Rockbox 管线负责重采样、均衡、耳机串音与限幅。

use rockbox_dsp::{CROSSFEED_MEIER, CROSSFEED_OFF, Dsp, SOUND_CHAN_STEREO, compressor_settings};

/// 管线固定输出采样率。
pub const OUTPUT_SAMPLE_RATE: u32 = 48_000;

const EQ_CENTERS_HZ: [i32; 10] = [31, 62, 125, 250, 500, 1_000, 2_000, 4_000, 8_000, 16_000];
const EQ_Q: f32 = 0.7;

/// 发送端均衡预设。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EqPreset {
    #[default]
    Flat,
    Bass,
    Vocal,
    Soft,
}

impl EqPreset {
    /// 全部预设，顺序与界面展示一致。
    pub const ALL: [Self; 4] = [Self::Flat, Self::Bass, Self::Vocal, Self::Soft];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Flat => "直通",
            Self::Bass => "低音增强",
            Self::Vocal => "人声清晰",
            Self::Soft => "柔和耐听",
        }
    }

    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Bass => "bass",
            Self::Vocal => "vocal",
            Self::Soft => "soft",
        }
    }

    #[must_use]
    pub fn from_key(key: &str) -> Self {
        match key {
            "bass" => Self::Bass,
            "vocal" => Self::Vocal,
            "soft" => Self::Soft,
            _ => Self::Flat,
        }
    }

    /// 10 段增益，单位 dB。顺序与 Rockbox 频段一致。
    const fn gains_db(self) -> &'static [f32; 10] {
        match self {
            Self::Flat => &[0.0; 10],
            Self::Bass => &[4.0, 4.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            Self::Vocal => &[0.0, -1.0, -1.5, 0.0, 1.5, 2.5, 3.0, 1.5, 0.5, 0.0],
            Self::Soft => &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0, -2.0, -3.0, -4.0],
        }
    }

    /// 正增益总和作为 EQ 前级衰减，避免数字削波。
    fn precut_db(self) -> f32 {
        self.gains_db().iter().copied().fold(0.0f32, f32::max)
    }
}

/// 发送端音频处理配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineConfig {
    pub preset: EqPreset,
    pub crossfeed: bool,
    pub limiter: bool,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            preset: EqPreset::Flat,
            crossfeed: false,
            limiter: true,
        }
    }
}

/// Rockbox DSP 单例的封装。每条进程只能同时存在一个。
pub struct AudioPipeline {
    dsp: Option<Dsp>,
    output_rate: u32,
}

impl AudioPipeline {
    /// 按输入采样率和配置创建管线。
    pub fn new(input_rate: u32, config: PipelineConfig) -> Self {
        let mut dsp = Dsp::new(OUTPUT_SAMPLE_RATE);
        if input_rate != OUTPUT_SAMPLE_RATE {
            dsp.set_input_frequency(input_rate);
        }
        dsp.set_channel_config(SOUND_CHAN_STEREO);
        dsp.set_crossfeed(if config.crossfeed {
            CROSSFEED_MEIER
        } else {
            CROSSFEED_OFF
        });

        let gains = config.preset.gains_db();
        if config.preset == EqPreset::Flat {
            dsp.eq_enable(false);
        } else {
            for (band, gain_db) in gains.iter().enumerate() {
                dsp.set_eq_band(band, EQ_CENTERS_HZ[band], EQ_Q, *gain_db);
            }
            dsp.set_eq_precut(config.preset.precut_db());
            dsp.eq_enable(true);
        }

        if config.limiter {
            // 负阈值才启用。3 ms 预读，4 号比率即限幅。
            let limiter = compressor_settings {
                threshold: -1,
                makeup_gain: 0,
                ratio: 4,
                knee: 1,
                release_time: 80,
                attack_time: 5,
            };
            dsp.set_compressor(&limiter);
        } else {
            dsp.set_compressor(&compressor_settings::default());
        }

        Self {
            dsp: Some(dsp),
            output_rate: OUTPUT_SAMPLE_RATE,
        }
    }

    /// 创建不经过 DSP 的直通管线。要求输入已是 48 kHz 立体声 S16。
    #[must_use]
    pub fn passthrough() -> Self {
        Self {
            dsp: None,
            output_rate: OUTPUT_SAMPLE_RATE,
        }
    }

    #[must_use]
    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    #[must_use]
    pub fn is_passthrough(&self) -> bool {
        self.dsp.is_none()
    }

    /// 处理一段交错立体声 S16。输出由调用方复用缓冲区。
    pub fn process(&mut self, input: &[i16], out: &mut Vec<i16>) {
        out.clear();
        if input.is_empty() {
            return;
        }
        match &mut self.dsp {
            Some(dsp) => {
                dsp.process(input, out);
            }
            None => out.extend_from_slice(input),
        }
    }

    /// 丢弃管线内部缓冲。停止传输时调用。
    pub fn flush(&mut self) {
        if let Some(dsp) = &mut self.dsp {
            dsp.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rockbox_dsp::lock_pipeline;

    fn stereo_sine(hz: f64, amp: f64, frames: usize) -> Vec<i16> {
        (0..frames)
            .flat_map(|i| {
                let t = i as f64 / OUTPUT_SAMPLE_RATE as f64;
                let s = (amp * (2.0 * std::f64::consts::PI * hz * t).sin() * 32767.0) as i16;
                [s, s]
            })
            .collect()
    }

    fn peak(pcm: &[i16]) -> i32 {
        pcm.iter().map(|s| (*s as i32).abs()).max().unwrap_or(0)
    }

    #[test]
    fn flat_pipeline_keeps_sample_rate_and_signal() {
        let _guard = lock_pipeline();
        let mut pipeline = AudioPipeline::new(
            OUTPUT_SAMPLE_RATE,
            PipelineConfig {
                limiter: false,
                ..PipelineConfig::default()
            },
        );
        let input = stereo_sine(440.0, 0.2, 9_600);
        let mut out = Vec::new();
        pipeline.process(&input, &mut out);
        assert_eq!(out.len(), input.len());
        assert_eq!(pipeline.output_rate(), OUTPUT_SAMPLE_RATE);
        let in_peak = peak(&input);
        let out_peak = peak(&out);
        assert!(
            (in_peak - out_peak).abs() < 500,
            "峰值变化过大: {in_peak} -> {out_peak}"
        );
    }

    #[test]
    fn limiter_caps_hot_signal() {
        let _guard = lock_pipeline();
        let mut pipeline = AudioPipeline::new(
            OUTPUT_SAMPLE_RATE,
            PipelineConfig {
                preset: EqPreset::Flat,
                crossfeed: false,
                limiter: true,
            },
        );
        let input = stereo_sine(1_000.0, 1.4, 48_000);
        let mut out = Vec::new();
        pipeline.process(&input, &mut out);
        let out_peak = peak(&out);
        assert!(out_peak <= 32767, "输出溢出: {out_peak}");
        assert!(out_peak < 34_000, "限幅未生效: {out_peak}");
    }

    #[test]
    fn non_48k_input_produces_48k_output() {
        let _guard = lock_pipeline();
        let mut pipeline = AudioPipeline::new(
            44_100,
            PipelineConfig {
                preset: EqPreset::Flat,
                crossfeed: false,
                limiter: false,
            },
        );
        let input = stereo_sine(440.0, 0.2, 44_100);
        let mut out = Vec::new();
        pipeline.process(&input, &mut out);
        assert!(!out.is_empty());
        assert!(out.len() > input.len());
        assert!(out.len() < input.len() * 12 / 10 + 8192);
        assert_eq!(pipeline.output_rate(), OUTPUT_SAMPLE_RATE);
    }

    #[test]
    fn passthrough_copies_samples_unchanged() {
        let mut pipeline = AudioPipeline::passthrough();
        let input: Vec<i16> = (0..2048).map(|i| (i as i16).wrapping_mul(17)).collect();
        let mut out = Vec::new();
        pipeline.process(&input, &mut out);
        assert_eq!(out, input);
        pipeline.flush();
        assert_eq!(pipeline.output_rate(), OUTPUT_SAMPLE_RATE);
        assert!(pipeline.is_passthrough());
    }

    #[test]
    fn passthrough_handles_empty_and_extreme_samples() {
        let mut pipeline = AudioPipeline::passthrough();
        let mut out = vec![7i16; 4];
        pipeline.process(&[i16::MIN, i16::MAX, 0, -1], &mut out);
        assert_eq!(out, vec![i16::MIN, i16::MAX, 0, -1]);
        pipeline.process(&[], &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn preset_keys_round_trip() {
        for preset in EqPreset::ALL {
            assert_eq!(EqPreset::from_key(preset.key()), preset);
        }
        assert_eq!(EqPreset::from_key("unknown"), EqPreset::Flat);
    }
}
