//! AckAudio 传输协议。
//!
//! 音频固定为 48 kHz 双声道 S16LE。每个 UDP 包携带 5 ms 音频，
//! 无编码延迟。时间戳以采样帧计数，接收端用它识别采集暂停。

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const BYTES_PER_SAMPLE: usize = 2;
pub const PACKET_MS: u32 = 5;
pub const FRAMES_PER_PACKET: usize = (SAMPLE_RATE / 1000 * PACKET_MS) as usize;
pub const SAMPLES_PER_PACKET: usize = FRAMES_PER_PACKET * CHANNELS;
pub const PAYLOAD_BYTES: usize = SAMPLES_PER_PACKET * BYTES_PER_SAMPLE;
pub const SAMPLE_BYTES_PER_FRAME: usize = CHANNELS * BYTES_PER_SAMPLE;

pub const AUDIO_PORT: u16 = 47_800;
pub const DISCOVERY_PORT: u16 = 47_801;

pub const PROTOCOL_VERSION: u8 = 1;

pub const AUDIO_MAGIC: [u8; 4] = *b"ACKA";
pub const DISCOVERY_MAGIC: [u8; 4] = *b"ACKD";

pub const AUDIO_HEADER_LEN: usize = 28;
pub const AUDIO_PACKET_LEN: usize = AUDIO_HEADER_LEN + PAYLOAD_BYTES;
pub const MAX_AUDIO_PAYLOAD_BYTES: usize = PAYLOAD_BYTES;

pub const DISCOVERY_HEADER_LEN: usize = 12;
pub const MAX_DEVICE_NAME_BYTES: usize = 48;
pub const DISCOVERY_PACKET_MAX_LEN: usize = DISCOVERY_HEADER_LEN + MAX_DEVICE_NAME_BYTES;

const KIND_AUDIO: u8 = 1;
const KIND_DISCOVERY_REQUEST: u8 = 1;
const KIND_DISCOVERY_RESPONSE: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolError {
    TooShort,
    BadMagic,
    BadVersion,
    BadKind,
    BadHeaderLength,
    BadPayloadLength,
    InvalidUtf8,
    NameTooLong,
    BufferTooSmall,
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::TooShort => "数据包过短",
            Self::BadMagic => "魔数不匹配",
            Self::BadVersion => "协议版本不匹配",
            Self::BadKind => "未知包类型",
            Self::BadHeaderLength => "包头长度错误",
            Self::BadPayloadLength => "负载长度错误",
            Self::InvalidUtf8 => "设备名不是合法 UTF-8",
            Self::NameTooLong => "设备名过长",
            Self::BufferTooSmall => "缓冲区不足",
        };
        f.write_str(text)
    }
}

impl std::error::Error for ProtocolError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    pub stream_id: u32,
    pub sequence: u32,
    pub timestamp_frames: u32,
    pub frames: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacket<'a> {
    pub header: AudioHeader,
    payload: &'a [u8],
}

impl AudioPacket<'_> {
    /// 把 S16LE 负载解码到 `out`，返回写入的采样数。
    pub fn decode_pcm(&self, out: &mut [i16]) -> Result<usize, ProtocolError> {
        let samples = usize::from(self.header.frames) * CHANNELS;
        if out.len() < samples {
            return Err(ProtocolError::BufferTooSmall);
        }
        for (dst, chunk) in out[..samples]
            .iter_mut()
            .zip(self.payload.as_chunks::<2>().0)
        {
            *dst = i16::from_le_bytes(*chunk);
        }
        Ok(samples)
    }
}

/// 写入音频包，返回包总长度。
pub fn encode_audio_packet(
    buf: &mut [u8],
    stream_id: u32,
    sequence: u32,
    timestamp_frames: u32,
    pcm: &[i16],
) -> Result<usize, ProtocolError> {
    if pcm.len() > SAMPLES_PER_PACKET || !pcm.len().is_multiple_of(CHANNELS) {
        return Err(ProtocolError::BadPayloadLength);
    }
    let payload_bytes = pcm.len() * BYTES_PER_SAMPLE;
    let total = AUDIO_HEADER_LEN + payload_bytes;
    if buf.len() < total {
        return Err(ProtocolError::BufferTooSmall);
    }
    let frames = (pcm.len() / CHANNELS) as u16;

    buf[0..4].copy_from_slice(&AUDIO_MAGIC);
    buf[4] = PROTOCOL_VERSION;
    buf[5] = KIND_AUDIO;
    buf[6] = 0;
    buf[7] = AUDIO_HEADER_LEN as u8;
    buf[8..12].copy_from_slice(&stream_id.to_le_bytes());
    buf[12..16].copy_from_slice(&sequence.to_le_bytes());
    buf[16..20].copy_from_slice(&timestamp_frames.to_le_bytes());
    buf[20..22].copy_from_slice(&frames.to_le_bytes());
    buf[22..24].copy_from_slice(&(payload_bytes as u16).to_le_bytes());
    buf[24..28].fill(0);

    for (dst, sample) in buf[AUDIO_HEADER_LEN..total]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(pcm)
    {
        *dst = sample.to_le_bytes();
    }
    Ok(total)
}

