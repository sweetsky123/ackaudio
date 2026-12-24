//! 接收端抖动缓冲、丢包隐藏与时间线恢复。
//!
//! 数据路径使用固定容量的环形缓冲区，收包和播放期间不做堆分配。

use std::time::{Duration, Instant};

use ackaudio_proto::SAMPLE_RATE;

/// 连续丢掉超过 20 个包时不再隐藏，直接重新对齐时间线。
const MAX_LOSS_PACKETS: u32 = 20;
const STREAM_SWITCH_GRACE: Duration = Duration::from_millis(500);
const ACTIVE_TIMEOUT: Duration = Duration::from_secs(1);
pub(crate) const MIN_BUFFER_MS: u32 = 10;
pub(crate) const MAX_BUFFER_MS: u32 = 200;
const AUTO_RAISE_STEP_MS: u32 = 5;
const AUTO_MAX_MS: u32 = 60;
const DECAY_STABLE_MS: u64 = 30;
const DECAY_STABLE_FRAMES: u64 = DECAY_STABLE_MS * SAMPLE_RATE as u64;

/// 200 ms 目标缓冲最多保存 3 倍帧数，再加一个数据包和隐藏余量。
/// 32768 帧可以覆盖全部合法状态，避免热路径扩容。
const RING_FRAMES: usize = 32_768;
const RING_SAMPLES: usize = RING_FRAMES * 2;
const RING_MASK: usize = RING_SAMPLES - 1;

pub const STATS_LEN: usize = 8;

struct SampleRing {
    data: Vec<i16>,
    head: usize,
    len: usize,
}

