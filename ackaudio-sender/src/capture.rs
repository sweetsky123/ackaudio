//! Windows 系统音频回环采集与 UDP 发送。
//!
//! 采集默认播放设备的回环数据，优先使用事件驱动，系统不支持时退回
//! 2 ms 轮询。音频随后经过 rockbox-dsp 管线并按 5 ms 打包发送。

use std::net::{SocketAddr, UdpSocket};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use ackaudio_audio::{AudioPipeline, PipelineConfig};
use ackaudio_proto::{
    AUDIO_PACKET_LEN, CHANNELS, FRAMES_PER_PACKET, SAMPLES_PER_PACKET, encode_audio_packet,
};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{PCWSTR, PWSTR};

const LOOPBACK_BUFFER_MS: i64 = 50;
const HNS_PER_MS: i64 = 10_000;
const SILENT_FRAME_BATCH: usize = 2048;
const MAX_CAPTURE_CHANNELS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenderState {
    Starting,
    Running,
    Failed,
    Stopped,
}

#[derive(Debug, Clone)]
pub struct SenderSnapshot {
    pub state: SenderState,
    pub device_name: String,
    pub capture_format: String,
    pub event_mode: bool,
    pub packets: u64,
    pub bytes: u64,
    pub frames: u64,
    pub send_errors: u64,
    pub error: Option<String>,
}

impl SenderSnapshot {
    pub fn is_active(&self) -> bool {
        matches!(self.state, SenderState::Starting | SenderState::Running)
    }
}

#[derive(Debug, Clone)]
pub struct CaptureRequest {
    pub target: SocketAddr,
    pub config: PipelineConfig,
}

struct StatusInfo {
    state: SenderState,
    device_name: String,
    capture_format: String,
    event_mode: bool,
    error: Option<String>,
}

pub struct SenderShared {
    stop: AtomicBool,
    packets: AtomicU64,
    bytes: AtomicU64,
    frames: AtomicU64,
    send_errors: AtomicU64,
    status: Mutex<StatusInfo>,
}

impl SenderShared {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            packets: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            status: Mutex::new(StatusInfo {
                state: SenderState::Starting,
                device_name: String::new(),
                capture_format: String::new(),
                event_mode: false,
                error: None,
            }),
        }
    }

    fn set_running(&self, device_name: String, capture_format: String, event_mode: bool) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.state = SenderState::Running;
        status.device_name = device_name;
        status.capture_format = capture_format;
        status.event_mode = event_mode;
        status.error = None;
    }

    fn set_failed(&self, error: String) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.state = SenderState::Failed;
        status.error = Some(error);
    }

    fn set_stopped(&self) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if status.state != SenderState::Failed {
            status.state = SenderState::Stopped;
        }
    }

    pub fn snapshot(&self) -> SenderSnapshot {
        let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        SenderSnapshot {
            state: status.state,
            device_name: status.device_name.clone(),
            capture_format: status.capture_format.clone(),
            event_mode: status.event_mode,
            packets: self.packets.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            frames: self.frames.load(Ordering::Relaxed),
            send_errors: self.send_errors.load(Ordering::Relaxed),
            error: status.error.clone(),
        }
    }
}

pub struct SenderHandle {
    shared: Arc<SenderShared>,
    join: Option<JoinHandle<()>>,
}

impl SenderHandle {
    pub fn start(request: CaptureRequest) -> Self {
        let shared = Arc::new(SenderShared::new());
        let thread_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("ackaudio-capture".to_owned())
            .spawn(move || {
                if let Err(err) = run_sender(request, &thread_shared) {
                    thread_shared.set_failed(err);
                } else {
                    thread_shared.set_stopped();
                }
            });
        let join = match join {
            Ok(handle) => Some(handle),
            Err(err) => {
                shared.set_failed(format!("无法创建采集线程: {err}"));
                None
            }
        };
        Self { shared, join }
    }

    pub fn snapshot(&self) -> SenderSnapshot {
        self.shared.snapshot()
    }

    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.shared.set_stopped();
    }
}

impl Drop for SenderHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn random_stream_id() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let pid = std::process::id();
    let mixed = (nanos as u32) ^ ((nanos >> 32) as u32).rotate_left(13) ^ pid.rotate_left(7);
    if mixed == 0 { 1 } else { mixed }
}

