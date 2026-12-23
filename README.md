# AckAudio

把 Windows 电脑正在播放的声音实时送到 Android 手机。手机接有线耳机收听，绕开电脑 3.5 mm 接口的底噪和电流声。

## 功能

- 采集 Windows 默认播放设备的回环音频，不依赖麦克风，也不需要音频线。
- 5 ms PCM 音频包直接走 UDP，无编码延迟，48 kHz 双声道 16 bit，固定码率约 1.54 Mbps。
- 手机端 AudioTrack 低延迟输出，插入有线耳机后由系统自动切换。
- 局域网自动发现，支持广播搜索，也支持手动填写 IP 和端口。
- 抖动缓冲 15 到 100 ms 可调，默认 30 ms，运行中可改。
- 丢包隐藏、重复包过滤、迟到包丢弃、时间线跳变自动重同步。
- 发送端使用 rockbox-dsp 做音频处理：10 段均衡预设、Meier 耳机串音、防削波限幅。
- 手机端前台服务保活，熄屏继续播放，通知栏可停止。
- 手机端可调接收音量，状态页显示缓冲、丢包率、欠载次数。

## 延迟构成

端到端延迟由几段组成，任何一段都会叠加：

| 环节 | 典型值 | 说明 |
| --- | --- | --- |
| Windows 回环采集 | 10 到 15 ms | WASAPI 共享模式引擎周期，事件驱动优先，不支持时退回 2 ms 轮询 |
| 打包 | 5 ms | 每个 UDP 包携带 5 ms 音频 |
| 局域网 | 1 到 10 ms | 5 GHz Wi-Fi 通常优于 2.4 GHz |
| 手机抖动缓冲 | 默认 30 ms | 可调到 15 ms 追求更低延迟，或调大抗卡顿 |
| Android 输出 | 约 20 ms | AudioTrack 低延迟模式，失败时退回普通流式输出 |
| 限幅器 | 3 ms | rockbox 压缩器预读，可在发送端关闭 |

默认配置下常见总延迟约 60 到 90 ms。把手机缓冲调到 15 ms 并关闭限幅可以再低约 20 ms。蓝牙耳机会额外增加 100 ms 以上，不适合低延迟场景。

## 仓库结构

```text
ackaudio-proto/      Rust 协议库：音频包、发现包
ackaudio-audio/      Rust 音频管线：封装 rockbox-dsp
ackaudio-sender/     Windows 发送端，Rust + eframe
ackaudio-receiver/   Android 原生核心，Rust + JNI
android/             Android 应用，Kotlin + Jetpack Compose + Gradle
.github/workflows/   GitHub Actions 构建
```

## 编译产物

推送代码或手动触发 `build` 工作流后，在 Actions 页面下载以下产物：

| 产物 | 架构 | 内容 |
| --- | --- | --- |
| `ackaudio-sender-windows-x64` | x86_64 | 单个 exe |
| `ackaudio-sender-windows-x86` | i686 | 单个 exe |
| `ackaudio-android-arm64-v8a` | arm64-v8a | 单个 APK |
| `ackaudio-android-armeabi-v7a` | armeabi-v7a | 单个 APK |
| `ackaudio-android-x86_64` | x86_64 | 单个 APK，模拟器用 |

Windows exe 只依赖系统 DLL，不附带其他文件。APK 每个包只包含对应架构的 `libackaudio_receiver.so`，原生库按 16 KB 页对齐。APK 使用调试证书签名，正式发布前请替换为自己的签名。

推送 `v` 开头的标签时，工作流会额外创建 GitHub Release 并附上全部产物。

## 使用方法

