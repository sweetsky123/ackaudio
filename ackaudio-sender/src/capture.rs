//! Windows 系统音频回环采集与低延迟发送。
//!
//! 采集默认播放设备的回环数据，优先使用事件驱动，系统不支持时退回
//! 2 ms 轮询。音频经过 rockbox-dsp 管线并按 5 ms 打包，可通过 UDP
//! 发往 Wi-Fi，也可通过 adb forward 的 TCP 连接发往 USB。
//!
//! # Unsafe 代码说明
//! WASAPI、COM 与事件句柄只能通过系统 FFI 调用，标准库没有等价的安全封装。
//! 所有 FFI 调用集中在 `capture.rs`，句柄由 RAII 守卫释放；唯一的裸指针切片
//! 来自 `GetBuffer` 返回的连续帧缓冲，使用前校验非空和长度上限。

use std::io::Write;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ackaudio_audio::{AudioPipeline, OUTPUT_SAMPLE_RATE, PipelineConfig};
use ackaudio_proto::{
    AUDIO_PACKET_LEN, CHANNELS, FRAMES_PER_PACKET, SAMPLES_PER_PACKET, encode_audio_packet,
};

use crate::adb::AdbForward;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, IMMDevice,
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
use windows::core::PCWSTR;

const LOOPBACK_BUFFER_MS: i64 = 50;
const HNS_PER_MS: i64 = 10_000;
const MAX_CAPTURE_CHANNELS: usize = 8;
const MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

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
    pub link: String,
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
    #[must_use]
    pub fn is_active(&self) -> bool {
        matches!(self.state, SenderState::Starting | SenderState::Running)
    }
}

#[derive(Debug, Clone)]
pub enum OutputTarget {
    Wifi { target: SocketAddr },
    Usb { adb_path: PathBuf, serial: String },
}

