//! AckAudio Android 接收核心，通过 JNI 暴露给 Kotlin。
//!
//! Kotlin 侧负责 AudioTrack 播放和前台服务。这里负责 UDP 与 TCP 收包、
//! 局域网发现应答、抖动缓冲与时间线修复。

mod jitter;
mod server;

use std::cell::RefCell;
use std::net::{TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use ackaudio_proto::{CHANNELS, DISCOVERY_PORT};
use jni::EnvUnowned;
use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JClass, JLongArray, JShortArray, JString};
use jni::sys::{jboolean, jint};

use crate::jitter::{MAX_BUFFER_MS, MIN_BUFFER_MS, STATS_LEN};
use crate::server::{MAX_READ_FRAMES, Shared};

struct Engine {
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

fn requested_buffer_ms(buffer_ms: jint) -> u32 {
    u32::try_from(buffer_ms)
        .unwrap_or(15)
        .clamp(MIN_BUFFER_MS, MAX_BUFFER_MS)
}

thread_local! {
    // JNI 读取发生在单个音频线程，复用一个缓冲区，避免每次调用清零 7 KiB。
    static READ_BUFFER: RefCell<Vec<i16>> =
        RefCell::new(vec![0; MAX_READ_FRAMES * CHANNELS]);
}

fn current_shared() -> Option<Arc<Shared>> {
    ENGINE
        .lock()
        .expect("receiver engine mutex poisoned")
        .as_ref()
        .map(|engine| Arc::clone(&engine.shared))
}

fn engine_stop() {
    let engine = ENGINE
        .lock()
        .expect("receiver engine mutex poisoned")
        .take();
    if let Some(mut engine) = engine {
        engine.stop.store(true, Ordering::Release);
        engine.shared.stop();
        if let Some(join) = engine.join.take() {
            let _ = join.join();
        }
    }
}

fn engine_start(port: u16, device_name: String, buffer_ms: u32) -> Result<(), i32> {
    engine_stop();
    let data = UdpSocket::bind(("0.0.0.0", port)).map_err(|_| -1)?;
    data.set_nonblocking(true).map_err(|_| -2)?;
    let tcp = TcpListener::bind(("0.0.0.0", port)).map_err(|_| -1)?;
    tcp.set_nonblocking(true).map_err(|_| -2)?;
    let discovery = UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT))
        .ok()
        .and_then(|socket| socket.set_nonblocking(true).ok().map(|_| socket));

    let shared = Arc::new(Shared::new(buffer_ms));
    let stop = Arc::new(AtomicBool::new(false));
    let thread_shared = Arc::clone(&shared);
    let thread_stop = Arc::clone(&stop);
    let join = std::thread::Builder::new()
        .name("ackaudio-receiver".to_owned())
        .spawn(move || {
            server::run(
                thread_shared,
                data,
                tcp,
                discovery,
                device_name,
                port,
                thread_stop,
            );
        })
        .map_err(|_| -3)?;

    let mut guard = ENGINE.lock().expect("receiver engine mutex poisoned");
    *guard = Some(Engine {
        shared,
        stop,
        join: Some(join),
    });
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_sweetsky_ackaudio_NativeReceiver_nativeStart<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    port: jint,
    name: JString<'caller>,
    buffer_ms: jint,
) -> jint {
    unowned_env
        .with_env(|env| -> jni::errors::Result<jint> {
            let name = name.try_to_string(env)?;
            let Ok(port) = u16::try_from(port) else {
                return Ok(-4);
            };
            if port == 0 {
                return Ok(-4);
            }
            let buffer_ms = requested_buffer_ms(buffer_ms);
            Ok(match engine_start(port, name, buffer_ms) {
                Ok(()) => 0,
                Err(code) => code,
            })
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_sweetsky_ackaudio_NativeReceiver_nativeStop<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) {
    unowned_env
        .with_env(|_env| -> jni::errors::Result<()> {
            engine_stop();
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_sweetsky_ackaudio_NativeReceiver_nativeRead<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    out: JShortArray<'caller>,
    frames: jint,
) -> jint {
    let Some(shared) = current_shared() else {
        return 0;
    };
    let frames = frames.clamp(0, MAX_READ_FRAMES as jint) as usize;
    if frames == 0 {
        return 0;
    }
    let required = frames * CHANNELS;
    unowned_env
        .with_env(|env| -> jni::errors::Result<jint> {
            if out.len(env)? < required {
                return Ok(-1);
            }
            READ_BUFFER.with(|cell| {
                let mut buffer = cell.borrow_mut();
                let pcm = &mut buffer[..required];
                let got = shared.read(pcm);
                if got > 0 {
                    out.set_region(env, 0, &pcm[..got * CHANNELS])?;
                }
                Ok(got as jint)
            })
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_sweetsky_ackaudio_NativeReceiver_nativeGetStats<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) -> JLongArray<'caller> {
    let stats = current_shared()
        .map(|shared| shared.stats())
        .unwrap_or([0i64; STATS_LEN]);
    unowned_env
        .with_env(|env| -> jni::errors::Result<JLongArray> {
            let array = JLongArray::new(env, STATS_LEN)?;
            array.set_region(env, 0, &stats)?;
            Ok(array)
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_sweetsky_ackaudio_NativeReceiver_nativeSetWiredFast<'caller>(
    _unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    enabled: jboolean,
) -> jint {
    let Some(shared) = current_shared() else {
        return -1;
    };
    shared.set_wired_fast(enabled);
    0
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_sweetsky_ackaudio_NativeReceiver_nativeSetBufferMs<'caller>(
    _unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    buffer_ms: jint,
) -> jint {
    let Some(shared) = current_shared() else {
        return -1;
    };
    if buffer_ms <= 0 {
        return -2;
    }
    shared.set_target_ms(buffer_ms as u32);
    0
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use ackaudio_proto::{
        AUDIO_PACKET_LEN, FRAMES_PER_PACKET, SAMPLES_PER_PACKET, encode_audio_packet,
    };

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().expect("test lock poisoned")
    }

    #[test]
    fn buffer_request_clamps_to_supported_range() {
        assert_eq!(requested_buffer_ms(-1), 15, "负数回退默认值");
        assert_eq!(requested_buffer_ms(0), 10);
        assert_eq!(requested_buffer_ms(9), 10);
        assert_eq!(requested_buffer_ms(10), 10);
        assert_eq!(requested_buffer_ms(100), 100);
        assert_eq!(requested_buffer_ms(201), 200);
    }

    #[test]
    fn engine_receives_udp_packets_and_feeds_reader() {
        let _guard = test_lock();
        let port = 47_990;
        engine_start(port, "测试设备".to_owned(), 15).expect("启动接收核心");
        let socket = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let mut packet = vec![0u8; AUDIO_PACKET_LEN];
        let pcm = vec![100i16; SAMPLES_PER_PACKET];
        for seq in 0..3u32 {
            let len =
                encode_audio_packet(&mut packet, 99, seq, seq * FRAMES_PER_PACKET as u32, &pcm)
                    .unwrap();
            socket.send_to(&packet[..len], ("127.0.0.1", port)).unwrap();
        }
        let shared = current_shared().expect("接收核心已启动");
        let mut out = vec![0i16; 480 * CHANNELS];
        let frames = shared.read(&mut out);
        assert_eq!(frames, 480);
        assert!(out.iter().all(|sample| *sample == 100));
        assert_eq!(shared.stats()[7], 1, "UDP 包应标记为无线链路");
        engine_stop();
        assert!(current_shared().is_none());
    }

    #[test]
    fn engine_receives_tcp_packets_and_feeds_reader() {
        let _guard = test_lock();
        let port = 47_991;
        engine_start(port, "测试设备".to_owned(), 15).expect("启动接收核心");
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("连接 TCP");
        stream.set_nodelay(true).unwrap();
        let mut packet = vec![0u8; AUDIO_PACKET_LEN];
        let pcm = vec![200i16; SAMPLES_PER_PACKET];
        for seq in 0..3u32 {
            let len =
                encode_audio_packet(&mut packet, 99, seq, seq * FRAMES_PER_PACKET as u32, &pcm)
                    .unwrap();
            stream.write_all(&packet[..len]).unwrap();
        }
        stream.flush().unwrap();
        let shared = current_shared().expect("接收核心已启动");
        let mut out = vec![0i16; 480 * CHANNELS];
        let frames = shared.read(&mut out);
        assert_eq!(frames, 480);
        assert!(out.iter().all(|sample| *sample == 200));
        assert_eq!(shared.stats()[7], 2, "TCP 包应标记为有线链路");
        drop(stream);
        engine_stop();
        assert!(current_shared().is_none());
    }
}
