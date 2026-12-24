//! ADB 调用与 USB 端口转发。
//!
//! USB 模式通过 `adb forward` 把手机 47800 端口映射到电脑本地端口，
//! 音频数据仍然使用同一套 ACK 音频包，只是承载在 TCP 上。

use std::env;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use ackaudio_proto::AUDIO_PORT;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbDevice {
    pub serial: String,
    pub display_name: String,
    pub usable: bool,
}

/// 查找 adb 可执行文件。优先环境变量和常见安装路径，最后扫描 PATH。
#[must_use]
pub fn find_adb() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for key in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(root) = env::var_os(key) {
            candidates.push(
                PathBuf::from(root)
                    .join("platform-tools")
                    .join(adb_filename()),
            );
        }
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local)
                .join("Android")
                .join("Sdk")
                .join("platform-tools")
                .join(adb_filename()),
        );
    }
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            candidates.push(dir.join(adb_filename()));
        }
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn adb_filename() -> &'static str {
    if cfg!(windows) { "adb.exe" } else { "adb" }
}

fn adb_command(adb_path: &Path) -> Command {
    let mut command = Command::new(adb_path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

pub(crate) fn run_adb(adb_path: &Path, args: &[&str]) -> Result<Output, String> {
    adb_command(adb_path)
        .args(args)
        .output()
        .map_err(|e| format!("无法运行 adb {}: {e}", adb_path.display()))
}

/// 列出已连接 USB 设备。解析逻辑独立，便于单元测试。
pub fn list_devices(adb_path: &Path) -> Result<Vec<AdbDevice>, String> {
    let output = run_adb(adb_path, &["devices", "-l"])?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            "adb devices 执行失败".to_owned()
        } else {
            format!("adb devices 执行失败: {stderr}")
        });
    }
    Ok(parse_devices(&String::from_utf8_lossy(&output.stdout)))
}

#[must_use]
pub fn parse_devices(output: &str) -> Vec<AdbDevice> {
    let mut devices = Vec::new();
    let mut in_list = false;
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if !in_list {
            if line.starts_with("List of devices attached") {
                in_list = true;
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(serial) = fields.next() else {
            continue;
        };
        let Some(state) = fields.next() else {
            continue;
        };
        let model = fields
            .find_map(|field| field.strip_prefix("model:"))
            .map(|value| value.replace('_', " "))
            .unwrap_or_else(|| "Android 设备".to_owned());
        let usable = state == "device";
        let suffix = match state {
            "device" => String::new(),
            "unauthorized" => "  未授权".to_owned(),
            "offline" => "  离线".to_owned(),
            other => format!("  {other}"),
        };
        devices.push(AdbDevice {
            serial: serial.to_owned(),
            display_name: format!("{model}  {serial}{suffix}"),
            usable,
        });
    }
    devices
}

/// 执行 `adb forward tcp:0 tcp:47800` 并把转发信息绑定到生命周期。
pub struct AdbForward {
    adb_path: PathBuf,
    serial: String,
    local_port: u16,
}

impl AdbForward {
    pub fn create(adb_path: &Path, serial: &str) -> Result<Self, String> {
        let target = format!("tcp:{AUDIO_PORT}");
        let output = run_adb(adb_path, &["-s", serial, "forward", "tcp:0", &target])?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(if stderr.is_empty() {
                "adb forward 失败，检查 USB 连接和调试授权".to_owned()
            } else {
                format!("adb forward 失败: {stderr}")
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let local_port = stdout
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .ok_or_else(|| "无法解析 adb 分配的本地端口".to_owned())?;
        Ok(Self {
            adb_path: adb_path.to_path_buf(),
            serial: serial.to_owned(),
            local_port,
        })
    }

    /// 连接 adb 本地转发端口。手机端未监听时这里会立即失败。
    pub fn connect(&self) -> Result<TcpStream, String> {
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], self.local_port));
        let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
            .map_err(|e| format!("USB 连接失败: {e}。确认手机端已启动接收并开启 USB 调试。"))?;
        stream
            .set_nodelay(true)
            .map_err(|e| format!("设置 TCP_NODELAY 失败: {e}"))?;
        stream
            .set_write_timeout(Some(Duration::from_millis(300)))
            .map_err(|e| format!("设置写入超时失败: {e}"))?;
        Ok(stream)
    }
}

impl Drop for AdbForward {
    fn drop(&mut self) {
        let port = format!("tcp:{}", self.local_port);
        let _ = run_adb(
            &self.adb_path,
            &["-s", &self.serial, "forward", "--remove", &port],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_authorized_and_unauthorized_devices() {
        let output = "\
* daemon started successfully
List of devices attached
R58M123ABC\tdevice product:beyond1 model:SM_G973N device:beyond1 transport_id:1
emulator-5554\tdevice product:sdk_gphone64 model:sdk_gphone64_x86_64 device:emu64xa transport_id:2
ZX1G22\tunauthorized usb:1-3 transport_id:3
";
        let devices = parse_devices(output);
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].serial, "R58M123ABC");
        assert_eq!(devices[0].display_name, "SM G973N  R58M123ABC");
        assert!(devices[0].usable);
        assert!(devices[1].usable);
        assert_eq!(devices[2].serial, "ZX1G22");
        assert_eq!(devices[2].display_name, "Android 设备  ZX1G22  未授权");
        assert!(!devices[2].usable);
    }

    #[test]
    fn ignores_empty_device_list() {
        assert!(parse_devices("List of devices attached\n\n").is_empty());
        assert!(parse_devices("").is_empty());
    }
    #[test]
    fn parses_device_without_model_and_unknown_state() {
        let output = "List of devices attached
abc123	device
def456	recovery
";
        let devices = parse_devices(output);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].display_name, "Android 设备  abc123");
        assert!(devices[0].usable);
        assert_eq!(devices[1].display_name, "Android 设备  def456  recovery");
        assert!(!devices[1].usable);
    }
}
