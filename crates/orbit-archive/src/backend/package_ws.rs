//! A minimal WebSocket client for ShadowMountPlus's package stream server.
//!
//! ShadowMountPlus 1.8 (docs/api.md "packages/stream") serves one source
//! connection per installation on `ws://127.0.0.1:<stream_port>/<token>/ws`.
//! The server sends small unmasked text frames:
//!   {"op":"ready","window":2,"max_window":4}
//!   {"op":"range","id":1,"offset":0,"size":1048576}
//!   {"op":"ack","id":1}
//! The client answers each range with one masked binary frame: the range ID as
//! a little-endian u64 followed by exactly the requested bytes. Sending the
//! exact text `{"op":"window","size":4}` raises the outstanding ranges from two
//! to four. The server closes the connection when the installation ends.

use std::ffi::c_char;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn random_hex(out: *mut c_char, bytes: usize);
}

pub(super) const WINDOW_REQUEST: &[u8] = br#"{"op":"window","size":4}"#;
const HANDSHAKE_LIMIT: usize = 4096;
const HANDSHAKE_TIME: Duration = Duration::from_secs(5);
const SEND_TIME: Duration = Duration::from_secs(60);
/// Server messages are at most a few hundred bytes; anything larger is a fault.
const SERVER_FRAME_LIMIT: u64 = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Message {
    Ready { max_window: i64 },
    Range { id: u64, offset: i64, size: i64 },
    Ack,
    Closed,
    Other,
}

fn random<const N: usize>() -> [u8; N] {
    let mut hex = vec![0 as c_char; N * 2 + 1];
    unsafe { random_hex(hex.as_mut_ptr(), N) };
    let mut out = [0; N];
    for (index, byte) in out.iter_mut().enumerate() {
        let pair = [hex[index * 2] as u8, hex[index * 2 + 1] as u8];
        *byte = std::str::from_utf8(&pair)
            .ok()
            .and_then(|pair| u8::from_str_radix(pair, 16).ok())
            .unwrap_or(index as u8);
    }
    out
}