fn run_sender(request: CaptureRequest, shared: &SenderShared) -> Result<(), String> {
    let socket =
        UdpSocket::bind(("0.0.0.0", 0)).map_err(|e| format!("创建 UDP 套接字失败: {e}"))?;
    // 非阻塞发送。网络拥塞时丢弃当前包，避免采集线程堆积延迟。
    socket
        .set_nonblocking(true)
        .map_err(|e| format!("设置 UDP 非阻塞失败: {e}"))?;

    let com = ComGuard::new()?;
    let format = unsafe { capture_loop(&socket, request, shared) };
    drop(com);
    format
}

unsafe fn capture_loop(
    socket: &UdpSocket,
    request: CaptureRequest,
    shared: &SenderShared,
) -> Result<(), String> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("打开音频设备枚举器失败: {e}"))?;
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .map_err(|e| format!("没有可用的默认播放设备: {e}"))?;
    let device_name =
        unsafe { endpoint_name(&device) }.unwrap_or_else(|| "默认播放设备".to_owned());
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("激活回环采集失败: {e}"))?;

    let mix_raw = unsafe { client.GetMixFormat() }.map_err(|e| format!("读取混音格式失败: {e}"))?;
    let _mix_guard = MixFormatGuard(mix_raw);
    let format = unsafe { read_wave_format(mix_raw) }?;

    let mut default_period = 0i64;
    let mut min_period = 0i64;
    let _ = unsafe { client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period)) };
    let period = if default_period > 0 {
        default_period
    } else {
        10 * HNS_PER_MS
    };
    let target_buffer = LOOPBACK_BUFFER_MS * HNS_PER_MS;
    let periods = (target_buffer + period - 1) / period;
    let buffer_duration = (periods * period).max(period * 2);

    let event_flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    let mut event: Option<EventGuard> = None;
    let mut event_mode = false;
    let event_init = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            event_flags,
            buffer_duration,
            0,
            mix_raw,
            None,
        )
    };
    match event_init {
        Ok(()) => {
            let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                .map_err(|e| format!("创建音频事件失败: {e}"))?;
            let guard = EventGuard(handle);
            unsafe { client.SetEventHandle(handle) }
                .map_err(|e| format!("绑定音频事件失败: {e}"))?;
            event = Some(guard);
            event_mode = true;
        }
        Err(_) => {
            unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    buffer_duration,
                    0,
                    mix_raw,
                    None,
                )
            }
            .map_err(|e| format!("启动回环采集失败: {e}"))?;
        }
    }

    let capture: IAudioCaptureClient =
        unsafe { client.GetService() }.map_err(|e| format!("获取采集接口失败: {e}"))?;
    let _timer = if event_mode {
        None
    } else {
        Some(TimerGuard::new(1))
    };
    unsafe { client.Start() }.map_err(|e| format!("启动音频采集失败: {e}"))?;

    let mut pipeline = AudioPipeline::new(format.sample_rate, request.config);
    let mut converter = PcmConverter::new(format.clone());
    let stream_id = random_stream_id();
    let mut sequence = 0u32;
    let mut timestamp_frames = 0u32;

    shared.set_running(device_name, format.describe(), event_mode);

    let mut raw = Vec::with_capacity(16_384);
    let mut stereo = Vec::with_capacity(16_384);
    let mut processed = Vec::with_capacity(16_384);
    let mut pending: Vec<i16> = Vec::with_capacity(SAMPLES_PER_PACKET * 4);
    let mut packet_buf = vec![0u8; AUDIO_PACKET_LEN];

    let result = 'capture: loop {
        if shared.stop.load(Ordering::Acquire) {
            break Ok(());
        }
        if let Some(guard) = &event {
            let _ = unsafe { WaitForSingleObject(guard.0, 20) };
        } else {
            thread::sleep(std::time::Duration::from_millis(2));
        }

        loop {
            let packet_frames = match unsafe { capture.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) => {
                    break 'capture Err(format!("读取采集队列失败: {e}"));
                }
            };
            if packet_frames == 0 {
                break;
            }

            let mut data: *mut u8 = ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            if let Err(e) =
                unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }
            {
                break 'capture Err(format!("获取采集数据失败: {e}"));
            }
            let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            if frames > 0 {
                let bytes = frames as usize * usize::from(format.block_align);
                if !silent && !data.is_null() && bytes <= 4 * 1024 * 1024 {
                    raw.clear();
                    raw.extend_from_slice(unsafe { std::slice::from_raw_parts(data, bytes) });
                    converter.convert(&raw, frames as usize, false, &mut stereo);
                    pipeline.process(&stereo, &mut processed);
                    pending.extend_from_slice(&processed);
                } else {
                    append_silence(frames as usize, &mut pending);
                }
            }
            if let Err(e) = unsafe { capture.ReleaseBuffer(frames) } {
                break 'capture Err(format!("释放采集缓冲失败: {e}"));
            }
            drain_packets(
                &mut pending,
                socket,
                request.target,
                stream_id,
                &mut sequence,
                &mut timestamp_frames,
                shared,
                &mut packet_buf,
            );
            shared
                .frames
                .fetch_add(u64::from(frames), Ordering::Relaxed);
        }
    };

    let _ = unsafe { client.Stop() };
    pipeline.flush();
    result
}

