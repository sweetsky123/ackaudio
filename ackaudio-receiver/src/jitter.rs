//! 接收端抖动缓冲、丢包隐藏与时间线恢复。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ackaudio_proto::SAMPLE_RATE;

/// 连续丢掉超过 20 个包时不再隐藏，直接重新对齐时间线。
const MAX_LOSS_PACKETS: u32 = 20;
const STREAM_SWITCH_GRACE: Duration = Duration::from_millis(500);
const ACTIVE_TIMEOUT: Duration = Duration::from_secs(1);
const MIN_BUFFER_MS: u32 = 15;
const MAX_BUFFER_MS: u32 = 200;

pub const STATS_LEN: usize = 8;

pub struct JitterBuffer {
    samples: VecDeque<i16>,
    target_frames: usize,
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
        Self {
            samples: VecDeque::with_capacity(SAMPLE_RATE as usize),
            target_frames: ms_to_frames(target_ms),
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
        self.target_frames = ms_to_frames(ms);
    }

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
        if self.buffered_frames() >= frames {
            for sample in out.iter_mut().take(frames * 2) {
                *sample = self.samples.pop_front().unwrap_or(0);
            }
            return Some(frames);
        }
        self.started = false;
        self.underruns += 1;
        self.samples.clear();
        out.fill(0);
        Some(frames)
    }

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
        self.samples.extend(pcm.iter().copied());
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
            self.samples
                .push_back((self.last_frame[0] as f32 * factor).round() as i16);
            self.samples
                .push_back((self.last_frame[1] as f32 * factor).round() as i16);
        }
        self.conceal_gain *= 0.5;
        self.trim_overflow();
    }

    fn trim_overflow(&mut self) {
        let max_frames = (self.target_frames * 3).max(self.target_frames + 480);
        while self.buffered_frames() > max_frames {
            self.samples.pop_front();
            self.samples.pop_front();
            self.dropped += 1;
        }
    }
}

fn ms_to_frames(ms: u32) -> usize {
    let clamped = ms.clamp(MIN_BUFFER_MS, MAX_BUFFER_MS);
    (clamped as usize * SAMPLE_RATE as usize) / 1000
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
        assert_eq!(buf.buffered_frames(), 0);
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
}
