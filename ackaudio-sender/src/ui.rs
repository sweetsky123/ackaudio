//! Windows 发送端界面。

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use ackaudio_audio::{EqPreset, PipelineConfig};
use eframe::egui::{self, Color32, RichText};

use crate::adb::{self, AdbDevice};
use crate::capture::{CaptureRequest, OutputTarget, SenderHandle, SenderSnapshot, SenderState};
use crate::config::{self, AppConfig};
use crate::discovery::{self, DiscoveredDevice};

const BG: Color32 = Color32::from_rgb(12, 17, 25);
const CARD: Color32 = Color32::from_rgb(23, 31, 44);
const CARD_BORDER: Color32 = Color32::from_rgb(43, 56, 75);
const TEXT: Color32 = Color32::from_rgb(226, 232, 240);
const MUTED: Color32 = Color32::from_rgb(139, 152, 171);
const GREEN: Color32 = Color32::from_rgb(34, 197, 94);
const RED: Color32 = Color32::from_rgb(239, 68, 68);
const AMBER: Color32 = Color32::from_rgb(245, 158, 11);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportMode {
    Wifi,
    Usb,
}

impl TransportMode {
    fn key(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Usb => "usb",
        }
    }

    fn from_key(key: &str) -> Self {
        match key {
            "usb" => Self::Usb,
            _ => Self::Wifi,
        }
    }
}

pub struct SenderApp {
    transport: TransportMode,
    target_ip: String,
    target_port: String,
    usb_serial: String,
    adb_path: String,
    usb_devices: Vec<AdbDevice>,
    usb_scanning: bool,
    usb_rx: Option<Receiver<Result<Vec<AdbDevice>, String>>>,
    usb_searched: bool,
    preset: EqPreset,
    crossfeed: bool,
    limiter: bool,
    low_latency: bool,
    sender: Option<SenderHandle>,
    snapshot: Option<SenderSnapshot>,
    failure_logged: bool,
    scanning: bool,
    discovery_rx: Option<Receiver<Vec<DiscoveredDevice>>>,
    devices: Vec<DiscoveredDevice>,
    searched_once: bool,
    logs: VecDeque<String>,
}