fn append_silence(frames: usize, pending: &mut Vec<i16>) {
    let mut remaining = frames;
    while remaining > 0 {
        let batch = remaining.min(SILENT_FRAME_BATCH);
        pending.resize(pending.len() + batch * CHANNELS, 0);
        remaining -= batch;
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_packets(
    pending: &mut Vec<i16>,
    socket: &UdpSocket,
    target: SocketAddr,
    stream_id: u32,
    sequence: &mut u32,
    timestamp_frames: &mut u32,
    shared: &SenderShared,
    packet_buf: &mut [u8],
) {
    while pending.len() >= SAMPLES_PER_PACKET {
        let frames = &pending[..SAMPLES_PER_PACKET];
        let Ok(len) =
            encode_audio_packet(packet_buf, stream_id, *sequence, *timestamp_frames, frames)
        else {
            pending.drain(..SAMPLES_PER_PACKET);
            continue;
        };
        match socket.send_to(&packet_buf[..len], target) {
            Ok(sent) => {
                shared.packets.fetch_add(1, Ordering::Relaxed);
                shared.bytes.fetch_add(sent as u64, Ordering::Relaxed);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => {
                shared.send_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        pending.drain(..SAMPLES_PER_PACKET);
        *sequence = sequence.wrapping_add(1);
        *timestamp_frames = timestamp_frames.wrapping_add(FRAMES_PER_PACKET as u32);
    }
}

struct ComGuard {
    should_uninitialize: bool,
}

impl ComGuard {
    fn new() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninitialize: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninitialize: false,
            })
        } else {
            Err(format!("COM 初始化失败: {hr:?}"))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninitialize {
            unsafe { CoUninitialize() };
        }
    }
}

struct MixFormatGuard(*mut WAVEFORMATEX);

impl Drop for MixFormatGuard {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0 as *const core::ffi::c_void)) };
    }
}

struct EventGuard(HANDLE);

impl Drop for EventGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct TimerGuard;

impl TimerGuard {
    fn new(ms: u32) -> Self {
        unsafe {
            let _ = timeBeginPeriod(ms);
        }
        Self
    }
}

impl Drop for TimerGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