1. 电脑和手机连接同一个局域网，优先使用 5 GHz Wi-Fi。
2. 在手机安装对应架构的 APK，打开应用，点击“启动接收”。首次启动按提示允许通知权限。
3. 手机界面会显示本机接收地址，例如 `192.168.1.20:47800`。
4. 在电脑打开 `ackaudio-sender.exe`，点击“搜索设备”。列表出现手机后点击选择。
5. 搜索不到时，在电脑手动填写手机显示的 IP 和端口，端口默认 `47800`。
6. 点击电脑端“开始传输”。手机状态变为“正在播放”后即可在耳机里听到电脑声音。
7. 电脑端选择均衡预设、是否开启耳机串音和限幅，手机端调整接收缓冲和音量。

停止时先点电脑“停止传输”，再点手机“停止接收”。电脑端关闭窗口会自动停止采集。

## 端口与配置

| 用途 | 协议 | 端口 |
| --- | --- | --- |
| 音频数据 | UDP | 47800 |
| 设备发现 | UDP 广播 | 47801 |

- Windows 配置保存在 `%APPDATA%\AckAudio\config.json`，记录上次目标 IP、端口、均衡预设、串音和限幅开关。
- Android 配置保存在应用私有 SharedPreferences `ackaudio`，记录缓冲毫秒数和接收音量。
- Windows 防火墙首次询问时，请允许程序访问专用网络。发现失败时，手动填写 IP 仍可传输。

## 本地构建

### 环境版本

| 工具 | 版本 |
| --- | --- |
| Rust | stable，edition 2024 |
| Gradle | 9.9.4 |
| Android Gradle Plugin | 9.5.3 |
| Kotlin | 2.2.10 |
| JDK | 25 |
| Compose BOM | 2026.12.00 |
| compileSdk | 37.2 |
| targetSdk | 37 |
| minSdk | 26 |
| Build-Tools | 37.0.0 |
| NDK | 30.0.16248370 |
| cargo-ndk | 4.1.2 |

### Rust 测试

```bash
cargo test -p ackaudio-proto -p ackaudio-audio -p ackaudio-receiver
```

rockbox-dsp 的 C 源码使用 GCC 扩展，MSVC 无法编译。在 Windows 上运行音频模块测试时请指定 GNU 目标：

```bash
cargo test -p ackaudio-audio --target x86_64-pc-windows-gnu
```

### Windows 发送端

需要 MinGW GCC。Windows 可用 MSYS2 的 MINGW64，Linux 可安装 `gcc-mingw-w64-x86-64` 和 `gcc-mingw-w64-i686` 交叉编译。

```bash
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu -p ackaudio-sender
```

输出：`target/x86_64-pc-windows-gnu/release/ackaudio-sender.exe`。

32 位版本把目标换成 `i686-pc-windows-gnu`。

### Android APK

需要 JDK 25、Android SDK Platform 37.2、Build-Tools 37.0.0、NDK 30.0.16248370、cargo-ndk 4.1.2，并安装三个 Rust 目标：

```bash
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
cargo install cargo-ndk --version 4.1.2 --locked
export ANDROID_HOME=/path/to/android-sdk
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/30.0.16248370"
cd android
./gradlew assembleRelease
```

Gradle 的 `cargoBuildRust` 任务会调用 `cargo ndk` 编译 `ackaudio-receiver`，把 `.so` 放到 `app/src/main/jniLibs/<abi>/`，再按 ABI 拆分成三个 APK。输出目录：`android/app/build/outputs/apk/release/`。

## 协议

音频包固定 28 字节包头加 PCM 负载，全部小端：

| 偏移 | 长度 | 字段 |
| --- | --- | --- |
| 0 | 4 | 魔数 `ACKA` |
| 4 | 1 | 协议版本，当前为 1 |
| 5 | 1 | 包类型，1 表示音频 |
| 6 | 1 | 标志位 |
| 7 | 1 | 包头长度，固定 28 |
| 8 | 4 | `stream_id`，每次开始传输随机生成 |
| 12 | 4 | 序号，逐包加 1 |
| 16 | 4 | 时间戳，单位采样帧，48 kHz 计数，32 位回绕 |
| 20 | 2 | 本包帧数，默认 240 |
| 22 | 2 | 负载字节数 |
| 24 | 4 | 保留 |
| 28 | 960 | 交错立体声 S16LE |