impl SenderApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let saved = config::load();
        install_chinese_font(&cc.egui_ctx);
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let adb_path = if saved.adb_path.trim().is_empty() {
            adb::find_adb()
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        } else {
            saved.adb_path.clone()
        };
        let mut app = Self {
            transport: TransportMode::from_key(&saved.transport),
            target_ip: saved.target_ip.clone(),
            target_port: saved.target_port.to_string(),
            usb_serial: saved.usb_serial.clone(),
            adb_path,
            usb_devices: Vec::new(),
            usb_scanning: false,
            usb_rx: None,
            usb_searched: false,
            preset: EqPreset::from_key(&saved.preset),
            crossfeed: saved.crossfeed,
            limiter: saved.limiter,
            low_latency: saved.low_latency,
            sender: None,
            snapshot: None,
            failure_logged: false,
            scanning: false,
            discovery_rx: None,
            devices: Vec::new(),
            searched_once: false,
            logs: VecDeque::new(),
        };
        app.push_log("已就绪。手机端启动接收后，选择 Wi-Fi 或 USB 连接。");
        if app.transport == TransportMode::Usb && !app.adb_path.trim().is_empty() {
            app.start_usb_scan();
        }
        app
    }

    fn push_log(&mut self, line: impl Into<String>) {
        if self.logs.len() >= 80 {
            self.logs.pop_front();
        }
        self.logs.push_back(line.into());
    }

    fn persist_config(&mut self) {
        let config = AppConfig {
            target_ip: self.target_ip.trim().to_owned(),
            target_port: self
                .target_port
                .trim()
                .parse()
                .unwrap_or(ackaudio_proto::AUDIO_PORT),
            preset: self.preset.key().to_owned(),
            crossfeed: self.crossfeed,
            limiter: self.limiter,
            low_latency: self.low_latency,
            transport: self.transport.key().to_owned(),
            usb_serial: self.usb_serial.trim().to_owned(),
            adb_path: self.adb_path.trim().to_owned(),
        };
        if let Err(err) = config::save(&config) {
            self.push_log(format!("保存配置失败: {err}"));
        }
    }

    fn start_discovery(&mut self) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        self.searched_once = true;
        self.devices.clear();
        self.push_log("正在搜索局域网设备");
        let (tx, rx) = mpsc::channel();
        self.discovery_rx = Some(rx);
        std::thread::spawn(move || {
            let devices = discovery::discover_devices(Duration::from_millis(950));
            let _ = tx.send(devices);
        });
    }

    fn start_usb_scan(&mut self) {
        if self.usb_scanning {
            return;
        }
        if self.adb_path.trim().is_empty()
            && let Some(found) = adb::find_adb()
        {
            self.adb_path = found.display().to_string();
        }
        let adb_text = self.adb_path.trim().to_owned();
        if adb_text.is_empty() {
            self.usb_searched = true;
            self.push_log("未找到 adb，请填写 platform-tools 中的 adb.exe 路径");
            return;
        }
        self.usb_scanning = true;
        self.usb_searched = true;
        self.usb_devices.clear();
        self.push_log("正在扫描 USB 设备");
        let (tx, rx) = mpsc::channel();
        self.usb_rx = Some(rx);
        let path = PathBuf::from(adb_text);
        std::thread::spawn(move || {
            let _ = tx.send(adb::list_devices(&path));
        });
    }

    fn start_transfer(&mut self) {
        if let Some(mut old) = self.sender.take() {
            old.stop();
        }
        let (output, description) = match self.transport {
            TransportMode::Wifi => {
                let ip_text = self.target_ip.trim().to_owned();
                let Ok(ip) = ip_text.parse::<Ipv4Addr>() else {
                    self.push_log(format!("IP 地址不正确: {ip_text}"));
                    return;
                };
                let port_text = self.target_port.trim().to_owned();
                let Ok(port) = port_text.parse::<u16>() else {
                    self.push_log(format!("端口不正确: {port_text}"));
                    return;
                };
                if port == 0 {
                    self.push_log("端口必须大于 0");
                    return;
                }
                let target = SocketAddr::from((ip, port));
                (OutputTarget::Wifi { target }, target.to_string())
            }
            TransportMode::Usb => {
                if self.adb_path.trim().is_empty()
                    && let Some(found) = adb::find_adb()
                {
                    self.adb_path = found.display().to_string();
                }
                let adb_text = self.adb_path.trim().to_owned();
                if adb_text.is_empty() {
                    self.push_log("未找到 adb，请填写 adb.exe 路径");
                    return;
                }
                let serial = self.usb_serial.trim().to_owned();
                if serial.is_empty() {
                    self.push_log("请先刷新 USB 设备并选择手机");
                    return;
                }
                (
                    OutputTarget::Usb {
                        adb_path: PathBuf::from(adb_text),
                        serial: serial.clone(),
                    },
                    format!("USB {serial}"),
                )
            }
        };
        self.persist_config();
        let config = if self.low_latency {
            PipelineConfig {
                preset: EqPreset::Flat,
                crossfeed: false,
                limiter: false,
            }
        } else {
            PipelineConfig {
                preset: self.preset,
                crossfeed: self.crossfeed,
                limiter: self.limiter,
            }
        };
        let request = CaptureRequest {
            output,
            config,
            low_latency: self.low_latency,
        };
        self.failure_logged = false;
        let handle = SenderHandle::start(request);
        self.snapshot = Some(handle.snapshot());
        self.sender = Some(handle);
        self.push_log(format!("开始传输到 {description}"));
    }

    fn stop_transfer(&mut self) {
        if let Some(mut sender) = self.sender.take() {
            sender.stop();
            self.snapshot = Some(sender.snapshot());
        }
        self.push_log("已停止传输");
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.discovery_rx {
            match rx.try_recv() {
                Ok(devices) => {
                    self.discovery_rx = None;
                    self.scanning = false;
                    let count = devices.len();
                    self.devices = devices;
                    if count == 0 {
                        self.push_log("未发现设备。确认手机端已启动接收，并连接同一 Wi-Fi。");
                    } else {
                        self.push_log(format!("发现 {count} 台设备"));
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.discovery_rx = None;
                    self.scanning = false;
                    self.push_log("搜索线程异常结束");
                }
            }
        }

        if let Some(rx) = &self.usb_rx {
            match rx.try_recv() {
                Ok(Ok(devices)) => {
                    self.usb_rx = None;
                    self.usb_scanning = false;
                    let count = devices.len();
                    let usable = devices.iter().filter(|device| device.usable).count();
                    self.usb_devices = devices;
                    if (self.usb_serial.is_empty()
                        || !self
                            .usb_devices
                            .iter()
                            .any(|device| device.serial == self.usb_serial))
                        && let Some(first) = self.usb_devices.iter().find(|device| device.usable)
                    {
                        self.usb_serial = first.serial.clone();
                    }
                    if count == 0 {
                        self.push_log("未发现 USB 设备。检查数据线、USB 调试开关和驱动。");
                    } else if usable == 0 {
                        self.push_log("发现 USB 设备但尚未授权，请在手机上确认调试授权。");
                    } else {
                        self.push_log(format!("发现 {count} 台 USB 设备"));
                    }
                }
                Ok(Err(err)) => {
                    self.usb_rx = None;
                    self.usb_scanning = false;
                    self.usb_devices.clear();
                    self.push_log(format!("USB 扫描失败: {err}"));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.usb_rx = None;
                    self.usb_scanning = false;
                    self.push_log("USB 扫描线程异常结束");
                }
            }
        }

        if let Some(sender) = &self.sender {
            let snapshot = sender.snapshot();
            if snapshot.state == SenderState::Failed && !self.failure_logged {
                self.failure_logged = true;
                let message = snapshot
                    .error
                    .clone()
                    .unwrap_or_else(|| "未知错误".to_owned());
                self.logs.push_back(format!("采集失败: {message}"));
                while self.logs.len() > 80 {
                    self.logs.pop_front();
                }
            }
            self.snapshot = Some(snapshot);
        }

        let active = self
            .snapshot
            .as_ref()
            .is_some_and(SenderSnapshot::is_active);
        if active || self.scanning || self.usb_scanning {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn snapshot_state(&self) -> (SenderState, bool) {
        match &self.snapshot {
            Some(snapshot) => (snapshot.state, snapshot.is_active()),
            None => (SenderState::Stopped, false),
        }
    }

    fn status_view(
        state: SenderState,
        snapshot: Option<&SenderSnapshot>,
    ) -> (Color32, &'static str) {
        match state {
            SenderState::Starting => (AMBER, "正在连接音频设备"),
            SenderState::Running => (GREEN, "正在传输"),
            SenderState::Failed => (RED, "传输失败"),
            SenderState::Stopped => {
                if snapshot.is_some() {
                    (MUTED, "已停止")
                } else {
                    (MUTED, "未启动")
                }
            }
        }
    }
}

impl Drop for SenderApp {
    fn drop(&mut self) {
        if let Some(mut sender) = self.sender.take() {
            sender.stop();
        }
        self.persist_config();
    }
}

impl eframe::App for SenderApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_background(&ctx);

        let (state, active) = self.snapshot_state();
        let snapshot = self.snapshot.clone();

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(20, 14)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(6.0);
                        ui.label(RichText::new("AckAudio").size(28.0).strong().color(TEXT));
                        ui.label(
                            RichText::new("电脑声音低延迟送到手机，支持 Wi-Fi 与 USB 数据线")
                                .size(13.0)
                                .color(MUTED),
                        );
                        ui.add_space(14.0);

                        let mut start_clicked = false;
                        let mut stop_clicked = false;
                        let mut scan_clicked = false;
                        let mut scan_usb_clicked = false;
                        let mut picked_device: Option<DiscoveredDevice> = None;
                        let mut picked_usb: Option<String> = None;

                        card(ui, "连接", |ui| {
                            ui.add_enabled_ui(!active, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("传输方式").color(MUTED));
                                    ui.selectable_value(
                                        &mut self.transport,
                                        TransportMode::Wifi,
                                        "无线 Wi-Fi",
                                    );
                                    ui.selectable_value(
                                        &mut self.transport,
                                        TransportMode::Usb,
                                        "USB 数据线",
                                    );
                                });
                                ui.add_space(8.0);
                                match self.transport {
                                    TransportMode::Wifi => {
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new("手机 IP").color(MUTED));
                                            ui.add(
                                                egui::TextEdit::singleline(&mut self.target_ip)
                                                    .desired_width(170.0)
                                                    .hint_text("192.168.1.20"),
                                            );
                                            ui.label(RichText::new("端口").color(MUTED));
                                            ui.add(
                                                egui::TextEdit::singleline(&mut self.target_port)
                                                    .desired_width(70.0)
                                                    .hint_text("47800"),
                                            );
                                            if ui
                                                .add_enabled(
                                                    !self.scanning,
                                                    egui::Button::new("搜索设备"),
                                                )
                                                .clicked()
                                            {
                                                scan_clicked = true;
                                            }
                                            if self.scanning {
                                                ui.spinner();
                                            }
                                        });
                                        ui.add_space(6.0);
                                        if !self.devices.is_empty() {
                                            ui.label(
                                                RichText::new("点击选择设备")
                                                    .size(12.0)
                                                    .color(MUTED),
                                            );
                                            for device in &self.devices {
                                                let selected = self.target_ip.trim()
                                                    == device.ip.to_string()
                                                    && self.target_port.trim()
                                                        == device.port.to_string();
                                                let text = format!(
                                                    "{}    {}",
                                                    device.name,
                                                    device.address_text()
                                                );
                                                if ui.selectable_label(selected, text).clicked() {
                                                    picked_device = Some(device.clone());
                                                }
                                            }
                                        } else if self.scanning {
                                            ui.label(
                                                RichText::new("正在搜索同一 Wi-Fi 下的接收端")
                                                    .size(12.0)
                                                    .color(MUTED),
                                            );
                                        } else if self.searched_once {
                                            ui.label(
                                                RichText::new(
                                                    "没有发现设备，可手动填写手机界面显示的 IP 和端口",
                                                )
                                                .size(12.0)
                                                .color(AMBER),
                                            );
                                        } else {
                                            ui.label(
                                                RichText::new(
                                                    "先在手机端点击启动接收，再点搜索设备",
                                                )
                                                .size(12.0)
                                                .color(MUTED),
                                            );
                                        }
                                    }
                                    TransportMode::Usb => {
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new("ADB 路径").color(MUTED));
                                            ui.add(
                                                egui::TextEdit::singleline(&mut self.adb_path)
                                                    .desired_width(360.0)
                                                    .hint_text(r"C:\Android\platform-tools\adb.exe"),
                                            );
                                            if ui
                                                .add_enabled(
                                                    !self.usb_scanning,
                                                    egui::Button::new("刷新 USB 设备"),
                                                )
                                                .clicked()
                                            {
                                                scan_usb_clicked = true;
                                            }
                                            if self.usb_scanning {
                                                ui.spinner();
                                            }
                                        });
                                        ui.add_space(4.0);
                                        ui.label(
                                            RichText::new(
                                                "手机开启 USB 调试并连接数据线，首次使用需在手机上允许调试授权。",
                                            )
                                            .size(12.0)
                                            .color(MUTED),
                                        );
                                        ui.add_space(6.0);
                                        if !self.usb_devices.is_empty() {
                                            ui.label(
                                                RichText::new("点击选择 USB 设备")
                                                    .size(12.0)
                                                    .color(MUTED),
                                            );
                                            for device in &self.usb_devices {
                                                let selected = device.usable
                                                    && self.usb_serial == device.serial;
                                                ui.add_enabled_ui(device.usable, |ui| {
                                                    if ui
                                                        .selectable_label(
                                                            selected,
                                                            &device.display_name,
                                                        )
                                                        .clicked()
                                                    {
                                                        picked_usb = Some(device.serial.clone());
                                                    }
                                                });
                                            }
                                            if let Some(device) = self.usb_devices.iter().find(
                                                |device| {
                                                    device.usable
                                                        && device.serial == self.usb_serial
                                                },
                                            ) {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "已选择: {}",
                                                        device.display_name
                                                    ))
                                                    .size(12.0)
                                                    .color(MUTED),
                                                );
                                            } else if self.usb_devices.iter().all(|d| !d.usable) {
                                                ui.label(
                                                    RichText::new(
                                                        "设备尚未授权或离线，请在手机上确认 USB 调试授权。",
                                                    )
                                                    .size(12.0)
                                                    .color(AMBER),
                                                );
                                            } else {
                                                ui.label(
                                                    RichText::new("请选择一台已授权的设备。")
                                                        .size(12.0)
                                                        .color(AMBER),
                                                );
                                            }
                                        } else if self.usb_scanning {
                                            ui.label(
                                                RichText::new("正在扫描 USB 设备")
                                                    .size(12.0)
                                                    .color(MUTED),
                                            );
                                        } else if self.usb_searched {
                                            ui.label(
                                                RichText::new(
                                                    "未发现 USB 设备。检查数据线、USB 调试开关和驱动。",
                                                )
                                                .size(12.0)
                                                .color(AMBER),
                                            );
                                        } else {
                                            ui.label(
                                                RichText::new(
                                                    "连接数据线后点击刷新 USB 设备。USB 传输不依赖 Wi-Fi。",
                                                )
                                                .size(12.0)
                                                .color(MUTED),
                                            );
                                        }
                                    }
                                }
                            });
                        });

                        card(ui, "音频处理", |ui| {
                            ui.add_enabled_ui(!active, |ui| {
                                ui.horizontal(|ui| {
                                    ui.checkbox(&mut self.low_latency, "极速直通");
                                    ui.label(
                                        RichText::new("关闭全部 DSP，优先最低延迟")
                                            .size(12.0)
                                            .color(MUTED),
                                    );
                                });
                                ui.add_space(4.0);
                                ui.add_enabled_ui(!self.low_latency, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new("均衡预设").color(MUTED));
                                        egui::ComboBox::from_id_salt("eq_preset")
                                            .selected_text(self.preset.label())
                                            .width(150.0)
                                            .show_ui(ui, |ui| {
                                                for preset in EqPreset::ALL {
                                                    ui.selectable_value(
                                                        &mut self.preset,
                                                        preset,
                                                        preset.label(),
                                                    );
                                                }
                                            });
                                    });
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        ui.checkbox(&mut self.crossfeed, "耳机串音");
                                        ui.add_space(12.0);
                                        ui.checkbox(&mut self.limiter, "防削波限幅");
                                    });
                                });
                                ui.label(
                                    RichText::new(if self.low_latency {
                                        "已启用极速直通：不启用均衡、串音和限幅。48 kHz 混音直接发送，其他采样率只做重采样。"
                                    } else {
                                        "均衡、串音与限幅由 rockbox-dsp 处理。限幅有 3 ms 预读。"
                                    })
                                    .size(12.0)
                                    .color(MUTED),
                                );
                            });
                        });

                        card(ui, "传输状态", |ui| {
                            let (dot_color, state_text) =
                                Self::status_view(state, snapshot.as_ref());
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("●").color(dot_color).size(14.0));
                                ui.label(RichText::new(state_text).strong().color(TEXT));
                                if active {
                                    ui.spinner();
                                }
                            });
                            ui.add_space(6.0);
                            ui.vertical(|ui| {
                                stat_row(ui, "输出格式", "48.0 kHz / 16 位 / 双声道");
                                stat_row(ui, "传输码率", "约 1536 kbps");
                                if let Some(snapshot) = &snapshot {
                                    if !snapshot.link.is_empty() {
                                        stat_row(ui, "传输方式", &snapshot.link);
                                    }
                                    let device = if snapshot.device_name.is_empty() {
                                        "等待采集设备".to_owned()
                                    } else {
                                        snapshot.device_name.clone()
                                    };
                                    stat_row(ui, "采集设备", &device);
                                    let capture_format = if snapshot.capture_format.is_empty() {
                                        "等待采集".to_owned()
                                    } else {
                                        format!(
                                            "{} / {}",
                                            snapshot.capture_format,
                                            if snapshot.event_mode {
                                                "事件驱动"
                                            } else {
                                                "轮询"
                                            }
                                        )
                                    };
                                    stat_row(ui, "系统混音", &capture_format);
                                    stat_row(ui, "已发送", &format_bytes(snapshot.bytes));
                                    stat_row(
                                        ui,
                                        "音频包",
                                        &format!(
                                            "{} 包，发送失败 {}",
                                            snapshot.packets, snapshot.send_errors
                                        ),
                                    );
                                    stat_row(ui, "采集帧数", &snapshot.frames.to_string());
                                }
                            });
                            if state == SenderState::Failed
                                && let Some(message) =
                                    snapshot.as_ref().and_then(|s| s.error.as_ref())
                            {
                                ui.add_space(6.0);
                                ui.label(RichText::new(format!("错误: {message}")).color(RED));
                            }
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                let (start_fill, start_text) = if active {
                                    (
                                        Color32::from_rgb(31, 41, 55),
                                        Color32::from_rgb(100, 116, 139),
                                    )
                                } else {
                                    (
                                        Color32::from_rgb(74, 222, 128),
                                        Color32::from_rgb(6, 30, 18),
                                    )
                                };
                                let start_button = egui::Button::new(
                                    RichText::new("开始传输").strong().color(start_text),
                                )
                                .fill(start_fill)
                                .min_size(egui::vec2(132.0, 38.0));
                                if ui.add_enabled(!active, start_button).clicked() {
                                    start_clicked = true;
                                }
                                let (stop_fill, stop_text) = if active {
                                    (Color32::from_rgb(127, 29, 29), TEXT)
                                } else {
                                    (
                                        Color32::from_rgb(31, 41, 55),
                                        Color32::from_rgb(100, 116, 139),
                                    )
                                };
                                let stop_button =
                                    egui::Button::new(RichText::new("停止传输").color(stop_text))
                                        .fill(stop_fill)
                                        .min_size(egui::vec2(110.0, 38.0));
                                if ui.add_enabled(active, stop_button).clicked() {
                                    stop_clicked = true;
                                }
                                ui.label(
                                    RichText::new("延迟约为采集、打包、手机缓冲与输出缓冲之和")
                                        .size(12.0)
                                        .color(MUTED),
                                );
                            });
                        });

                        egui::Frame::new()
                            .fill(Color32::from_rgb(17, 24, 35))
                            .corner_radius(10.0)
                            .inner_margin(12.0)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new("运行日志").size(13.0).strong().color(MUTED),
                                );
                                ui.add_space(4.0);
                                egui::ScrollArea::vertical()
                                    .max_height(120.0)
                                    .stick_to_bottom(true)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        for line in &self.logs {
                                            ui.label(
                                                RichText::new(line)
                                                    .monospace()
                                                    .size(12.0)
                                                    .color(MUTED),
                                            );
                                        }
                                    });
                            });
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(format!(
                                "配置保存位置: {}",
                                config::config_path().display()
                            ))
                            .size(11.0)
                            .color(Color32::from_rgb(100, 116, 139)),
                        );

                        if let Some(serial) = picked_usb {
                            self.usb_serial = serial;
                            if let Some(device) = self
                                .usb_devices
                                .iter()
                                .find(|device| device.serial == self.usb_serial)
                            {
                                self.push_log(format!("已选择 {}", device.display_name));
                            }
                        }
                        if scan_usb_clicked {
                            self.start_usb_scan();
                        }
                        if let Some(device) = picked_device {
                            self.target_ip = device.ip.to_string();
                            self.target_port = device.port.to_string();
                            self.push_log(format!(
                                "已选择 {} {}",
                                device.name,
                                device.address_text()
                            ));
                        }
                        if scan_clicked {
                            self.start_discovery();
                        }
                        if start_clicked {
                            self.start_transfer();
                        }
                        if stop_clicked {
                            self.stop_transfer();
                        }
                    });
            });
    }
}

/// 直接读取系统字体文件，避免枚举系统字体时卡住首帧。
fn install_chinese_font(ctx: &egui::Context) {
    const CANDIDATES: [&str; 5] = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
        r"C:\Windows\Fonts\msjh.ttc",
    ];
    let Some(bytes) = CANDIDATES.iter().find_map(|path| std::fs::read(path).ok()) else {
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "chinese".to_owned(),
        std::sync::Arc::new(egui::FontData::from_owned(bytes)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .push("chinese".to_owned());
    }
    ctx.set_fonts(fonts);
}

fn card(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0, CARD_BORDER))
        .corner_radius(12.0)
        .inner_margin(16.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(13.0).strong().color(MUTED));
            ui.add_space(6.0);
            add_contents(ui);
        });
    ui.add_space(12.0);
}

fn stat_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.add_sized(
            [88.0, 18.0],
            egui::Label::new(RichText::new(label).color(MUTED)),
        );
        ui.label(RichText::new(value).color(TEXT));
    });
}

fn format_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}
