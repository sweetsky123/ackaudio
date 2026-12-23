package com.sweetsky.ackaudio

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import com.sweetsky.ackaudio.ui.AckAudioTheme
import com.sweetsky.ackaudio.ui.ReceiverScreen

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        ReceiverEngine.ensureInitialized(applicationContext)
        setContent {
            AckAudioTheme {
                ReceiverScreen()
            }
        }
    }
}
