package com.sweetsky.ackaudio

import android.content.Context
import android.content.Intent
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.os.Build
import android.os.Process
import androidx.core.content.ContextCompat
import androidx.core.content.edit
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import java.net.Inet4Address
import java.net.NetworkInterface
import kotlin.math.max
import kotlin.math.roundToInt

data class ReceiverUiState(
    val running: Boolean = false,
    val streamActive: Boolean = false,
    val bufferedMs: Int = 0,
    val targetMs: Int = 15,
    val desiredBufferMs: Int = 15,
    val volume: Float = 1f,
    val packets: Long = 0,
    val lost: Long = 0,
    val underruns: Long = 0,
    val dropped: Long = 0,
    val localIp: String = "未连接 Wi-Fi",
    val port: Int = 47800,
    val wiredFast: Boolean = false,
    val wiredLink: Boolean = false,
    val error: String? = null,
)

/**
 * 接收端唯一的状态入口。
 *
 * 网络收包和抖动缓冲在 Rust 线程，AudioTrack 写入在专用音频线程，
 * UI 只读取 [state]。
 */
object ReceiverEngine {
    const val AUDIO_PORT = 47800
    const val SAMPLE_RATE = 48000
    private const val FRAMES_PER_READ = 240 // 5 ms
    private const val MIN_BUFFER_MS = 10
    private const val MAX_BUFFER_MS = 100

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val _state = MutableStateFlow(ReceiverUiState())
    val state: StateFlow<ReceiverUiState> = _state.asStateFlow()

    private var appContext: Context? = null
    private var initialized = false
    private var audioThread: Thread? = null
    private var statsJob: Job? = null

    @Volatile
    private var uiVisible = false

    @Volatile
    private var audioRunning = false

    @Volatile
    private var audioTrack: AudioTrack? = null

    @Synchronized
    fun ensureInitialized(context: Context) {
        if (initialized) return
        val app = context.applicationContext
        appContext = app
        val prefs = app.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val bufferMs = prefs.getInt(KEY_BUFFER_MS, 15).coerceIn(MIN_BUFFER_MS, MAX_BUFFER_MS)
        val volume = prefs.getFloat(KEY_VOLUME, 1f).coerceIn(0f, 1f)
        val wiredFast = prefs.getBoolean(KEY_WIRED_FAST, false)
        _state.update {
            it.copy(
                desiredBufferMs = bufferMs,
                targetMs = bufferMs,
                volume = volume,
                wiredFast = wiredFast,
            )
        }
        initialized = true
    }

    /** 界面可见时才轮询统计；退到后台后停止 JNI 查询和 UI 状态刷新。 */
    @Synchronized
    fun setUiVisible(visible: Boolean) {
        if (uiVisible == visible) return
        uiVisible = visible
        if (visible) {
            if (_state.value.running) startStatsPolling()
        } else {
            statsJob?.cancel()
            statsJob = null
        }
    }

    /** 由界面调用。启动前台服务，失败时把错误写进状态。 */
    fun requestStart(context: Context) {
        ensureInitialized(context)
        try {
            val intent = Intent(context, ReceiverService::class.java)
                .setAction(ReceiverService.ACTION_START)
            ContextCompat.startForegroundService(context, intent)
        } catch (e: Exception) {
            _state.update { it.copy(error = "无法启动前台服务: ${e.message ?: "未知错误"}") }
        }
    }

    /** 由界面或通知调用。停止前台服务，onDestroy 会清理音频与本地套接字。 */
    fun requestStop(context: Context) {
        try {
            context.stopService(Intent(context, ReceiverService::class.java))
        } catch (_: Exception) {
            stopNative()
        }
    }

    @Synchronized
    fun startNative(context: Context) {
        ensureInitialized(context)
        if (_state.value.running) return

        val desiredBuffer = _state.value.desiredBufferMs.coerceIn(MIN_BUFFER_MS, MAX_BUFFER_MS)
        val deviceName = listOfNotNull(Build.MANUFACTURER, Build.MODEL)
            .distinct()
            .joinToString(" ")
            .trim()
            .ifEmpty { "Android 设备" }
        val code = try {
            nativeStart(AUDIO_PORT, deviceName, desiredBuffer)
        } catch (e: Throwable) {
            -100
        }
        if (code != 0) {
            _state.update {
                it.copy(
                    running = false,
                    streamActive = false,
                    bufferedMs = 0,
                    error = startErrorText(code),
                )
            }
            return
        }

        _state.update {
            it.copy(
                running = true,
                streamActive = false,
                bufferedMs = 0,
                targetMs = desiredBuffer,
                packets = 0,
                lost = 0,
                underruns = 0,
                dropped = 0,
                localIp = localIpv4(),
                port = AUDIO_PORT,
                error = null,
            )
        }
        try {
            nativeSetWiredFast(_state.value.wiredFast)
        } catch (_: Throwable) {
        }
        startAudioThread()
        if (uiVisible) {
            startStatsPolling()
        }
    }