impl OutputTarget {
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Wifi { .. } => "Wi-Fi",
            Self::Usb { .. } => "USB 数据线",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CaptureRequest {
    pub output: OutputTarget,
    pub config: PipelineConfig,
    pub low_latency: bool,
}

struct StatusInfo {
    state: SenderState,
    link: String,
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
                link: String::new(),
                device_name: String::new(),
                capture_format: String::new(),
                event_mode: false,
                error: None,
            }),
        }
    }

    fn set_running(
        &self,
        device_name: String,
        capture_format: String,
        event_mode: bool,
        link: String,
    ) {
        let mut status = self.status.lock().expect("sender status mutex poisoned");
        status.state = SenderState::Running;
        status.link = link;
        status.device_name = device_name;
        status.capture_format = capture_format;
        status.event_mode = event_mode;
        status.error = None;
    }

    fn record_sent(&self, bytes: usize) {
        self.packets.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn record_send_error(&self) {
        self.send_errors.fetch_add(1, Ordering::Relaxed);
    }

    fn add_frames(&self, frames: u64) {
        self.frames.fetch_add(frames, Ordering::Relaxed);
    }

    fn set_failed(&self, error: String) {
        let mut status = self.status.lock().expect("sender status mutex poisoned");
        status.state = SenderState::Failed;
        status.error = Some(error);
    }

    fn set_stopped(&self) {
        let mut status = self.status.lock().expect("sender status mutex poisoned");
        if status.state != SenderState::Failed {
            status.state = SenderState::Stopped;
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> SenderSnapshot {
        let status = self.status.lock().expect("sender status mutex poisoned");
        SenderSnapshot {
            state: status.state,
            link: status.link.clone(),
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

    #[must_use]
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
    let mut output = PacketOutput::open(&request.output)?;
    let com = ComGuard::new()?;
    let link = request.output.label();
    // SAFETY: ComGuard 已在本线程初始化 COM，局部变量在调用期间保持存活。
    let result = unsafe {
        capture_loop(
            &mut output,
            request.config,
            request.low_latency,
            shared,
            link,
        )
    };
    drop(output);
    drop(com);
    result
}

/// 发送通道。Wi-Fi 使用非阻塞 UDP，USB 使用 adb 转发后的阻塞 TCP。
enum PacketOutput {
    Udp {
        socket: UdpSocket,
        target: SocketAddr,
    },
    Tcp {
        stream: TcpStream,
        _forward: AdbForward,
    },
}

impl PacketOutput {
    fn open(target: &OutputTarget) -> Result<Self, String> {
        match target {
            OutputTarget::Wifi { target } => {
                let socket = UdpSocket::bind(("0.0.0.0", 0))
                    .map_err(|e| format!("创建 UDP 套接字失败: {e}"))?;
                // 非阻塞发送。网络拥塞时丢弃当前包，避免采集线程堆积延迟。
                socket
                    .set_nonblocking(true)
                    .map_err(|e| format!("设置 UDP 非阻塞失败: {e}"))?;
                Ok(Self::Udp {
                    socket,
                    target: *target,
                })
            }
            OutputTarget::Usb { adb_path, serial } => {
                let forward = AdbForward::create(adb_path, serial)?;
                let stream = forward.connect()?;
                Ok(Self::Tcp {
                    stream,
                    _forward: forward,
                })
            }
        }
    }

    fn send(&mut self, packet: &[u8], shared: &SenderShared) -> Result<(), String> {
        match self {
            Self::Udp { socket, target } => {
                match socket.send_to(packet, *target) {
                    Ok(sent) => shared.record_sent(sent),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => shared.record_send_error(),
                }
                Ok(())
            }
            Self::Tcp { stream, .. } => {
                stream
                    .write_all(packet)
                    .map_err(|e| format!("USB 连接写入失败: {e}"))?;
                shared.record_sent(packet.len());
                Ok(())
            }
        }
    }
}

/// 把任意长度的管线输出切成固定 5 ms 包。剩余不足一包的样本留在 carry。
struct Packetizer {
    carry: Vec<i16>,
}

impl Packetizer {
    fn new() -> Self {
        Self {
            carry: Vec::with_capacity(SAMPLES_PER_PACKET),
        }
    }

    fn push<F>(&mut self, samples: &[i16], mut send: F) -> Result<(), String>
    where
        F: FnMut(&[i16]) -> Result<(), String>,
    {
        let mut offset = 0usize;
        if !self.carry.is_empty() {
            let take = (SAMPLES_PER_PACKET - self.carry.len()).min(samples.len());
            self.carry.extend_from_slice(&samples[..take]);
            offset = take;
            if self.carry.len() == SAMPLES_PER_PACKET {
                send(&self.carry)?;
                self.carry.clear();
            }
        }
        while samples.len() - offset >= SAMPLES_PER_PACKET {
            send(&samples[offset..offset + SAMPLES_PER_PACKET])?;
            offset += SAMPLES_PER_PACKET;
        }
        if offset < samples.len() {
            self.carry.extend_from_slice(&samples[offset..]);
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn send_audio_packet(
    samples: &[i16],
    output: &mut PacketOutput,
    shared: &SenderShared,
    stream_id: u32,
    sequence: &mut u32,
    timestamp_frames: &mut u32,
    packet_buf: &mut [u8],
) -> Result<(), String> {
    let len = encode_audio_packet(packet_buf, stream_id, *sequence, *timestamp_frames, samples)
        .map_err(|e| format!("音频包编码失败: {e}"))?;
    output.send(&packet_buf[..len], shared)?;
    *sequence = sequence.wrapping_add(1);
    *timestamp_frames = timestamp_frames.wrapping_add(FRAMES_PER_PACKET as u32);
    Ok(())
}

/// 采集默认播放设备的回环数据并发送。
///
/// # Safety
/// 调用线程必须先完成 COM 初始化，且 `output` 与 `shared` 在调用期间保持有效。
struct CaptureInit {
    event: Option<EventGuard>,
    event_mode: bool,
    format: WasapiFormat,
}

fn direct_format() -> WasapiFormat {
    WasapiFormat {
        kind: SampleKind::Pcm16,
        channels: 2,
        sample_rate: OUTPUT_SAMPLE_RATE,
        block_align: 4,
        channel_mask: 0,
    }
}

/// 初始化回环流。极速直通时优先让音频引擎直接输出 48 kHz S16。
///
/// # Safety
/// 调用线程必须已初始化 COM，`client` 有效，`mix_raw` 指向有效的混音格式结构。
unsafe fn initialize_capture(
    client: &IAudioClient,
    mix_raw: *const WAVEFORMATEX,
    mix_format: &WasapiFormat,
    buffer_duration: i64,
    low_latency: bool,
) -> Result<CaptureInit, String> {
    let direct_raw = WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: 2,
        nSamplesPerSec: OUTPUT_SAMPLE_RATE,
        nAvgBytesPerSec: OUTPUT_SAMPLE_RATE * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let convert_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let event_flag = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    let direct_fmt = direct_format();
    let mut attempts: Vec<(*const WAVEFORMATEX, u32, WasapiFormat, bool)> = Vec::new();
    if low_latency {
        attempts.push((
            &direct_raw as *const WAVEFORMATEX,
            convert_flags | event_flag,
            direct_fmt.clone(),
            true,
        ));
        attempts.push((
            &direct_raw as *const WAVEFORMATEX,
            convert_flags,
            direct_fmt,
            false,
        ));
    }
    attempts.push((
        mix_raw,
        AUDCLNT_STREAMFLAGS_LOOPBACK | event_flag,
        mix_format.clone(),
        true,
    ));
    attempts.push((
        mix_raw,
        AUDCLNT_STREAMFLAGS_LOOPBACK,
        mix_format.clone(),
        false,
    ));

    let mut last_error = None;
    for (raw, flags, format, use_event) in attempts {
        // SAFETY: raw 指向的格式结构在当前函数内保持存活，client 有效。
        let result = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                buffer_duration,
                0,
                raw,
                None,
            )
        };
        match result {
            Ok(()) => {
                if !use_event {
                    return Ok(CaptureInit {
                        event: None,
                        event_mode: false,
                        format,
                    });
                }
                // SAFETY: 创建匿名事件无额外前置条件，句柄由 EventGuard 关闭。
                let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                    .map_err(|e| format!("创建音频事件失败: {e}"))?;
                let guard = EventGuard(handle);
                // SAFETY: handle 有效，client 已完成初始化且尚未启动。
                unsafe { client.SetEventHandle(handle) }
                    .map_err(|e| format!("绑定音频事件失败: {e}"))?;
                return Ok(CaptureInit {
                    event: Some(guard),
                    event_mode: true,
                    format,
                });
            }
            Err(err) => last_error = Some(err),
        }
    }
    Err(format!(
        "启动回环采集失败: {}",
        last_error.map_or_else(|| "未知错误".to_owned(), |e| e.to_string())
    ))
}

/// 采集默认播放设备的回环数据并发送。
///
/// # Safety
/// 调用线程必须先完成 COM 初始化，且 `output` 与 `shared` 在调用期间保持有效。
unsafe fn capture_loop(
    output: &mut PacketOutput,
    config: PipelineConfig,
    low_latency: bool,
    shared: &SenderShared,
    link: &str,
) -> Result<(), String> {
    // SAFETY: 当前线程已初始化 COM，MMDeviceEnumerator 是进程内系统 COM 类。
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("打开音频设备枚举器失败: {e}"))?;
    // SAFETY: enumerator 由本函数创建，eRender 与 eConsole 是有效枚举值。
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .map_err(|e| format!("没有可用的默认播放设备: {e}"))?;
    // SAFETY: device 有效，当前线程已初始化 COM。
    let device_name =
        unsafe { endpoint_name(&device) }.unwrap_or_else(|| "默认播放设备".to_owned());
    // SAFETY: device 有效，请求的 IAudioClient 接口由系统音频引擎实现。
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("激活回环采集失败: {e}"))?;

    // SAFETY: client 有效，返回的格式指针交给 MixFormatGuard 释放。
    let mix_raw = unsafe { client.GetMixFormat() }.map_err(|e| format!("读取混音格式失败: {e}"))?;
    let _mix_guard = MixFormatGuard(mix_raw);
    // SAFETY: mix_raw 是系统刚返回的有效指针，长度由 cbSize 字段描述。
    let format = unsafe { read_wave_format(mix_raw) }?;

    let mut default_period = 0i64;
    let mut min_period = 0i64;
    // SAFETY: client 有效，输出指针指向当前栈上的可写变量。
    let _ = unsafe { client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period)) };
    let period = if default_period > 0 {
        default_period
    } else {
        10 * HNS_PER_MS
    };
    let target_buffer = LOOPBACK_BUFFER_MS * HNS_PER_MS;
    let periods = (target_buffer + period - 1) / period;
    let buffer_duration = (periods * period).max(period * 2);

    // SAFETY: client 已创建，mix_raw 有效且在本函数内保持存活。
    let init =
        unsafe { initialize_capture(&client, mix_raw, &format, buffer_duration, low_latency) }?;
    let event = init.event;
    let event_mode = init.event_mode;
    let format = init.format;

    // SAFETY: client 已完成初始化，IAudioCaptureClient 是其支持的接口。
    let capture: IAudioCaptureClient =
        unsafe { client.GetService() }.map_err(|e| format!("获取采集接口失败: {e}"))?;
    let _timer = if event_mode {
        None
    } else {
        Some(TimerGuard::new(1))
    };
    // SAFETY: client 与采集接口均已完成初始化。
    unsafe { client.Start() }.map_err(|e| format!("启动音频采集失败: {e}"))?;

    // 极速直通且格式已是 48 kHz S16 时完全跳过 DSP。
    let mut pipeline = if low_latency && format.sample_rate == OUTPUT_SAMPLE_RATE {
        AudioPipeline::passthrough()
    } else {
        AudioPipeline::new(format.sample_rate, config)
    };
    let mut converter = PcmConverter::new(format.clone());
    let stream_id = random_stream_id();
    let mut sequence = 0u32;
    let mut timestamp_frames = 0u32;

    shared.set_running(device_name, format.describe(), event_mode, link.to_owned());

    // 缓冲区复用到采集线程生命周期，热路径不按包分配内存。
    let mut stereo = Vec::with_capacity(16_384);
    let mut processed = Vec::with_capacity(16_384);
    let mut packetizer = Packetizer::new();
    let mut packet_buf = vec![0u8; AUDIO_PACKET_LEN];

    let result = 'capture: loop {
        if shared.stop.load(Ordering::Acquire) {
            break Ok(());
        }
        if let Some(guard) = &event {
            // SAFETY: guard 持有有效事件句柄直到采集循环结束。
            let _ = unsafe { WaitForSingleObject(guard.0, 20) };
        } else {
            thread::sleep(Duration::from_millis(2));
        }

        loop {
            // SAFETY: capture 来自已启动的 IAudioClient。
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
            // SAFETY: capture 有效，输出参数都是当前栈上的有效指针。
            if let Err(e) =
                unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }
            {
                break 'capture Err(format!("获取采集数据失败: {e}"));
            }
            let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            let mut send_error = None;
            if frames > 0 {
                let bytes = frames as usize * usize::from(format.block_align);
                let valid = !silent && !data.is_null() && bytes <= MAX_CAPTURE_BYTES;
                let raw: &[u8] = if valid {
                    // SAFETY: GetBuffer 保证 data 指向 frames 个完整帧，bytes 非零且不超过上限。
                    unsafe { std::slice::from_raw_parts(data, bytes) }
                } else {
                    &[]
                };
                converter.convert(raw, frames as usize, !valid, &mut stereo);
                // 直通模式直接把转换结果送入分帧器，省掉一次整块复制。
                let samples: &[i16] = if pipeline.is_passthrough() {
                    &stereo
                } else {
                    pipeline.process(&stereo, &mut processed);
                    &processed
                };
                let send_result = packetizer.push(samples, |samples| {
                    send_audio_packet(
                        samples,
                        output,
                        shared,
                        stream_id,
                        &mut sequence,
                        &mut timestamp_frames,
                        &mut packet_buf,
                    )
                });
                shared.add_frames(u64::from(frames));
                if let Err(e) = send_result {
                    send_error = Some(e);
                }
            }
            // SAFETY: 释放的帧数正是 GetBuffer 返回的数量。
            if let Err(e) = unsafe { capture.ReleaseBuffer(frames) } {
                break 'capture Err(format!("释放采集缓冲失败: {e}"));
            }
            if let Some(e) = send_error {
                break 'capture Err(e);
            }
        }
    };

    // SAFETY: client 处于已启动状态。
    let _ = unsafe { client.Stop() };
    pipeline.flush();
    result
}