pub(super) fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let value = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (position, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if position <= chunk.len() {
                TABLE[(value >> shift) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    out
}

pub(super) fn handshake(port: u16, token: &str, key: &str) -> String {
    format!(
        "GET /{token}/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
}

/// One masked client frame carrying `parts` back to back.
pub(super) fn encode(opcode: u8, parts: &[&[u8]], mask: [u8; 4], out: &mut Vec<u8>) {
    let length: usize = parts.iter().map(|part| part.len()).sum();
    out.clear();
    out.reserve(length + 14);
    out.push(0x80 | opcode);
    if length < 126 {
        out.push(0x80 | length as u8);
    } else if length <= 0xffff {
        out.push(0x80 | 126);
        out.extend_from_slice(&(length as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(length as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    let mut index = 0;
    for part in parts {
        out.extend(part.iter().map(|byte| {
            let masked = byte ^ mask[index & 3];
            index += 1;
            masked
        }));
    }
}

/// One complete server frame at the start of `input`: `(opcode, payload range,
/// bytes consumed)`, `Ok(None)` when more bytes are needed.
pub(super) fn decode(input: &[u8]) -> Result<Option<(u8, std::ops::Range<usize>, usize)>, ()> {
    if input.len() < 2 {
        return Ok(None);
    }
    if input[0] & 0x70 != 0 || input[0] & 0x80 == 0 {
        // Reserved bits, or a fragmented message the server never sends.
        return Err(());
    }
    let opcode = input[0] & 0x0f;
    let masked = input[1] & 0x80 != 0;
    let (length, mut header) = match input[1] & 0x7f {
        126 if input.len() >= 4 => (u64::from(u16::from_be_bytes([input[2], input[3]])), 4),
        127 if input.len() >= 10 => {
            let mut bytes = [0; 8];
            bytes.copy_from_slice(&input[2..10]);
            (u64::from_be_bytes(bytes), 10)
        }
        126 | 127 => return Ok(None),
        short => (u64::from(short), 2),
    };
    if length > SERVER_FRAME_LIMIT {
        return Err(());
    }
    if masked {
        header += 4;
    }
    let end = header + length as usize;
    if input.len() < end {
        return Ok(None);
    }
    Ok(Some((opcode, header..end, end)))
}

fn number(text: &[u8], key: &str) -> Option<i64> {
    let pattern = format!("\"{key}\":");
    let start = text
        .windows(pattern.len())
        .position(|window| window == pattern.as_bytes())?
        + pattern.len();
    let digits: Vec<u8> = text[start..]
        .iter()
        .copied()
        .skip_while(|byte| *byte == b' ')
        .take_while(u8::is_ascii_digit)
        .collect();
    std::str::from_utf8(&digits).ok()?.parse().ok()
}

pub(super) fn parse(text: &[u8]) -> Message {
    let op = |name: &str| {
        let pattern = format!("\"op\":\"{name}\"");
        text.windows(pattern.len())
            .any(|window| window == pattern.as_bytes())
    };
    if op("range") {
        match (
            number(text, "id"),
            number(text, "offset"),
            number(text, "size"),
        ) {
            (Some(id), Some(offset), Some(size)) if id > 0 => Message::Range {
                id: id as u64,
                offset,
                size,
            },
            _ => Message::Other,
        }
    } else if op("ack") {
        Message::Ack
    } else if op("ready") {
        Message::Ready {
            max_window: number(text, "max_window").unwrap_or(2),
        }
    } else {
        Message::Other
    }
}

pub(super) struct Socket {
    stream: TcpStream,
    input: Vec<u8>,
    frame: Vec<u8>,
}

impl Socket {
    pub(super) fn connect(port: u16, token: &str) -> Option<Self> {
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let mut stream = TcpStream::connect_timeout(&address.into(), HANDSHAKE_TIME).ok()?;
        stream.set_nodelay(true).ok()?;
        stream.set_write_timeout(Some(SEND_TIME)).ok()?;
        stream.set_read_timeout(Some(HANDSHAKE_TIME)).ok()?;
        let key = base64(&random::<16>());
        stream
            .write_all(handshake(port, token, &key).as_bytes())
            .ok()?;
        let started = Instant::now();
        let mut input = Vec::new();
        let header = loop {
            if let Some(end) = input.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
            if input.len() > HANDSHAKE_LIMIT || started.elapsed() > HANDSHAKE_TIME {
                return None;
            }
            let mut buffer = [0; 1024];
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return None,
                Ok(count) => input.extend_from_slice(&buffer[..count]),
            }
        };
        if !input.starts_with(b"HTTP/1.1 101") {
            return None;
        }
        input.drain(..header);
        // Reads below only follow a readiness poll.
        stream.set_read_timeout(None).ok()?;
        Some(Self {
            stream,
            input,
            frame: Vec::new(),
        })
    }

    /// Wait up to `timeout` for bytes from the server, then read what is there.
    /// Returns false once the server has closed the connection.
    pub(super) fn receive(&mut self, timeout: Duration) -> io::Result<bool> {
        let mut ready = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let waited = unsafe { libc::poll(&mut ready, 1, timeout.as_millis() as libc::c_int) };
        if waited < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(true)
            } else {
                Err(error)
            };
        }
        if waited == 0 {
            return Ok(true);
        }
        if ready.revents & libc::POLLIN == 0 {
            return Ok(ready.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) == 0);
        }
        let mut buffer = [0; 4096];
        match self.stream.read(&mut buffer) {
            Ok(0) => Ok(false),
            Ok(count) => {
                self.input.extend_from_slice(&buffer[..count]);
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(true),
            Err(error) => Err(error),
        }
    }

    /// The next complete server message, if one has arrived.
    pub(super) fn next(&mut self) -> Result<Option<Message>, ()> {
        let Some((opcode, payload, consumed)) = decode(&self.input)? else {
            return Ok(None);
        };
        let message = match opcode {
            1 => parse(&self.input[payload]),
            8 => Message::Closed,
            9 => {
                let body = self.input[payload].to_vec();
                if self.send(10, &[&body]).is_err() {
                    return Err(());
                }
                Message::Other
            }
            0 | 2 => return Err(()),
            _ => Message::Other,
        };
        self.input.drain(..consumed);
        Ok(Some(message))
    }

    fn send(&mut self, opcode: u8, parts: &[&[u8]]) -> io::Result<()> {
        encode(opcode, parts, random::<4>(), &mut self.frame);
        self.stream.write_all(&self.frame)
    }

    pub(super) fn send_text(&mut self, text: &[u8]) -> io::Result<()> {
        self.send(1, &[text])
    }

    pub(super) fn send_range(&mut self, id: u64, data: &[u8]) -> io::Result<()> {
        self.send(2, &[&id.to_le_bytes(), data])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaks_the_installer_websocket_protocol() {
        // encodes base64 like the rfc example
        {
            assert_eq!(base64(b"the sample nonce"), "dGhlIHNhbXBsZSBub25jZQ==");
            assert_eq!(base64(b"ab"), "YWI=");
            assert_eq!(base64(b""), "");
        }
        // builds the upgrade request
        {
            let request = handshake(4000, "abc", "KEY");
            assert!(request.starts_with("GET /abc/ws HTTP/1.1\r\n"));
            assert!(request.contains("Sec-WebSocket-Version: 13\r\n"));
            assert!(request.ends_with("\r\n\r\n"));
        }
        // masks a range reply with its little endian id
        {
            let mut frame = Vec::new();
            let mask = [1, 2, 3, 4];
            encode(2, &[&7u64.to_le_bytes(), &[9; 200]], mask, &mut frame);
            assert_eq!(frame[0], 0x82);
            assert_eq!(frame[1], 0x80 | 126);
            assert_eq!(u16::from_be_bytes([frame[2], frame[3]]), 208);
            assert_eq!(&frame[4..8], &mask);
            let payload: Vec<u8> = frame[8..]
                .iter()
                .enumerate()
                .map(|(i, b)| b ^ mask[i & 3])
                .collect();
            assert_eq!(&payload[..8], &7u64.to_le_bytes());
            assert!(payload[8..].iter().all(|byte| *byte == 9));

            encode(2, &[&[0; 70_000]], mask, &mut frame);
            assert_eq!(frame[1], 0x80 | 127);
            assert_eq!(u64::from_be_bytes(frame[2..10].try_into().unwrap()), 70_000);
        }
        // decodes server frames once complete
        {
            let text = br#"{"op":"range","id":3,"offset":1048576,"size":1048576}"#;
            let mut frame = vec![0x81, text.len() as u8];
            frame.extend_from_slice(text);
            assert_eq!(decode(&frame[..5]), Ok(None));
            let (opcode, payload, consumed) = decode(&frame).unwrap().unwrap();
            assert_eq!((opcode, consumed), (1, frame.len()));
            assert_eq!(
                parse(&frame[payload]),
                Message::Range {
                    id: 3,
                    offset: 1_048_576,
                    size: 1_048_576
                }
            );
            assert_eq!(decode(&[0x01, 0x00]), Err(()), "fragments are refused");
        }
        // parses ready and ack
        {
            assert_eq!(
                parse(br#"{"op":"ready","window":2,"max_window":4}"#),
                Message::Ready { max_window: 4 }
            );
            assert_eq!(
                parse(br#"{"op":"ready","window":2}"#),
                Message::Ready { max_window: 2 }
            );
            assert_eq!(parse(br#"{"op":"ack","id":9}"#), Message::Ack);
            assert_eq!(
                parse(br#"{"op":"range","id":0,"offset":0,"size":1}"#),
                Message::Other
            );
        }
    }
}