    @Synchronized
    fun stopNative() {
        // 以 running 为准。启动失败后 running 已为 false，此时要保留 error。
        val wasRunning = _state.value.running
        audioRunning = false
        try {
            nativeStop()
        } catch (_: Throwable) {
        }
        audioThread?.let { thread ->
            if (thread !== Thread.currentThread()) {
                try {
                    thread.join(600)
                } catch (_: InterruptedException) {
                    Thread.currentThread().interrupt()
                }
            }
        }
        audioThread = null
        statsJob?.cancel()
        statsJob = null
        audioTrack = null
        if (wasRunning) {
            _state.update {
                it.copy(
                    running = false,
                    streamActive = false,
                    bufferedMs = 0,
                    error = null,
                )
            }
        } else {
            // 启动失败时保留 error，交给界面展示。
            _state.update { it.copy(streamActive = false, bufferedMs = 0) }
        }
    }

    fun setBufferMs(bufferMs: Int, persist: Boolean = true) {
        val clamped = bufferMs.coerceIn(MIN_BUFFER_MS, MAX_BUFFER_MS)
        _state.update { it.copy(desiredBufferMs = clamped) }
        if (_state.value.running) {
            try {
                nativeSetBufferMs(clamped)
            } catch (_: Throwable) {
            }
        }
        if (persist) persist { putInt(KEY_BUFFER_MS, clamped) }
    }

    /** 仅 USB 有线链路生效的高风险策略：稳定后逐步降缓冲。 */
    fun setWiredFast(enabled: Boolean) {
        _state.update { it.copy(wiredFast = enabled) }
        if (_state.value.running) {
            try {
                nativeSetWiredFast(enabled)
            } catch (_: Throwable) {
            }
        }
        persist { putBoolean(KEY_WIRED_FAST, enabled) }
    }

    fun setVolume(volume: Float, persist: Boolean = true) {
        val clamped = volume.coerceIn(0f, 1f)
        _state.update { it.copy(volume = clamped) }
        audioTrack?.let { track ->
            try {
                track.setVolume(clamped)
            } catch (_: Exception) {
            }
        }
        if (persist) persist { putFloat(KEY_VOLUME, clamped) }
    }