impl SampleRing {
    fn new() -> Self {
        debug_assert!(RING_SAMPLES.is_power_of_two());
        Self {
            data: vec![0; RING_SAMPLES],
            head: 0,
            len: 0,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    /// 追加样本并返回为了腾出空间而丢弃的最旧样本数。
    fn push_slice(&mut self, samples: &[i16]) -> usize {
        if samples.len() > RING_SAMPLES {
            let keep = &samples[samples.len() - RING_SAMPLES..];
            return samples.len() - RING_SAMPLES + self.push_slice(keep);
        }
        let overflow = (self.len + samples.len()).saturating_sub(RING_SAMPLES);
        if overflow > 0 {
            self.skip(overflow);
        }
        let tail = (self.head + self.len) & RING_MASK;
        let first = (RING_SAMPLES - tail).min(samples.len());
        self.data[tail..tail + first].copy_from_slice(&samples[..first]);
        let rest = samples.len() - first;
        if rest > 0 {
            self.data[..rest].copy_from_slice(&samples[first..]);
        }
        self.len += samples.len();
        overflow
    }

    /// 丢弃最旧的样本。
    fn skip(&mut self, count: usize) {
        let count = count.min(self.len);
        if count >= self.len {
            self.clear();
            return;
        }
        self.head = (self.head + count) & RING_MASK;
        self.len -= count;
    }

    /// 按到达顺序取出 `out.len()` 个样本。调用方保证数量足够。
    fn pop_into(&mut self, out: &mut [i16]) {
        debug_assert!(out.len() <= self.len);
        let first = (RING_SAMPLES - self.head).min(out.len());
        out[..first].copy_from_slice(&self.data[self.head..self.head + first]);
        let rest = out.len() - first;
        if rest > 0 {
            out[first..].copy_from_slice(&self.data[..rest]);
        }
        self.head = (self.head + out.len()) & RING_MASK;
        self.len -= out.len();
    }
}

pub struct JitterBuffer {
    samples: SampleRing,
    target_frames: usize,
    base_target_frames: usize,
    auto_max_frames: usize,
    wired_fast: bool,
    link_wired: bool,
    stable_frames: u64,
    started: bool,
    stream_id: u32,
    synced: bool,
    next_seq: u32,
    next_ts: u32,
    last_frame: [i16; 2],
    conceal_gain: f32,
    last_packet_at: Option<Instant>,
    packets: u64,
    lost: u64,
    underruns: u64,
    dropped: u64,
}

impl JitterBuffer {
    pub fn new(target_ms: u32) -> Self {
        let target_frames = ms_to_frames(target_ms);
        Self {
            samples: SampleRing::new(),
            target_frames,
            base_target_frames: target_frames,
            auto_max_frames: auto_max_frames(target_ms),
            wired_fast: false,
            link_wired: false,
            stable_frames: 0,
            started: false,
            stream_id: 0,
            synced: false,
            next_seq: 0,
            next_ts: 0,
            last_frame: [0, 0],
            conceal_gain: 1.0,
            last_packet_at: None,
            packets: 0,
            lost: 0,
            underruns: 0,
            dropped: 0,
        }
    }

    pub fn set_target_ms(&mut self, ms: u32) {
        let frames = ms_to_frames(ms);
        self.base_target_frames = frames;
        self.target_frames = frames;
        self.auto_max_frames = auto_max_frames(ms);
        self.stable_frames = 0;
    }

    /// 是否启用高风险有线策略：USB 链路稳定后逐步降回用户缓冲。
    pub fn set_wired_fast(&mut self, enabled: bool) {
        self.wired_fast = enabled;
        self.stable_frames = 0;
    }

    /// 记录当前流来自 USB TCP 还是无线 UDP。
    pub fn set_link_wired(&mut self, wired: bool) {
        if self.link_wired != wired {
            self.link_wired = wired;
            self.stable_frames = 0;
        }
    }

    #[must_use]
    pub fn buffered_frames(&self) -> usize {
        self.samples.len() / 2
    }

    /// 写入一个已按序到达的音频包。`pcm` 为交错立体声 S16。
    pub fn push_packet(
        &mut self,
        stream_id: u32,
        sequence: u32,
        timestamp_frames: u32,
        pcm: &[i16],
        now: Instant,
    ) {
        if pcm.len() < 2 || !pcm.len().is_multiple_of(2) {
            return;
        }
        let frames = pcm.len() / 2;
        if frames == 0 || frames > u16::MAX as usize {
            return;
        }
        let packet_frames = frames as u32;

        if !self.synced || self.stream_id != stream_id {
            if self.synced
                && self.stream_id != stream_id
                && self
                    .last_packet_at
                    .is_some_and(|last| now.saturating_duration_since(last) < STREAM_SWITCH_GRACE)
            {
                return;
            }
            self.start_stream(stream_id);
            self.last_packet_at = Some(now);
            self.packets += 1;
            self.accept_packet(sequence, timestamp_frames, pcm);
            return;
        }

        self.last_packet_at = Some(now);
        let seq_diff = sequence.wrapping_sub(self.next_seq) as i32;
        if seq_diff == 0 {
            if timestamp_frames == self.next_ts {
                self.packets += 1;
                self.accept_packet(sequence, timestamp_frames, pcm);
            } else {
                self.packets += 1;
                self.restart_timeline(sequence, timestamp_frames, pcm);
            }
            return;
        }
        if seq_diff > 0 && seq_diff <= MAX_LOSS_PACKETS as i32 {
            let gap = seq_diff as u32;
            let expected_ts = self.next_ts.wrapping_add(gap.wrapping_mul(packet_frames));
            if timestamp_frames == expected_ts {
                for _ in 0..gap {
                    self.conceal_packet(frames);
                }
                self.lost += u64::from(gap);
                self.packets += 1;
                self.accept_packet(sequence, timestamp_frames, pcm);
            } else {
                self.packets += 1;
                self.restart_timeline(sequence, timestamp_frames, pcm);
            }
            return;
        }
        if seq_diff > MAX_LOSS_PACKETS as i32 {
            self.packets += 1;
            self.restart_timeline(sequence, timestamp_frames, pcm);
        }
        // 迟到的重复包直接丢弃
    }

    /// 尝试填充 `out`。缓冲不足时返回 `None`，欠载时返回静音。
    pub fn try_read(&mut self, out: &mut [i16]) -> Option<usize> {
        let frames = out.len() / 2;
        if frames == 0 {
            return Some(0);
        }
        if !self.started {
            if self.buffered_frames() >= self.target_frames {
                self.started = true;
            } else {
                return None;
            }
        }
        let required = frames * 2;
        if self.samples.len() >= required {
            self.samples.pop_into(&mut out[..required]);
            self.note_stable_frames(frames);
            return Some(frames);
        }
        self.started = false;
        self.underruns += 1;
        self.stable_frames = 0;
        self.raise_target_after_underrun();
        self.samples.clear();
        out.fill(0);
        Some(frames)
    }

    #[must_use]
    pub fn stats(&self, now: Instant) -> [i64; STATS_LEN] {
        let active = self
            .last_packet_at
            .is_some_and(|last| now.saturating_duration_since(last) < ACTIVE_TIMEOUT);
        [
            self.buffered_frames() as i64,
            self.target_frames as i64,
            self.packets as i64,
            self.lost as i64,
            self.underruns as i64,
            self.dropped as i64,
            i64::from(active),
            0,
        ]
    }

    /// 欠载后小幅上调目标缓冲，最多到 60 ms。
    fn raise_target_after_underrun(&mut self) {
        let step = frames_for_ms(AUTO_RAISE_STEP_MS);
        self.target_frames = (self.target_frames + step).min(self.auto_max_frames);
    }

    /// 有线极速模式下，连续稳定播放 30 秒后向用户设定值回落 5 ms。
    fn note_stable_frames(&mut self, frames: usize) {
        if !(self.wired_fast && self.link_wired) || self.target_frames <= self.base_target_frames {
            self.stable_frames = 0;
            return;
        }
        self.stable_frames = self.stable_frames.saturating_add(frames as u64);
        if self.stable_frames >= DECAY_STABLE_FRAMES {
            let step = frames_for_ms(AUTO_RAISE_STEP_MS);
            self.target_frames = self
                .target_frames
                .saturating_sub(step)
                .max(self.base_target_frames);
            self.stable_frames = 0;
        }
    }

    fn start_stream(&mut self, stream_id: u32) {
        self.samples.clear();
        self.started = false;
        self.stream_id = stream_id;
        self.synced = false;
        self.next_seq = 0;
        self.next_ts = 0;
        self.last_frame = [0, 0];
        self.conceal_gain = 1.0;
    }

    fn restart_timeline(&mut self, sequence: u32, timestamp_frames: u32, pcm: &[i16]) {
        // 采集暂停或发送端重启。清空旧缓冲，重新积累目标延迟。
        self.samples.clear();
        self.started = false;
        self.synced = true;
        self.conceal_gain = 1.0;
        self.accept_packet(sequence, timestamp_frames, pcm);
    }

    fn accept_packet(&mut self, sequence: u32, timestamp_frames: u32, pcm: &[i16]) {
        let frames = pcm.len() / 2;
        self.synced = true;
        self.conceal_gain = 1.0;
        let dropped_samples = self.samples.push_slice(pcm);
        self.dropped += (dropped_samples / 2) as u64;
        if frames > 0 {
            self.last_frame = [pcm[pcm.len() - 2], pcm[pcm.len() - 1]];
        }
        self.next_seq = sequence.wrapping_add(1);
        self.next_ts = timestamp_frames.wrapping_add(frames as u32);
        self.trim_overflow();
    }

    fn conceal_packet(&mut self, frames: usize) {
        if frames == 0 {
            return;
        }
        let gain = self.conceal_gain;
        for i in 0..frames {
            let fade = 1.0 - (i as f32 + 1.0) / frames as f32;
            let factor = (gain * fade).clamp(0.0, 1.0);
            let left = (self.last_frame[0] as f32 * factor).round() as i16;
            let right = (self.last_frame[1] as f32 * factor).round() as i16;
            let dropped_samples = self.samples.push_slice(&[left, right]);
            self.dropped += (dropped_samples / 2) as u64;
        }
        self.conceal_gain *= 0.5;
        self.trim_overflow();
    }

    fn trim_overflow(&mut self) {
        let max_frames = (self.target_frames * 3).max(self.target_frames + 480);
        let buffered = self.buffered_frames();
        if buffered > max_frames {
            let excess_frames = buffered - max_frames;
            self.samples.skip(excess_frames * 2);
            self.dropped += excess_frames as u64;
        }
    }
}

fn frames_for_ms(ms: u32) -> usize {
    (ms as usize * SAMPLE_RATE as usize) / 1000
}

fn ms_to_frames(ms: u32) -> usize {
    frames_for_ms(ms.clamp(MIN_BUFFER_MS, MAX_BUFFER_MS))
}

fn auto_max_frames(target_ms: u32) -> usize {
    ms_to_frames(target_ms.max(AUTO_MAX_MS))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET_FRAMES: usize = 240;

    fn packet(value: i16) -> Vec<i16> {
        // 最后一帧带上标记值，便于检查隐藏帧。
        let mut pcm = vec![0i16; PACKET_FRAMES * 2];
        let last = pcm.len() - 2;
        pcm[last] = value;
        pcm[last + 1] = value;
        pcm
    }

    fn push(buf: &mut JitterBuffer, seq: u32, ts: u32) {
        buf.push_packet(7, seq, ts, &packet(1000), Instant::now());
    }

    #[test]
    fn ring_wraps_without_reordering() {
        let mut ring = SampleRing::new();
        let mut out = vec![0i16; 4800];
        for round in 0..40i32 {
            let base = (round * 4800) as i16;
            let source: Vec<i16> = (0..4800).map(|i| base.wrapping_add(i as i16)).collect();
            assert_eq!(ring.push_slice(&source), 0);
            ring.pop_into(&mut out);
            assert_eq!(out, source, "第 {round} 轮环形回绕后顺序错误");
        }
    }

    #[test]
    fn ring_reports_oldest_samples_on_overflow() {
        let mut ring = SampleRing::new();
        let full = vec![7i16; RING_SAMPLES];
        assert_eq!(ring.push_slice(&full), 0);
        let extra = [9i16; 4];
        assert_eq!(ring.push_slice(&extra), 4);
        assert_eq!(ring.len(), RING_SAMPLES);
        let mut out = vec![0i16; 2];
        ring.pop_into(&mut out);
        assert_eq!(out, [7, 7]);
    }

    #[test]
    fn ten_ms_target_starts_after_two_packets() {
        let mut buf = JitterBuffer::new(10);
        let mut out = vec![0i16; 240 * 2];
        push(&mut buf, 0, 0);
        assert_eq!(buf.try_read(&mut out), None);
        push(&mut buf, 1, 240);
        assert_eq!(buf.try_read(&mut out), Some(240));
    }

    #[test]
    fn waits_for_target_before_playing() {
        let mut buf = JitterBuffer::new(15); // 720 帧，3 个包
        let mut out = vec![0i16; 480 * 2];
        push(&mut buf, 0, 0);
        push(&mut buf, 1, 240);
        assert_eq!(buf.try_read(&mut out), None);
        push(&mut buf, 2, 480);
        assert_eq!(buf.try_read(&mut out), Some(480));
        assert_eq!(buf.buffered_frames(), 240);
    }

    #[test]
    fn underrun_returns_silence_and_rebuffers() {
        let mut buf = JitterBuffer::new(15);
        for seq in 0..3 {
            push(&mut buf, seq, seq * 240);
        }
        let mut out = vec![123i16; 480 * 2];
        assert_eq!(buf.try_read(&mut out), Some(480));
        assert_eq!(buf.try_read(&mut out), Some(480));
        assert!(out.iter().all(|s| *s == 0));
        let stats = buf.stats(Instant::now());
        assert_eq!(stats[4], 1, "应记录一次欠载");
        assert_eq!(stats[1], 960, "欠载后目标缓冲从 15 ms 自动升到 20 ms");
        assert_eq!(buf.buffered_frames(), 0);
    }

    #[test]
    fn adaptive_target_rises_to_cap_and_resets_with_user_value() {
        let mut buf = JitterBuffer::new(10);
        for _ in 0..20 {
            buf.raise_target_after_underrun();
        }
        assert_eq!(buf.stats(Instant::now())[1], 2_880, "自动目标上限为 60 ms");
        buf.set_target_ms(25);
        assert_eq!(buf.stats(Instant::now())[1], 1_200, "手动设置后回到用户值");
        buf.set_target_ms(80);
        buf.raise_target_after_underrun();
        assert_eq!(
            buf.stats(Instant::now())[1],
            3_840,
            "用户值高于上限时不自动改变"
        );
    }

    #[test]
    fn lost_packet_is_concealed_and_timeline_continues() {
        let mut buf = JitterBuffer::new(15);
        push(&mut buf, 0, 0);
        // 缺少序号 1，直接到序号 2，时间戳同步跳过 240 帧。
        push(&mut buf, 2, 480);
        assert_eq!(buf.buffered_frames(), 720, "首包、隐藏包和当前包各 240 帧");
        let stats = buf.stats(Instant::now());
        assert_eq!(stats[3], 1);
        assert_eq!(stats[2], 2);
        // 后续包正常衔接。
        push(&mut buf, 3, 720);
        assert_eq!(buf.buffered_frames(), 960);
    }

    #[test]
    fn timestamp_jump_rebuffers_without_loss_count() {
        let mut buf = JitterBuffer::new(15);
        push(&mut buf, 0, 0);
        push(&mut buf, 1, 240);
        // 采集暂停 1 秒后继续，序号连续但时间戳跳变。
        push(&mut buf, 2, 48_240);
        assert_eq!(buf.buffered_frames(), 240, "旧缓冲应清空");
        let stats = buf.stats(Instant::now());
        assert_eq!(stats[3], 0, "暂停不算丢包");
        let mut out = vec![0i16; 480 * 2];
        assert_eq!(buf.try_read(&mut out), None, "重新积累目标延迟");
    }

    #[test]
    fn late_and_duplicate_packets_are_dropped() {
        let mut buf = JitterBuffer::new(15);
        push(&mut buf, 0, 0);
        push(&mut buf, 1, 240);
        push(&mut buf, 1, 240);
        push(&mut buf, 0, 0);
        assert_eq!(buf.buffered_frames(), 480);
        assert_eq!(buf.stats(Instant::now())[3], 0);
    }

    #[test]
    fn overflow_is_trimmed_to_bound_latency() {
        let mut buf = JitterBuffer::new(15);
        for seq in 0..30 {
            push(&mut buf, seq, seq * 240);
        }
        let max_frames = 720 * 3;
        assert!(buf.buffered_frames() <= max_frames);
        assert!(buf.stats(Instant::now())[5] > 0);
    }

    #[test]
    fn other_stream_is_ignored_until_grace_expires() {
        let mut buf = JitterBuffer::new(15);
        let t0 = Instant::now();
        buf.push_packet(1, 0, 0, &packet(100), t0);
        buf.push_packet(2, 0, 0, &packet(200), t0 + Duration::from_millis(100));
        let stats = buf.stats(t0 + Duration::from_millis(200));
        assert_eq!(stats[2], 1, "短时间内忽略另一路流");
        buf.push_packet(2, 0, 0, &packet(200), t0 + Duration::from_millis(600));
        let stats = buf.stats(t0 + Duration::from_millis(600));
        assert_eq!(stats[2], 2, "旧流超时后接受新流");
        assert_eq!(buf.buffered_frames(), 240);
    }
    #[test]
    fn wired_fast_decays_to_base_after_stable_playback() {
        let mut buf = JitterBuffer::new(10);
        buf.raise_target_after_underrun();
        assert_eq!(buf.stats(Instant::now())[1], 720);
        buf.set_wired_fast(true);
        buf.set_link_wired(true);
        buf.note_stable_frames(DECAY_STABLE_FRAMES as usize - 1);
        assert_eq!(buf.stats(Instant::now())[1], 720);
        buf.note_stable_frames(1);
        assert_eq!(
            buf.stats(Instant::now())[1],
            480,
            "稳定 30 秒后回落到用户 10 ms"
        );
        buf.set_link_wired(false);
        buf.raise_target_after_underrun();
        buf.note_stable_frames(DECAY_STABLE_FRAMES as usize * 2);
        assert_eq!(buf.stats(Instant::now())[1], 720, "无线链路不自动回落");
        buf.set_link_wired(true);
        buf.set_wired_fast(false);
        buf.note_stable_frames(DECAY_STABLE_FRAMES as usize * 2);
        assert_eq!(buf.stats(Instant::now())[1], 720, "关闭选项后不自动回落");
    }

    #[test]
    fn sequence_and_timestamp_wrap_are_continuous() {
        let mut buf = JitterBuffer::new(10);
        let start_ts = u32::MAX - 239;
        buf.push_packet(7, u32::MAX, start_ts, &packet(1), Instant::now());
        buf.push_packet(7, 0, start_ts.wrapping_add(240), &packet(2), Instant::now());
        assert_eq!(buf.buffered_frames(), 480);
        assert_eq!(buf.stats(Instant::now())[3], 0, "回绕不算丢包");
        buf.push_packet(7, 1, start_ts.wrapping_add(480), &packet(3), Instant::now());
        assert_eq!(buf.buffered_frames(), 720);
    }

    #[test]
    fn empty_or_odd_pcm_is_ignored() {
        let mut buf = JitterBuffer::new(10);
        buf.push_packet(7, 0, 0, &[], Instant::now());
        buf.push_packet(7, 0, 0, &[1i16, 2, 3], Instant::now());
        assert_eq!(buf.buffered_frames(), 0);
        assert_eq!(buf.stats(Instant::now())[2], 0);
    }

    #[test]
    fn buffer_target_clamps_to_supported_range() {
        let mut buf = JitterBuffer::new(1);
        assert_eq!(buf.stats(Instant::now())[1], 480, "下限 10 ms");
        buf.set_target_ms(999);
        assert_eq!(buf.stats(Instant::now())[1], 9_600, "上限 200 ms");
    }
}