struct ComGuard {
    should_uninitialize: bool,
}

impl ComGuard {
    fn new() -> Result<Self, String> {
        // SAFETY: 不传保留参数，仅根据返回码决定是否需要配对 CoUninitialize。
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
            // SAFETY: 仅当本线程的 CoInitializeEx 成功时调用一次。
            unsafe { CoUninitialize() };
        }
    }
}

struct MixFormatGuard(*mut WAVEFORMATEX);

impl Drop for MixFormatGuard {
    fn drop(&mut self) {
        // SAFETY: MixFormatGuard 独占 GetMixFormat 返回的内存，只释放一次。
        unsafe { CoTaskMemFree(Some(self.0 as *const core::ffi::c_void)) };
    }
}

struct EventGuard(HANDLE);

impl Drop for EventGuard {
    fn drop(&mut self) {
        // SAFETY: EventGuard 独占 CreateEventW 返回的句柄，只关闭一次。
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct TimerGuard;

impl TimerGuard {
    fn new(ms: u32) -> Self {
        // SAFETY: winmm 计时器接口无指针参数，Cleanup 中配对调用 timeEndPeriod。
        unsafe {
            let _ = timeBeginPeriod(ms);
        }
        Self
    }
}

impl Drop for TimerGuard {
    fn drop(&mut self) {
        // SAFETY: 与 TimerGuard::new 中的 timeBeginPeriod 配对。
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

/// 读取端点友好名称。
///
/// # Safety
/// 调用线程必须已初始化 COM，且 `device` 必须是当前线程创建的有效端点。
/// 读取端点友好名称。
///
/// # Safety
/// 调用线程必须已初始化 COM，且 `device` 必须是当前线程创建的有效端点。
unsafe fn endpoint_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: device 有效，STGM_READ 以只读方式打开属性存储。
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    // SAFETY: PKEY_Device_FriendlyName 是有效的系统属性键，store 有效。
    let mut value = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
    // SAFETY: value 是系统填充的 PROPVARIANT，返回的 PWSTR 由 CoTaskMemAlloc 分配。
    let result = unsafe {
        let text = match PropVariantToStringAlloc(&value) {
            Ok(pw) => {
                let text = pw.to_string().ok();
                CoTaskMemFree(Some(pw.0 as *const core::ffi::c_void));
                text
            }
            Err(_) => None,
        };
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

/// 解析 WASAPI 混音格式。
///
/// # Safety
/// `ptr` 必须指向有效的 WAVEFORMATEX，扩展格式时结构长度必须满足 cbSize。
/// 解析 WASAPI 混音格式。
///
/// # Safety
/// `ptr` 必须指向有效的 WAVEFORMATEX，扩展格式时结构长度必须满足 cbSize。
unsafe fn read_wave_format(ptr: *const WAVEFORMATEX) -> Result<WasapiFormat, String> {
    // SAFETY: 调用方保证 ptr 指向有效的 WAVEFORMATEX，结构按 1 字节对齐读取。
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
        // SAFETY: cbSize 至少为 22，ptr 指向完整的 WAVEFORMATEXTENSIBLE。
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
        // WASAPI 自动转换后的 48 kHz S16 双声道格式，直接按 4 字节帧复制。
        if self.format.kind == SampleKind::Pcm16 && channels == 2 && bytes_per_frame == 4 {
            for chunk in data[..frames * 4].as_chunks::<4>().0 {
                out.push(i16::from_le_bytes([chunk[0], chunk[1]]));
                out.push(i16::from_le_bytes([chunk[2], chunk[3]]));
            }
            return;
        }
        // 常见混音格式是双声道 32 位浮点，直接按 8 字节帧批量转换。
        if self.format.kind == SampleKind::Float32 && channels == 2 && bytes_per_frame == 8 {
            let frames_bytes = &data[..frames * 8];
            for chunk in frames_bytes.as_chunks::<8>().0 {
                let left = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                let right = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                out.push(to_i16(if left.is_finite() { left } else { 0.0 }));
                out.push(to_i16(if right.is_finite() { right } else { 0.0 }));
            }
            return;
        }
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
    fn pcm16_stereo_fast_path_preserves_channels() {
        let mut converter = PcmConverter::new(format(SampleKind::Pcm16, 2, 4, 0));
        let bytes = [0x00, 0x40, 0x00, 0xC0, 0x00, 0xC0, 0x00, 0x40];
        let mut out = Vec::new();
        converter.convert(&bytes, 2, false, &mut out);
        assert_eq!(out, vec![16384, -16384, -16384, 16384]);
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

    #[test]
    fn packetizer_emits_full_packets_and_keeps_remainder() {
        let mut packetizer = Packetizer::new();
        let mut sent: Vec<Vec<i16>> = Vec::new();
        let packet = SAMPLES_PER_PACKET;
        let first: Vec<i16> = (0..100).map(|i| i as i16).collect();
        let second: Vec<i16> = (100..packet + 140).map(|i| i as i16).collect();
        let third: Vec<i16> = (packet + 140..packet * 2 + 190).map(|i| i as i16).collect();
        for chunk in [&first, &second, &third] {
            packetizer
                .push(chunk, |samples| {
                    sent.push(samples.to_vec());
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], (0..packet).map(|i| i as i16).collect::<Vec<i16>>());
        assert_eq!(
            sent[1],
            (packet..packet * 2).map(|i| i as i16).collect::<Vec<i16>>()
        );
        assert_eq!(
            packetizer.carry,
            (packet * 2..packet * 2 + 190)
                .map(|i| i as i16)
                .collect::<Vec<i16>>()
        );
    }
    #[test]
    fn converter_handles_empty_truncated_and_silent_input() {
        let mut converter = PcmConverter::new(format(SampleKind::Float32, 2, 8, 0));
        let mut out = Vec::new();
        converter.convert(&[], 0, false, &mut out);
        assert!(out.is_empty());
        converter.convert(&[0u8; 4], 1, false, &mut out);
        assert_eq!(out, vec![0, 0]);
        converter.convert(&[], 2, true, &mut out);
        assert_eq!(out, vec![0, 0, 0, 0]);
    }

    #[test]
    fn packetizer_handles_empty_and_exact_multiple_chunks() {
        let mut packetizer = Packetizer::new();
        let mut sent: Vec<Vec<i16>> = Vec::new();
        packetizer
            .push(&[], |samples| {
                sent.push(samples.to_vec());
                Ok(())
            })
            .unwrap();
        assert!(sent.is_empty());
        let chunk: Vec<i16> = (0..SAMPLES_PER_PACKET * 2).map(|i| i as i16).collect();
        packetizer
            .push(&chunk, |samples| {
                sent.push(samples.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent.concat(), chunk);
        assert!(packetizer.carry.is_empty());
    }
}
