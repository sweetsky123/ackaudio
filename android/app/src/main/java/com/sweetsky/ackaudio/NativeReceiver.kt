@file:JvmName("NativeReceiver")

package com.sweetsky.ackaudio

// 顶层 external 函数会编译成 NativeReceiver 类的静态 native 方法，
// 与 Rust 侧 Java_com_sweetsky_ackaudio_NativeReceiver_* 符号一一对应。
@Suppress("unused")
private val nativeLibraryLoaded: Unit = System.loadLibrary("ackaudio_receiver")

external fun nativeStart(port: Int, deviceName: String, bufferMs: Int): Int

external fun nativeStop()

external fun nativeRead(out: ShortArray, frames: Int): Int

external fun nativeGetStats(): LongArray

external fun nativeSetBufferMs(bufferMs: Int): Int

external fun nativeSetWiredFast(enabled: Boolean): Int