pub fn parse_audio_packet(data: &[u8]) -> Result<AudioPacket<'_>, ProtocolError> {
    if data.len() < AUDIO_HEADER_LEN {
        return Err(ProtocolError::TooShort);
    }
    if data[0..4] != AUDIO_MAGIC {
        return Err(ProtocolError::BadMagic);
    }
    if data[4] != PROTOCOL_VERSION {
        return Err(ProtocolError::BadVersion);
    }
    if data[5] != KIND_AUDIO {
        return Err(ProtocolError::BadKind);
    }
    if usize::from(data[7]) != AUDIO_HEADER_LEN {
        return Err(ProtocolError::BadHeaderLength);
    }
    let frames = u16::from_le_bytes([data[20], data[21]]);
    let payload_len = usize::from(u16::from_le_bytes([data[22], data[23]]));
    if frames == 0
        || usize::from(frames) > FRAMES_PER_PACKET
        || payload_len != usize::from(frames) * SAMPLE_BYTES_PER_FRAME
        || data.len() != AUDIO_HEADER_LEN + payload_len
    {
        return Err(ProtocolError::BadPayloadLength);
    }
    Ok(AudioPacket {
        header: AudioHeader {
            stream_id: u32::from_le_bytes([data[8], data[9], data[10], data[11]]),
            sequence: u32::from_le_bytes([data[12], data[13], data[14], data[15]]),
            timestamp_frames: u32::from_le_bytes([data[16], data[17], data[18], data[19]]),
            frames,
        },
        payload: &data[AUDIO_HEADER_LEN..],
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryPacket<'a> {
    Request,
    Response { data_port: u16, name: &'a str },
}

pub fn encode_discovery_request(buf: &mut [u8]) -> Result<usize, ProtocolError> {
    if buf.len() < DISCOVERY_HEADER_LEN {
        return Err(ProtocolError::BufferTooSmall);
    }
    buf[0..4].copy_from_slice(&DISCOVERY_MAGIC);
    buf[4] = PROTOCOL_VERSION;
    buf[5] = KIND_DISCOVERY_REQUEST;
    buf[6..8].copy_from_slice(&AUDIO_PORT.to_le_bytes());
    buf[8] = 0;
    buf[9..12].fill(0);
    Ok(DISCOVERY_HEADER_LEN)
}

pub fn encode_discovery_response(
    buf: &mut [u8],
    data_port: u16,
    name: &str,
) -> Result<usize, ProtocolError> {
    let clean = sanitize_name(name);
    let name_bytes = clean.as_bytes();
    if name_bytes.len() > MAX_DEVICE_NAME_BYTES {
        return Err(ProtocolError::NameTooLong);
    }
    let total = DISCOVERY_HEADER_LEN + name_bytes.len();
    if buf.len() < total {
        return Err(ProtocolError::BufferTooSmall);
    }
    buf[0..4].copy_from_slice(&DISCOVERY_MAGIC);
    buf[4] = PROTOCOL_VERSION;
    buf[5] = KIND_DISCOVERY_RESPONSE;
    buf[6..8].copy_from_slice(&data_port.to_le_bytes());
    buf[8] = name_bytes.len() as u8;
    buf[9..12].fill(0);
    buf[DISCOVERY_HEADER_LEN..total].copy_from_slice(name_bytes);
    Ok(total)
}

pub fn parse_discovery_packet(data: &[u8]) -> Result<DiscoveryPacket<'_>, ProtocolError> {
    if data.len() < DISCOVERY_HEADER_LEN {
        return Err(ProtocolError::TooShort);
    }
    if data[0..4] != DISCOVERY_MAGIC {
        return Err(ProtocolError::BadMagic);
    }
    if data[4] != PROTOCOL_VERSION {
        return Err(ProtocolError::BadVersion);
    }
    match data[5] {
        KIND_DISCOVERY_REQUEST => Ok(DiscoveryPacket::Request),
        KIND_DISCOVERY_RESPONSE => {
            let name_len = usize::from(data[8]);
            if name_len > MAX_DEVICE_NAME_BYTES {
                return Err(ProtocolError::NameTooLong);
            }
            let end = DISCOVERY_HEADER_LEN + name_len;
            if data.len() < end {
                return Err(ProtocolError::TooShort);
            }
            let name = std::str::from_utf8(&data[DISCOVERY_HEADER_LEN..end])
                .map_err(|_| ProtocolError::InvalidUtf8)?;
            let data_port = u16::from_le_bytes([data[6], data[7]]);
            Ok(DiscoveryPacket::Response { data_port, name })
        }
        _ => Err(ProtocolError::BadKind),
    }
}

/// 截断到字节上限，保留合法 UTF-8，并去掉控制字符。
pub fn sanitize_name(name: &str) -> String {
    let filtered: String = name.chars().filter(|c| !c.is_control()).collect();
    if filtered.len() <= MAX_DEVICE_NAME_BYTES {
        return filtered;
    }
    let mut end = MAX_DEVICE_NAME_BYTES;
    while !filtered.is_char_boundary(end) {
        end -= 1;
    }
    filtered[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_packet_round_trip() {
        let pcm: Vec<i16> = (0..SAMPLES_PER_PACKET)
            .map(|i| (i as i16).wrapping_mul(37))
            .collect();
        let mut buf = vec![0u8; AUDIO_PACKET_LEN];
        let len = encode_audio_packet(&mut buf, 0x1234_5678, 42, 96_000, &pcm).unwrap();
        assert_eq!(len, AUDIO_PACKET_LEN);

        let packet = parse_audio_packet(&buf[..len]).unwrap();
        assert_eq!(packet.header.stream_id, 0x1234_5678);
        assert_eq!(packet.header.sequence, 42);
        assert_eq!(packet.header.timestamp_frames, 96_000);
        assert_eq!(usize::from(packet.header.frames), FRAMES_PER_PACKET);

        let mut decoded = vec![0i16; SAMPLES_PER_PACKET];
        assert_eq!(packet.decode_pcm(&mut decoded).unwrap(), SAMPLES_PER_PACKET);
        assert_eq!(decoded, pcm);
    }

    #[test]
    fn audio_packet_rejects_bad_lengths() {
        let pcm = vec![0i16; SAMPLES_PER_PACKET];
        let mut buf = vec![0u8; AUDIO_PACKET_LEN];
        let len = encode_audio_packet(&mut buf, 1, 1, 0, &pcm).unwrap();
        assert_eq!(
            parse_audio_packet(&buf[..len - 2]),
            Err(ProtocolError::BadPayloadLength)
        );
        assert_eq!(parse_audio_packet(&buf[..10]), Err(ProtocolError::TooShort));
        let mut wrong_magic = buf.clone();
        wrong_magic[0] = b'X';
        assert_eq!(
            parse_audio_packet(&wrong_magic),
            Err(ProtocolError::BadMagic)
        );
        assert_eq!(
            encode_audio_packet(&mut [0u8; 8], 1, 1, 0, &pcm),
            Err(ProtocolError::BufferTooSmall)
        );
    }

    #[test]
    fn discovery_round_trip() {
        let mut req = [0u8; DISCOVERY_HEADER_LEN];
        let len = encode_discovery_request(&mut req).unwrap();
        assert_eq!(
            parse_discovery_packet(&req[..len]),
            Ok(DiscoveryPacket::Request)
        );

        let mut buf = [0u8; DISCOVERY_PACKET_MAX_LEN];
        let len = encode_discovery_response(&mut buf, 47_800, "Pixel 9").unwrap();
        assert_eq!(
            parse_discovery_packet(&buf[..len]),
            Ok(DiscoveryPacket::Response {
                data_port: 47_800,
                name: "Pixel 9"
            })
        );
    }

    #[test]
    fn discovery_name_is_truncated_on_utf8_boundary() {
        let long = "安卓设备".repeat(10);
        let clean = sanitize_name(&long);
        assert!(clean.len() <= MAX_DEVICE_NAME_BYTES);
        assert!(clean.is_char_boundary(clean.len()));
        assert!(
            clean
                .chars()
                .all(|c| c == '安' || c == '卓' || c == '设' || c == '备')
        );
    }
}