unsafe fn endpoint_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let mut value = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
    let result = unsafe {
        let text = PropVariantToStringAlloc(&value)
            .ok()
            .and_then(|pw: PWSTR| pw.to_string().ok());
        let _ = PropVariantClear(&mut value);
        text
    };
    result.filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleKind {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

#[derive(Debug, Clone)]
struct WasapiFormat {
    kind: SampleKind,
    channels: usize,
    sample_rate: u32,
    block_align: u16,
    channel_mask: u32,
}

impl WasapiFormat {
    fn describe(&self) -> String {
        let kind = match self.kind {
            SampleKind::Float32 => "32 位浮点",
            SampleKind::Pcm16 => "16 位",
            SampleKind::Pcm24 => "24 位",
            SampleKind::Pcm32 => "32 位",
        };
        format!(
            "{:.1} kHz / {} / {} 声道",
            self.sample_rate as f32 / 1000.0,
            kind,
            self.channels
        )
    }
}

unsafe fn read_wave_format(ptr: *const WAVEFORMATEX) -> Result<WasapiFormat, String> {
    let base = unsafe { ptr::read_unaligned(ptr) };
    let WAVEFORMATEX {
        wFormatTag,
        nChannels,
        nSamplesPerSec,
        nBlockAlign,
        wBitsPerSample,
        cbSize,
        ..
    } = base;
    let mut tag = wFormatTag;
    let mut channel_mask = 0u32;
    if tag == WAVE_FORMAT_EXTENSIBLE as u16 && cbSize >= 22 {
        let ext = unsafe { ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            tag = WAVE_FORMAT_IEEE_FLOAT as u16;
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            tag = 1;
        } else {
            return Err("不支持的音频子格式".to_owned());
        }
        channel_mask = ext.dwChannelMask;
    }

    let channels = usize::from(nChannels);
    if channels == 0 || nSamplesPerSec == 0 || nBlockAlign == 0 {
        return Err("音频设备返回了无效格式".to_owned());
    }
    let kind = if tag == WAVE_FORMAT_IEEE_FLOAT as u16 {
        if wBitsPerSample != 32 {
            return Err(format!("不支持 {wBitsPerSample}-bit 浮点混音格式"));
        }
        SampleKind::Float32
    } else if tag == 1 {
        match wBitsPerSample {
            16 => SampleKind::Pcm16,
            24 => SampleKind::Pcm24,
            32 => SampleKind::Pcm32,
            bits => return Err(format!("不支持 {bits}-bit PCM 混音格式")),
        }
    } else {
        return Err(format!("不支持的混音格式标记 {tag}"));
    };

    Ok(WasapiFormat {
        kind,
        channels,
        sample_rate: nSamplesPerSec,
        block_align: nBlockAlign,
        channel_mask,
    })
}

struct PcmConverter {
    format: WasapiFormat,
}

impl PcmConverter {
    fn new(format: WasapiFormat) -> Self {
        Self { format }
    }

    fn convert(&mut self, data: &[u8], frames: usize, silent: bool, out: &mut Vec<i16>) {
        out.clear();
        out.reserve(frames * CHANNELS);
        if silent {
            out.resize(frames * CHANNELS, 0);
            return;
        }
        let bytes_per_frame = usize::from(self.format.block_align);
        if bytes_per_frame == 0 || data.len() < frames * bytes_per_frame {
            out.resize(frames * CHANNELS, 0);
            return;
        }
        let channels = self.format.channels;
        let mut scratch = [0.0f32; MAX_CAPTURE_CHANNELS];
        for frame in 0..frames {
            let base = frame * bytes_per_frame;
            if (2..=MAX_CAPTURE_CHANNELS).contains(&channels) {
                for (ch, slot) in scratch.iter_mut().take(channels).enumerate() {
                    *slot = read_sample(data, base, ch, &self.format);
                }
                let (left, right) = downmix(&scratch[..channels], self.format.channel_mask);
                out.push(to_i16(left));
                out.push(to_i16(right));
            } else if channels == 1 {
                let mono = to_i16(read_sample(data, base, 0, &self.format));
                out.push(mono);
                out.push(mono);
            } else {
                out.push(to_i16(read_sample(data, base, 0, &self.format)));
                out.push(to_i16(read_sample(data, base, 1, &self.format)));
            }
        }
    }
}

fn read_sample(data: &[u8], frame_base: usize, channel: usize, format: &WasapiFormat) -> f32 {
    let bytes_per_sample = match format.kind {
        SampleKind::Float32 | SampleKind::Pcm32 => 4,
        SampleKind::Pcm16 => 2,
        SampleKind::Pcm24 => 3,
    };
    let offset = frame_base + channel * bytes_per_sample;
    if offset + bytes_per_sample > data.len() {
        return 0.0;
    }
    match format.kind {
        SampleKind::Float32 => {
            let raw = f32::from_le_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ]);
            if raw.is_finite() {
                raw.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        }
        SampleKind::Pcm16 => {
            let raw = i16::from_le_bytes([data[offset], data[offset + 1]]);
            raw as f32 / 32_768.0
        }
        SampleKind::Pcm24 => {
            let raw =
                i32::from_le_bytes([0, data[offset], data[offset + 1], data[offset + 2]]) >> 8;
            raw as f32 / 8_388_608.0
        }
        SampleKind::Pcm32 => {
            let raw = i32::from_le_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ]);
            raw as f32 / 2_147_483_648.0
        }
    }
}

fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

