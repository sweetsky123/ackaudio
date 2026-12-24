//! Android 接收服务：UDP 与 USB TCP 收包、发现应答与共享抖动缓冲。

use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ackaudio_proto::{
    AUDIO_HEADER_LEN, AUDIO_PACKET_LEN, CHANNELS, DISCOVERY_PACKET_MAX_LEN, DiscoveryPacket,
    FRAMES_PER_PACKET, MAX_AUDIO_PAYLOAD_BYTES, SAMPLES_PER_PACKET, encode_discovery_response,
    parse_audio_packet, parse_discovery_packet, sanitize_name,
};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::net::{TcpListener as TokioTcpListener, TcpStream, UdpSocket as TokioUdpSocket};
use tokio::time::MissedTickBehavior;

use crate::jitter::{JitterBuffer, STATS_LEN};

pub(crate) const MAX_READ_FRAMES: usize = 1920;

pub struct Shared {
    buffer: Mutex<JitterBuffer>,
    cv: Condvar,
    running: AtomicBool,
    waiting: AtomicBool,
    link_kind: AtomicU8,
}

impl Shared {
    pub fn new(target_ms: u32) -> Self {
        Self {
            buffer: Mutex::new(JitterBuffer::new(target_ms)),
            cv: Condvar::new(),
            running: AtomicBool::new(true),
            waiting: AtomicBool::new(false),
            link_kind: AtomicU8::new(0),
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
        self.cv.notify_all();
    }

    /// `wired` 为 true 表示包来自 USB TCP，否则来自无线 UDP。
    pub fn push(&self, header: ackaudio_proto::AudioHeader, pcm: &[i16], wired: bool) {
        if !self.running.load(Ordering::Acquire) {
            return;
        }
        self.link_kind
            .store(if wired { 2 } else { 1 }, Ordering::Relaxed);
        let mut buffer = self.buffer.lock().expect("jitter buffer mutex poisoned");
        buffer.set_link_wired(wired);
        buffer.push_packet(
            header.stream_id,
            header.sequence,
            header.timestamp_frames,
            pcm,
            Instant::now(),
        );
        drop(buffer);
        // 只有音频线程阻塞在条件变量时才唤醒，避免每个包都做一次无效通知。
        if self.waiting.swap(false, Ordering::AcqRel) {
            self.cv.notify_one();
        }
    }

    pub fn read(&self, out: &mut [i16]) -> usize {
        let mut buffer = self.buffer.lock().expect("jitter buffer mutex poisoned");
        loop {
            if !self.running.load(Ordering::Acquire) {
                return 0;
            }
            if let Some(frames) = buffer.try_read(out) {
                return frames;
            }
            self.waiting.store(true, Ordering::Release);
            buffer = self
                .cv
                .wait(buffer)
                .expect("jitter buffer mutex poisoned while waiting");
            self.waiting.store(false, Ordering::Relaxed);
        }
    }

    pub fn set_target_ms(&self, ms: u32) {
        {
            let mut buffer = self.buffer.lock().expect("jitter buffer mutex poisoned");
            buffer.set_target_ms(ms);
        }
        self.cv.notify_all();
    }

    pub fn set_wired_fast(&self, enabled: bool) {
        let mut buffer = self.buffer.lock().expect("jitter buffer mutex poisoned");
        buffer.set_wired_fast(enabled);
    }

    #[must_use]
    pub fn stats(&self) -> [i64; STATS_LEN] {
        let mut stats = self
            .buffer
            .lock()
            .expect("jitter buffer mutex poisoned")
            .stats(Instant::now());
        stats[7] = i64::from(self.link_kind.load(Ordering::Relaxed));
        stats
    }
}

pub fn run(
    shared: Arc<Shared>,
    data_std: UdpSocket,
    tcp_std: TcpListener,
    disc_std: Option<UdpSocket>,
    device_name: String,
    data_port: u16,
    stop: Arc<AtomicBool>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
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
        let tcp_listener = match TokioTcpListener::from_std(tcp_std) {
            Ok(listener) => listener,
            Err(_) => return,
        };
        let discovery = disc_std.and_then(|socket| TokioUdpSocket::from_std(socket).ok());

        let tcp_shared = Arc::clone(&loop_shared);
        let _tcp_task = tokio::spawn(async move {
            while let Ok((stream, _peer)) = tcp_listener.accept().await {
                let _ = stream.set_nodelay(true);
                handle_tcp_stream(stream, &tcp_shared).await;
            }
        });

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
                    if let Ok((len, _source)) = result
                        && let Ok(packet) = parse_audio_packet(&data_buf[..len])
                    {
                        let frames = usize::from(packet.header.frames);
                        let samples = frames * CHANNELS;
                        if frames <= FRAMES_PER_PACKET
                            && samples <= pcm.len()
                            && packet.decode_pcm(&mut pcm[..samples]).is_ok()
                        {
                            loop_shared.push(packet.header, &pcm[..samples], false);
                        }
                    }
                }
                result = recv_discovery(discovery.as_ref(), &mut disc_buf) => {
                    let mut response = [0u8; DISCOVERY_PACKET_MAX_LEN];
                    if let Some(Ok((len, source))) = result
                        && matches!(parse_discovery_packet(&disc_buf[..len]), Ok(DiscoveryPacket::Request))
                        && let Some(socket) = discovery.as_ref()
                        && let Ok(n) = encode_discovery_response(&mut response, data_port, &name)
                    {
                        let _ = socket.send_to(&response[..n], source).await;
                    }
                }
                _ = tick.tick() => {}
            }
        }
    });
    shared.stop();
}

async fn handle_tcp_stream(stream: TcpStream, shared: &Shared) {
    // 一次缓冲多个包，减少 USB 转发高频小包读取的系统调用。
    let mut reader = BufReader::with_capacity(4096, stream);
    let mut packet = [0u8; AUDIO_PACKET_LEN];
    let mut pcm = [0i16; SAMPLES_PER_PACKET];
    loop {
        if reader
            .read_exact(&mut packet[..AUDIO_HEADER_LEN])
            .await
            .is_err()
        {
            break;
        }
        let payload_len = usize::from(u16::from_le_bytes([packet[22], packet[23]]));
        if payload_len > MAX_AUDIO_PAYLOAD_BYTES {
            break;
        }
        let total = AUDIO_HEADER_LEN + payload_len;
        if reader
            .read_exact(&mut packet[AUDIO_HEADER_LEN..total])
            .await
            .is_err()
        {
            break;
        }
        let Ok(parsed) = parse_audio_packet(&packet[..total]) else {
            continue;
        };
        let frames = usize::from(parsed.header.frames);
        let samples = frames * CHANNELS;
        if frames <= FRAMES_PER_PACKET
            && samples <= pcm.len()
            && parsed.decode_pcm(&mut pcm[..samples]).is_ok()
        {
            shared.push(parsed.header, &pcm[..samples], true);
        }
    }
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