    private fun startAudioThread() {
        audioRunning = true
        val desiredVolume = _state.value.volume
        val thread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
            val track = createAudioTrack(desiredVolume)
            if (track == null) {
                failAudio("无法创建低延迟音频输出")
                return@Thread
            }
            audioTrack = track
            val pcm = ShortArray(FRAMES_PER_READ * 2)
            try {
                track.play()
                while (audioRunning) {
                    val frames = nativeRead(pcm, FRAMES_PER_READ)
                    if (frames < 0) break
                    if (frames == 0) continue
                    if (track.playState != AudioTrack.PLAYSTATE_PLAYING) {
                        track.play()
                    }
                    val samples = frames * 2
                    var offset = 0
                    while (offset < samples && audioRunning) {
                        val written = track.write(pcm, offset, samples - offset, AudioTrack.WRITE_BLOCKING)
                        if (written < 0) {
                            audioRunning = false
                            break
                        }
                        offset += written
                    }
                }
            } catch (_: Throwable) {
                if (audioRunning) {
                    failAudio("音频输出异常")
                }
            } finally {
                audioTrack = null
                try {
                    track.pause()
                    track.flush()
                } catch (_: Exception) {
                }
                track.release()
            }
        }, "ackaudio-audio")
        audioThread = thread
        thread.start()
    }

    private fun failAudio(message: String) {
        scope.launch {
            audioRunning = false
            try {
                nativeStop()
            } catch (_: Throwable) {
            }
            _state.update {
                it.copy(
                    running = false,
                    streamActive = false,
                    bufferedMs = 0,
                    error = message,
                )
            }
            appContext?.let { context ->
                try {
                    context.stopService(Intent(context, ReceiverService::class.java))
                } catch (_: Exception) {
                }
            }
        }
    }

    private fun startStatsPolling() {
        statsJob?.cancel()
        statsJob = scope.launch {
            while (isActive && _state.value.running) {
                val stats = try {
                    nativeGetStats()
                } catch (_: Throwable) {
                    LongArray(0)
                }
                if (stats.size >= 7) {
                    _state.update {
                        it.copy(
                            bufferedMs = framesToMs(stats[0]),
                            targetMs = framesToMs(stats[1]),
                            packets = stats[2],
                            lost = stats[3],
                            underruns = stats[4],
                            dropped = stats[5],
                            streamActive = stats[6] == 1L,
                            wiredLink = stats.size >= 8 && stats[7] == 2L,
                        )
                    }
                }
                delay(200)
            }
        }
    }

    private fun createAudioTrack(volume: Float): AudioTrack? {
        val minBuffer = AudioTrack.getMinBufferSize(
            SAMPLE_RATE,
            AudioFormat.CHANNEL_OUT_STEREO,
            AudioFormat.ENCODING_PCM_16BIT,
        )
        if (minBuffer <= 0) return null
        // 至少容纳三次读取，15 ms。硬件最小缓冲更大时以硬件为准。
        val bufferBytes = max(minBuffer, FRAMES_PER_READ * 2 * 2 * 3)
        val attributes = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_MEDIA)
            .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
            .build()
        val format = AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(SAMPLE_RATE)
            .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
            .build()

        try {
            val track = AudioTrack.Builder()
                .setAudioAttributes(attributes)
                .setAudioFormat(format)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .setBufferSizeInBytes(bufferBytes)
                .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                .build()
            if (track.state == AudioTrack.STATE_INITIALIZED) {
                track.setVolume(volume)
                return track
            }
            track.release()
        } catch (_: Exception) {
        }

        // 部分设备不支持低延迟模式，退回普通流式输出。
        return try {
            val fallback = AudioTrack.Builder()
                .setAudioAttributes(attributes)
                .setAudioFormat(format)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .setBufferSizeInBytes(bufferBytes)
                .build()
            if (fallback.state == AudioTrack.STATE_INITIALIZED) {
                fallback.setVolume(volume)
                fallback
            } else {
                fallback.release()
                null
            }
        } catch (_: Exception) {
            null
        }
    }

    private fun localIpv4(): String {
        return try {
            val interfaces = NetworkInterface.getNetworkInterfaces()?.toList().orEmpty()
            val candidates = interfaces
                .filter { it.isUp && !it.isLoopback }
                .flatMap { iface ->
                    iface.inetAddresses.toList().map { address -> iface.name to address }
                }
                .filter { (_, address) ->
                    address is Inet4Address && !address.isLoopbackAddress && address.isSiteLocalAddress
                }
            val preferred = candidates.firstOrNull { (name, _) ->
                name.startsWith("wlan", ignoreCase = true) || name.startsWith("ap", ignoreCase = true)
            } ?: candidates.firstOrNull()
            preferred?.second?.hostAddress ?: "未连接 Wi-Fi"
        } catch (_: Exception) {
            "未连接 Wi-Fi"
        }
    }

    private fun persist(update: android.content.SharedPreferences.Editor.() -> Unit) {
        val context = appContext ?: return
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit { update() }
    }

    private fun framesToMs(frames: Long): Int = ((frames * 1000L) / SAMPLE_RATE).toInt()

    private fun startErrorText(code: Int): String = when (code) {
        -1 -> "端口 $AUDIO_PORT 被占用"
        -2 -> "网络套接字初始化失败"
        -3 -> "无法创建接收线程"
        -4 -> "端口无效"
        -100 -> "接收库加载失败"
        else -> "启动失败，错误码 $code"
    }

    const val MIN_ALLOWED_BUFFER_MS = MIN_BUFFER_MS
    const val MAX_ALLOWED_BUFFER_MS = MAX_BUFFER_MS

    /** 把滑块浮点值吸附到 5 ms 档位。 */
    fun normalizeBufferMs(value: Float): Int =
        ((value / 5f).roundToInt() * 5).coerceIn(MIN_BUFFER_MS, MAX_BUFFER_MS)

    private const val PREFS_NAME = "ackaudio"
    private const val KEY_BUFFER_MS = "buffer_ms"
    private const val KEY_VOLUME = "volume"
    private const val KEY_WIRED_FAST = "wired_fast"
}