/// 下混到立体声。已知声道掩码按标准布局混合，否则取前两声道。
fn downmix(channels: &[f32], mask: u32) -> (f32, f32) {
    const FRONT_LEFT: u32 = 0x1;
    const FRONT_RIGHT: u32 = 0x2;
    const FRONT_CENTER: u32 = 0x4;
    const BACK_LEFT: u32 = 0x10;
    const BACK_RIGHT: u32 = 0x20;
    const BACK_CENTER: u32 = 0x100;
    const SIDE_LEFT: u32 = 0x200;
    const SIDE_RIGHT: u32 = 0x400;

    if channels.len() < 2 {
        let mono = channels.first().copied().unwrap_or(0.0);
        return (mono, mono);
    }
    if mask == 0
        || mask.count_ones() as usize != channels.len()
        || (mask & (FRONT_LEFT | FRONT_RIGHT)) != (FRONT_LEFT | FRONT_RIGHT)
    {
        return (channels[0], channels[1]);
    }

    let mut fl = 0.0f32;
    let mut fr = 0.0f32;
    let mut fc = 0.0f32;
    let mut bl = 0.0f32;
    let mut br = 0.0f32;
    let mut bc = 0.0f32;
    let mut sl = 0.0f32;
    let mut sr = 0.0f32;
    let mut index = 0usize;
    for bit in 0..32u32 {
        let flag = 1u32 << bit;
        if mask & flag == 0 {
            continue;
        }
        let value = channels[index];
        index += 1;
        match flag {
            FRONT_LEFT => fl = value,
            FRONT_RIGHT => fr = value,
            FRONT_CENTER => fc = value,
            BACK_LEFT => bl = value,
            BACK_RIGHT => br = value,
            BACK_CENTER => bc = value,
            SIDE_LEFT => sl = value,
            SIDE_RIGHT => sr = value,
            _ => {}
        }
    }
    let left = fl + 0.707 * fc + 0.707 * bl + 0.707 * sl + 0.5 * bc;
    let right = fr + 0.707 * fc + 0.707 * br + 0.707 * sr + 0.5 * bc;
    (left.clamp(-1.0, 1.0), right.clamp(-1.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(kind: SampleKind, channels: usize, block_align: u16, mask: u32) -> WasapiFormat {
        WasapiFormat {
            kind,
            channels,
            sample_rate: 48_000,
            block_align,
            channel_mask: mask,
        }
    }

    #[test]
    fn float_stereo_converts_to_s16() {
        let mut converter = PcmConverter::new(format(SampleKind::Float32, 2, 8, 0));
        let mut bytes = Vec::new();
        for (l, r) in [(0.5f32, -0.5f32), (1.5, -1.5), (f32::NAN, 0.0)] {
            bytes.extend_from_slice(&l.to_le_bytes());
            bytes.extend_from_slice(&r.to_le_bytes());
        }
        let mut out = Vec::new();
        converter.convert(&bytes, 3, false, &mut out);
        assert_eq!(out, vec![16384, -16384, 32767, -32767, 0, 0]);
    }

    #[test]
    fn mono_pcm16_is_duplicated() {
        let mut converter = PcmConverter::new(format(SampleKind::Pcm16, 1, 2, 0));
        let bytes = [0x00, 0x40, 0x00, 0xC0];
        let mut out = Vec::new();
        converter.convert(&bytes, 2, false, &mut out);
        assert_eq!(out, vec![16384, 16384, -16384, -16384]);
    }

    #[test]
    fn pcm24_is_sign_extended() {
        let mut converter = PcmConverter::new(format(SampleKind::Pcm24, 1, 3, 0));
        let bytes = [0x00, 0x00, 0x40, 0x00, 0x00, 0xC0];
        let mut out = Vec::new();
        converter.convert(&bytes, 2, false, &mut out);
        assert_eq!(out[0], 16384);
        assert_eq!(out[2], -16384);
    }

    #[test]
    fn five_one_downmix_uses_center_and_rear() {
        // FL=0.4, FR=0.2, FC=0.2, LFE=0.9, BL=0.2, BR=0.2
        let channels = [0.4, 0.2, 0.2, 0.9, 0.2, 0.2];
        let mask = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20;
        let (left, right) = downmix(&channels, mask);
        let expected = 0.4 + 0.707 * 0.2 + 0.707 * 0.2;
        assert!((left - expected).abs() < 0.001);
        assert!((right - (0.2 + 0.707 * 0.2 + 0.707 * 0.2)).abs() < 0.001);
    }

    #[test]
    fn unknown_layout_falls_back_to_front_pair() {
        let channels = [0.25, -0.25, 0.5, 0.5];
        assert_eq!(downmix(&channels, 0), (0.25, -0.25));
    }
}
