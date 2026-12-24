package com.sweetsky.ackaudio.ui

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberSliderState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.sweetsky.ackaudio.KeepAlive
import com.sweetsky.ackaudio.ReceiverEngine
import com.sweetsky.ackaudio.ReceiverUiState
import java.util.Locale
import kotlin.math.roundToInt

@Composable
fun ReceiverScreen() {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val state by ReceiverEngine.state.collectAsStateWithLifecycle()
    var batteryWhitelisted by remember {
        mutableStateOf(KeepAlive.isIgnoringBatteryOptimizations(context))
    }
    var startAfterKeepAlive by remember { mutableStateOf(false) }
    val batteryLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) {
        batteryWhitelisted = KeepAlive.isIgnoringBatteryOptimizations(context)
        if (startAfterKeepAlive) {
            startAfterKeepAlive = false
            ReceiverEngine.requestStart(context)
        }
    }
    val requestKeepAlive: (Boolean) -> Unit = { thenStart ->
        startAfterKeepAlive = thenStart
        val opened = try {
            batteryLauncher.launch(KeepAlive.batteryRequestIntent(context))
            true
        } catch (_: Exception) {
            false
        }
        if (!opened) {
            val fallback = try {
                batteryLauncher.launch(KeepAlive.batterySettingsIntent())
                true
            } catch (_: Exception) {
                false
            }
            if (!fallback) {
                startAfterKeepAlive = false
                if (thenStart) {
                    ReceiverEngine.requestStart(context)
                } else {
                    KeepAlive.openAutoStartSettings(context)
                }
            }
        }
    }
    val startReceiver: () -> Unit = {
        if (KeepAlive.isIgnoringBatteryOptimizations(context)) {
            ReceiverEngine.requestStart(context)
        } else {
            // 开始接收前顺带弹出系统的一键忽略电池优化确认框。
            requestKeepAlive(true)
        }
    }
    val permissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) {
        // 即使通知权限被拒绝，前台服务仍可运行，因此继续启动。
        startReceiver()
    }
    val onStart: () -> Unit = {
        val needsPermission = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(
                context,
                Manifest.permission.POST_NOTIFICATIONS,
            ) != PackageManager.PERMISSION_GRANTED
        if (needsPermission) {
            permissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        } else {
            startReceiver()
        }
    }
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_RESUME -> {
                    batteryWhitelisted = KeepAlive.isIgnoringBatteryOptimizations(context)
                    ReceiverEngine.setUiVisible(true)
                }
                Lifecycle.Event.ON_STOP -> ReceiverEngine.setUiVisible(false)
                else -> {}
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        ReceiverEngine.setUiVisible(true)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            ReceiverEngine.setUiVisible(false)
        }
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(AppBackground)
            .windowInsetsPadding(WindowInsets.safeDrawing),
    ) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp, vertical = 16.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Header()
            StatusCard(
                state = state,
                onStart = onStart,
                onStop = { ReceiverEngine.requestStop(context) },
            )
            KeepAliveCard(
                batteryWhitelisted = batteryWhitelisted,
                onEnableKeepAlive = { requestKeepAlive(false) },
                onOpenAutoStart = { KeepAlive.openAutoStartSettings(context) },
            )
            BufferCard(state)
            VolumeCard(state)
            TipsCard()
            Text(
                text = "电脑端按模式处理音频，手机端 5 ms 分块低延迟输出",
                modifier = Modifier.fillMaxWidth(),
                textAlign = TextAlign.Center,
                fontSize = 11.sp,
                color = AppMuted.copy(alpha = 0.8f),
            )
            Spacer(Modifier.height(6.dp))
        }
    }
}

@Composable
private fun Header() {
    Column {
        Text(
            text = "AckAudio",
            fontSize = 32.sp,
            fontWeight = FontWeight.Bold,
            color = AppText,
        )
        Spacer(Modifier.height(4.dp))
        Text(
            text = "接收电脑声音，手机接耳机收听",
            fontSize = 14.sp,
            color = AppMuted,
        )
    }
}

