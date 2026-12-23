package com.sweetsky.ackaudio.ui

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

val AppBackground = Color(0xFF0C1119)
val AppCard = Color(0xFF171F2C)
val AppCardBorder = Color(0xFF2B384B)
val AppText = Color(0xFFE2E8F0)
val AppMuted = Color(0xFF8B98AB)
val AppGreen = Color(0xFF4ADE80)
val AppAmber = Color(0xFFFBBF24)
val AppRed = Color(0xFFF87171)
val AppAccent = Color(0xFF38BDF8)

private val AckDarkColors = darkColorScheme(
    primary = AppGreen,
    onPrimary = Color(0xFF052E16),
    secondary = AppAccent,
    onSecondary = Color(0xFF082F49),
    background = AppBackground,
    onBackground = AppText,
    surface = AppCard,
    onSurface = AppText,
    surfaceVariant = Color(0xFF1F2A3A),
    onSurfaceVariant = AppMuted,
    outline = AppCardBorder,
    error = AppRed,
    onError = Color(0xFF450A0A),
)

@Composable
fun AckAudioTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = AckDarkColors,
        content = content,
    )
}