发现包使用魔数 `ACKD`，12 字节头加设备名 UTF-8。接收端监听 47801，收到请求后单播回复数据端口和设备名。设备名最长 48 字节。

接收端根据 `stream_id` 区分发送端，500 ms 内忽略其他来源，避免两台电脑同时抢占。序号连续但时间戳跳变视为采集暂停，清空旧缓冲并重新预存目标延迟。序号缺口不超过 20 个包时用上一帧淡出隐藏，超过时直接重同步。

## 音频处理

所有 DSP 在发送端执行一次，手机端直接播放 PCM，避免二次处理增加延迟。

- 均衡预设：直通、低音增强、人声清晰、柔和耐听。使用 Rockbox 10 段均衡，正向增益总和作为前级衰减，防止削波。
- 耳机串音：Meier 模式，适合耳机长时间听立体声音源。
- 防削波限幅：Rockbox 压缩器，阈值 -1 dB，软拐点，比率 1:limit，启动 5 ms，释放 80 ms，带 3 ms 预读。
- 采样率转换：系统混音格式不是 48 kHz 时由 Rockbox 重采样到 48 kHz。
- 声道下混：Windows 混音超过双声道时，按标准声道掩码把前置、中置、环绕混到左右声道。

rockbox-dsp 内部使用进程级静态状态，同一进程只能运行一个 DSP 实例。发送端只在采集线程中创建和使用管线。

## 排障

**搜索不到设备**

确认手机已点“启动接收”，电脑和手机在同一子网，路由器未开启 AP 隔离。Windows 防火墙允许程序访问专用网络。仍不行时，在电脑手动填写手机显示的 IP 和端口。

**连接后没有声音**

看手机状态是否从“等待电脑连接”变成“正在播放”。确认电脑正在播放声音，系统默认输出设备正确。检查手机媒体音量，不是通话音量。电脑端日志会显示采集设备名和混音格式。

**声音断续或爆音**

把手机接收缓冲从 30 ms 调大，例如 50 或 80 ms。优先使用 5 GHz Wi-Fi，关闭手机省电限制，保持手机靠近路由器。查看丢包率和欠载次数，持续上升说明无线链路不稳定。

**电脑端启动失败**

日志会显示具体原因，常见情况是没有默认播放设备、设备被独占、COM 初始化失败。确认系统有正在工作的播放设备，关闭占用独占模式的音频软件后重试。默认播放设备切换后需要重新开始传输。

**延迟偏高**

把手机缓冲调到 15 到 20 ms，关闭电脑端限幅，使用 5 GHz Wi-Fi，避免蓝牙耳机。Android 设备不支持低延迟 AudioTrack 时会使用普通输出缓冲，延迟会更高。

**安卓安装失败**

确认 APK 架构与手机匹配。绝大多数手机使用 `arm64-v8a`。电脑端模拟器使用 `x86_64`。老设备使用 `armeabi-v7a`。

**电脑端中文显示为方框**

发送端直接读取系统自带的微软雅黑、黑体、等线或微软正黑体。精简版 Windows 缺少中文字体时，安装中文语言包或补充字体即可。

**手机熄屏后停止**

确认系统电池优化没有限制 AckAudio，允许后台运行。应用运行时会持有前台服务、Wi-Fi 低延迟锁和部分唤醒锁。不同厂商的省电策略差异较大，需要在系统设置中单独放行。

## 安全说明

音频和发现协议是明文 UDP，没有认证和加密，只适合可信局域网。不要在公共 Wi-Fi 使用。任何能访问手机 UDP 47800 端口的设备都可以发送音频，接收端同一时间只接受一路流。

## 许可

项目整体按 GPL-2.0-or-later 发布，因为 rockbox-dsp 及其内置的 Rockbox DSP C 源码使用 GPL-2.0-or-later。其他依赖遵循各自许可证，包括 MIT、Apache-2.0、BSD-3-Clause。