@Composable
private fun StatusCard(
    state: ReceiverUiState,
    onStart: () -> Unit,
    onStop: () -> Unit,
) {
    val statusColor = when {
        state.running && state.streamActive -> AppGreen
        state.running -> AppAmber
        state.error != null -> AppRed
        else -> AppMuted
    }
    val statusText = when {
        state.running && state.streamActive -> "正在播放"
        state.running -> "等待电脑连接"
        state.error != null -> "启动失败"
        else -> "未启动"
    }

    SectionCard {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Box(
                modifier = Modifier
                    .size(10.dp)
                    .clip(CircleShape)
                    .background(statusColor),
            )
            Spacer(Modifier.width(8.dp))
            Text(
                text = statusText,
                fontSize = 16.sp,
                fontWeight = FontWeight.SemiBold,
                color = AppText,
            )
            Spacer(Modifier.weight(1f))
            if (state.running) {
                Text(
                    text = "运行中",
                    fontSize = 12.sp,
                    color = AppMuted,
                )
            }
        }
        Spacer(Modifier.height(12.dp))

        if (state.running) {
            Text(text = "本机接收地址", fontSize = 12.sp, color = AppMuted)
            Spacer(Modifier.height(4.dp))
            Text(
                text = "${state.localIp}:${state.port}",
                fontSize = 24.sp,
                fontWeight = FontWeight.Bold,
                fontFamily = FontFamily.Monospace,
                color = AppText,
            )
            Spacer(Modifier.height(6.dp))
            Text(
                text = "无线在电脑端搜索设备或填写地址，USB 连接时在电脑端选择 USB 数据线。",
                fontSize = 13.sp,
                lineHeight = 19.sp,
                color = AppMuted,
            )
            Spacer(Modifier.height(14.dp))
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                StatItem("当前缓冲", "${state.bufferedMs} ms")
                StatItem("丢包率", lossRateText(state))
                StatItem("欠载", "${state.underruns} 次")
            }
            Spacer(Modifier.height(12.dp))
            Text(
                text = "目标缓冲 ${state.targetMs} ms，5 ms 音频包，" + when {
                    !state.streamActive -> "等待电脑数据"
                    state.wiredLink -> "当前链路 USB 数据线"
                    else -> "当前链路 无线 Wi-Fi"
                },
                fontSize = 12.sp,
                color = AppMuted,
            )
        } else {
            Text(
                text = if (state.error != null) {
                    "接收没有运行，处理下面的问题后可重新启动。"
                } else {
                    "启动后手机在 ${state.port} 端口同时接收无线和 USB 音频。"
                },
                fontSize = 13.sp,
                lineHeight = 19.sp,
                color = AppMuted,
            )
        }

        if (state.error != null) {
            Spacer(Modifier.height(10.dp))
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(12.dp))
                    .background(AppRed.copy(alpha = 0.12f))
                    .padding(12.dp),
            ) {
                Text(
                    text = state.error,
                    fontSize = 13.sp,
                    lineHeight = 19.sp,
                    color = AppRed,
                )
            }
        }

        Spacer(Modifier.height(16.dp))
        Button(
            onClick = onStart,
            enabled = !state.running,
            modifier = Modifier
                .fillMaxWidth()
                .height(52.dp),
            shape = RoundedCornerShape(14.dp),
            colors = ButtonDefaults.buttonColors(
                containerColor = AppGreen,
                contentColor = Color(0xFF052E16),
                disabledContainerColor = Color(0xFF1F2937),
                disabledContentColor = Color(0xFF64748B),
            ),
        ) {
            Text(
                text = if (state.running) "正在接收" else "启动接收",
                fontSize = 16.sp,
                fontWeight = FontWeight.SemiBold,
            )
        }
        if (state.running) {
            Spacer(Modifier.height(10.dp))
            OutlinedButton(
                onClick = onStop,
                modifier = Modifier
                    .fillMaxWidth()
                    .height(46.dp),
                shape = RoundedCornerShape(14.dp),
                border = BorderStroke(1.dp, AppRed.copy(alpha = 0.6f)),
                colors = ButtonDefaults.outlinedButtonColors(contentColor = AppRed),
            ) {
                Text(
                    text = "停止接收",
                    fontSize = 15.sp,
                    fontWeight = FontWeight.Medium,
                )
            }
        }
    }
}

