//! Android 接收服务：UDP 收包、发现应答与抖动缓冲共享状态。

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ackaudio_proto::{
    CHANNELS, DISCOVERY_PACKET_MAX_LEN, FRAMES_PER_PACKET, DiscoveryPacket, SAMPLES_PER_PACKET,
    encode_discovery_response, parse_audio_packet, parse_discovery_packet, sanitize_name,
};
use tokio::net::UdpSocket as TokioUdpSocket;
use tokio::time::MissedTickBehavior;

use crate::jitter::{JitterBuffer, STATS_LEN};

const MAX_READ_FRAMES: usize = 1920;

pub struct Shared {
    buffer: Mutex<JitterBuffer>,
    cv: Condvar,
    running: AtomicBool,
}

impl Shared {
    pub fn new(target_ms: u32) -> Self {
        Self {
            buffer: Mutex::new(JitterBuffer::new(target_ms)),
            cv: Condvar::new(),
            running: AtomicBool::new(true),
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
        self.cv.notify_all();
    }

    pub fn push(&self, header: ackaudio_proto::AudioHeader, pcm: &[i16]) {
        if !self.running.load(Ordering::Acquire) {
            return;
        }
        let mut buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        buffer.push_packet(
            header.stream_id,
            header.sequence,
            header.timestamp_frames,
            pcm,
            Instant::now(),
        );
        drop(buffer);
        self.cv.notify_all();
    }

    pub fn read(&self, out: &mut [i16]) -> usize {
        let mut buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !self.running.load(Ordering::Acquire) {
                return 0;
            }
            if let Some(frames) = buffer.try_read(out) {
                return frames;
            }
            let (guard, _) = self
                .cv
                .wait_timeout(buffer, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            buffer = guard;
        }
    }

    pub fn set_target_ms(&self, ms: u32) {
        {
            let mut buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
            buffer.set_target_ms(ms);
        }
        self.cv.notify_all();
    }

    pub fn stats(&self) -> [i64; STATS_LEN] {
        let buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        buffer.stats(Instant::now())
    }
}

pub const MAX_READ_FRAMES_PUBLIC: usize = MAX_READ_FRAMES;

pub fn run(
    shared: Arc<Shared>,
    data_std: UdpSocket,
    disc_std: Option<UdpSocket>,
    device_name: String,
    data_port: u16,
    stop: Arc<AtomicBool>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(_) => {
            shared.stop();
            return;
        }
    };
    let name = sanitize_name(&device_name);
    let loop_shared = Arc::clone(&shared);

    runtime.block_on(async move {
        let data = match TokioUdpSocket::from_std(data_std) {
            Ok(socket) => socket,
            Err(_) => return,
        };
        let discovery = disc_std.and_then(|socket| TokioUdpSocket::from_std(socket).ok());
        let mut data_buf = [0u8; 2048];
        let mut disc_buf = [0u8; 512];
        let mut pcm = [0i16; SAMPLES_PER_PACKET];
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            tokio::select! {
                biased;
                result = data.recv_from(&mut data_buf) => {
                    if let Ok((len, _source)) = result {
                        if let Ok(packet) = parse_audio_packet(&data_buf[..len]) {
                            let frames = usize::from(packet.header.frames);
                            let samples = frames * CHANNELS;
                            if frames <= FRAMES_PER_PACKET
                                && samples <= pcm.len()
                                && packet.decode_pcm(&mut pcm[..samples]).is_ok()
                            {
                                loop_shared.push(packet.header, &pcm[..samples]);
                            }
                        }
                    }
                }
                result = recv_discovery(discovery.as_ref(), &mut disc_buf) => {
                    if let Some(Ok((len, source))) = result {
                        if matches!(parse_discovery_packet(&disc_buf[..len]), Ok(DiscoveryPacket::Request)) {
                            if let Some(socket) = discovery.as_ref() {
                                let mut response = [0u8; DISCOVERY_PACKET_MAX_LEN];
                                if let Ok(n) = encode_discovery_response(&mut response, data_port, &name) {
                                    let _ = socket.send_to(&response[..n], source).await;
                                }
                            }
                        }
                    }
                }
                _ = tick.tick() => {}
            }
        }
    });
    shared.stop();
}

async fn recv_discovery(
    socket: Option<&TokioUdpSocket>,
    buf: &mut [u8],
) -> Option<std::io::Result<(usize, SocketAddr)>> {
    match socket {
        Some(socket) => Some(socket.recv_from(buf).await),
        None => std::future::pending().await,
    }
}
