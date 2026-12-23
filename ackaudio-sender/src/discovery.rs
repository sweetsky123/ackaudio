//! 局域网设备发现。发送广播请求并收集接收端应答。

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use ackaudio_proto::{
    DISCOVERY_HEADER_LEN, DISCOVERY_PORT, DiscoveryPacket, encode_discovery_request,
    parse_discovery_packet,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub name: String,
    pub ip: Ipv4Addr,
    pub port: u16,
}

impl DiscoveredDevice {
    pub fn address_text(&self) -> String {
        format!("{}:{}", self.ip, self.port)
    }
}

/// 在 `timeout` 内搜索接收端。收到第一台后仍继续收集直到超时。
pub fn discover_devices(timeout: Duration) -> Vec<DiscoveredDevice> {
    let socket = match UdpSocket::bind(("0.0.0.0", 0)) {
        Ok(socket) => socket,
        Err(_) => return Vec::new(),
    };
    if socket.set_broadcast(true).is_err() {
        return Vec::new();
    }
    let _ = socket.set_read_timeout(Some(Duration::from_millis(40)));

    let mut request = [0u8; DISCOVERY_HEADER_LEN];
    let Ok(request_len) = encode_discovery_request(&mut request) else {
        return Vec::new();
    };

    let targets = broadcast_targets();
    let deadline = Instant::now() + timeout;
    let mut next_broadcast = Instant::now();
    let mut buf = [0u8; 512];
    let mut devices: Vec<DiscoveredDevice> = Vec::new();
    let mut seen: HashSet<(Ipv4Addr, u16)> = HashSet::new();

    while Instant::now() < deadline {
        if Instant::now() >= next_broadcast {
            for target in &targets {
                let _ = socket.send_to(
                    &request[..request_len],
                    SocketAddr::from((*target, DISCOVERY_PORT)),
                );
            }
            next_broadcast = Instant::now() + Duration::from_millis(220);
        }
        match socket.recv_from(&mut buf) {
            Ok((len, source)) => {
                let SocketAddr::V4(source_v4) = source else {
                    continue;
                };
                let Ok(DiscoveryPacket::Response { data_port, name }) =
                    parse_discovery_packet(&buf[..len])
                else {
                    continue;
                };
                if data_port == 0 {
                    continue;
                }
                let ip = *source_v4.ip();
                if !seen.insert((ip, data_port)) {
                    continue;
                }
                let display_name = if name.trim().is_empty() {
                    "Android 设备".to_owned()
                } else {
                    name.trim().to_owned()
                };
                devices.push(DiscoveredDevice {
                    name: display_name,
                    ip,
                    port: data_port,
                });
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::ConnectionReset
                ) => {}
            Err(_) => break,
        }
    }
    devices
}

fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut targets = vec![Ipv4Addr::BROADCAST];
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for interface in interfaces {
            if interface.is_loopback() || !interface.is_oper_up() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = interface.addr {
                if v4.ip.is_link_local() {
                    continue;
                }
                if v4.broadcast.is_some() {
                    let directed = Ipv4Addr::from(u32::from(v4.ip) | !u32::from(v4.netmask));
                    if !targets.contains(&directed) {
                        targets.push(directed);
                    }
                }
            }
        }
    }
    targets
}