@Composable
private fun StatItem(label: String, value: String) {
    Column {
        Text(text = label, fontSize = 12.sp, color = AppMuted)
        Spacer(Modifier.height(2.dp))
        Text(
            text = value,
            fontSize = 17.sp,
            fontWeight = FontWeight.SemiBold,
            fontFamily = FontFamily.Monospace,
            color = AppText,
        )
    }
}

@Composable
private fun KeepAliveCard(
    batteryWhitelisted: Boolean,
    onEnableKeepAlive: () -> Unit,
    onOpenAutoStart: () -> Unit,
) {
    SectionCard {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = "后台保活",
                fontSize = 16.sp,
                fontWeight = FontWeight.SemiBold,
                color = AppText,
            )
            Row(verticalAlignment = Alignment.CenterVertically) {
                Box(
                    modifier = Modifier
                        .size(8.dp)
                        .clip(CircleShape)
                        .background(if (batteryWhitelisted) AppGreen else AppAmber),
                )
                Spacer(Modifier.width(6.dp))
                Text(
                    text = if (batteryWhitelisted) "已开启" else "未开启",
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    color = if (batteryWhitelisted) AppGreen else AppAmber,
                )
            }
        }
        Spacer(Modifier.height(8.dp))
        Text(
            text = "加入电池优化白名单后，锁屏和切到后台时系统不容易清理接收服务。" +
                "保活只在接收期间持有前台服务和必要唤醒锁，退到后台后停止统计轮询。",
            fontSize = 12.sp,
            lineHeight = 18.sp,
            color = AppMuted,
        )
        Spacer(Modifier.height(10.dp))
        if (!batteryWhitelisted) {
            Button(
                onClick = onEnableKeepAlive,
                modifier = Modifier
                    .fillMaxWidth()
                    .height(42.dp),
                shape = RoundedCornerShape(12.dp),
                colors = ButtonDefaults.buttonColors(
                    containerColor = AppGreen,
                    contentColor = Color(0xFF052E16),
                ),
            ) {
                Text(
                    text = "一键保活",
                    fontSize = 14.sp,
                    fontWeight = FontWeight.SemiBold,
                )
            }
            Spacer(Modifier.height(6.dp))
        }
        OutlinedButton(
            onClick = onOpenAutoStart,
            modifier = Modifier
                .fillMaxWidth()
                .height(40.dp),
            shape = RoundedCornerShape(12.dp),
            border = BorderStroke(1.dp, AppCardBorder),
            colors = ButtonDefaults.outlinedButtonColors(contentColor = AppAccent),
        ) {
            Text(
                text = "打开自启动设置",
                fontSize = 13.sp,
                fontWeight = FontWeight.Medium,
            )
        }
        Spacer(Modifier.height(6.dp))
        Text(
            text = "部分小米、华为、OPPO、vivo 设备还需在厂商设置中允许自启动和后台运行。",
            fontSize = 11.sp,
            lineHeight = 16.sp,
            color = AppMuted,
        )
    }
}

@Composable
private fun BufferCard(state: ReceiverUiState) {
    SectionCard {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = "接收缓冲",
                fontSize = 16.sp,
                fontWeight = FontWeight.SemiBold,
                color = AppText,
            )
            Text(
                text = "${state.desiredBufferMs} ms",
                fontSize = 16.sp,
                fontWeight = FontWeight.Bold,
                color = AppAccent,
            )
        }
        val sliderState = rememberSliderState(
            value = state.desiredBufferMs.toFloat(),
            steps = 17,
            trackRange = ReceiverEngine.MIN_ALLOWED_BUFFER_MS.toFloat()..
                ReceiverEngine.MAX_ALLOWED_BUFFER_MS.toFloat(),
        )
        sliderState.value = state.desiredBufferMs.toFloat()
        Slider(
            state = sliderState,
            onValueChange = {
                ReceiverEngine.setBufferMs(ReceiverEngine.normalizeBufferMs(it), persist = false)
            },
            onValueChangeFinished = {
                ReceiverEngine.setBufferMs(ReceiverEngine.state.value.desiredBufferMs)
            },
            colors = SliderDefaults.colors(
                thumbColor = AppGreen,
                activeTrackColor = AppGreen,
                inactiveTrackColor = AppCardBorder,
            ),
        )
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Text(text = "延迟更低", fontSize = 11.sp, color = AppMuted)
            Text(text = "抗抖动更稳", fontSize = 11.sp, color = AppMuted)
        }
        Spacer(Modifier.height(6.dp))
        Text(
            text = if (state.targetMs != state.desiredBufferMs) {
                "已自动上调到 ${state.targetMs} ms 抵抗抖动，重新启动后回到设定值。"
            } else {
                "默认 15 ms，遇到欠载自动上调，最高 60 ms。USB 可试 10 到 15 ms。"
            },
            fontSize = 12.sp,
            lineHeight = 18.sp,
            color = AppMuted,
        )
        Spacer(Modifier.height(8.dp))
        Row(verticalAlignment = Alignment.CenterVertically) {
            Checkbox(
                checked = state.wiredFast,
                onCheckedChange = { ReceiverEngine.setWiredFast(it) },
            )
            Spacer(Modifier.width(4.dp))
            Text(
                text = "有线极速自适应",
                fontSize = 14.sp,
                fontWeight = FontWeight.Medium,
                color = AppText,
            )
        }
        Text(
            text = "仅 USB 链路生效：欠载自动上调，连续稳定 30 秒后逐步回落到设定值。链路差时可能反复波动。",
            fontSize = 12.sp,
            lineHeight = 18.sp,
            color = AppMuted,
        )
    }
}

@Composable
private fun VolumeCard(state: ReceiverUiState) {
    SectionCard {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = "接收音量",
                fontSize = 16.sp,
                fontWeight = FontWeight.SemiBold,
                color = AppText,
            )
            Text(
                text = "${(state.volume * 100).roundToInt()}%",
                fontSize = 16.sp,
                fontWeight = FontWeight.Bold,
                color = AppAccent,
            )
        }
        val sliderState = rememberSliderState(
            value = state.volume,
            trackRange = 0f..1f,
        )
        sliderState.value = state.volume
        Slider(
            state = sliderState,
            onValueChange = { ReceiverEngine.setVolume(it, persist = false) },
            onValueChangeFinished = {
                ReceiverEngine.setVolume(ReceiverEngine.state.value.volume)
            },
            colors = SliderDefaults.colors(
                thumbColor = AppGreen,
                activeTrackColor = AppGreen,
                inactiveTrackColor = AppCardBorder,
            ),
        )
        Text(
            text = "这里只调接收音量，手机音量键仍可独立调节。",
            fontSize = 12.sp,
            lineHeight = 18.sp,
            color = AppMuted,
        )
    }
}

@Composable
private fun TipsCard() {
    SectionCard {
        Text(
            text = "使用提示",
            fontSize = 15.sp,
            fontWeight = FontWeight.SemiBold,
            color = AppText,
        )
        Spacer(Modifier.height(10.dp))
        Tip("电脑端先点开始传输，手机端再启动接收。")
        Tip("USB 传输：手机开启 USB 调试，用数据线连接电脑，在电脑端选择 USB 数据线。")
        Tip("无线传输建议使用 5 GHz Wi-Fi，手机尽量靠近路由器。")
        Tip("插入有线耳机后，系统会自动切换输出。")
        Tip("卡顿或爆音时，把接收缓冲调大一点。")
    }
}

@Composable
private fun Tip(text: String) {
    Row(modifier = Modifier.padding(vertical = 3.dp)) {
        Text(text = "·", fontSize = 13.sp, color = AppGreen)
        Spacer(Modifier.width(8.dp))
        Text(
            text = text,
            fontSize = 13.sp,
            lineHeight = 19.sp,
            color = AppMuted,
        )
    }
}

@Composable
private fun SectionCard(content: @Composable ColumnScope.() -> Unit) {
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(22.dp),
        color = AppCard,
        border = BorderStroke(1.dp, AppCardBorder),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(18.dp),
            content = content,
        )
    }
}

private fun lossRateText(state: ReceiverUiState): String {
    val total = state.packets + state.lost
    if (total <= 0L) return "0.0%"
    val rate = state.lost * 100.0 / total
    return String.format(Locale.US, "%.1f%%", rate)
}
