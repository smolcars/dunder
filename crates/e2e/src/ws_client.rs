use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const WS_ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Server frame received by [`TestWsClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerFrame {
    Text(String),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Option<u16>),
    Eof,
}

/// Minimal RFC 6455 client built directly on `tokio::net::TcpStream` for end-to-end tests.
/// Always masks outgoing frames and decodes unmasked server frames.
pub struct TestWsClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl TestWsClient {
    /// Connects to `addr`, performs the RFC 6455 upgrade handshake for `path`, validates
    /// `101 Switching Protocols` and `Sec-WebSocket-Accept`, and returns the live client.
    pub async fn connect(addr: SocketAddr, path: &str) -> Result<Self, BoxError> {
        let mut stream = TcpStream::connect(addr).await?;
        let key_bytes = dunder::random::random_bytes::<16>()?;
        let ws_key = encode_base64(&key_bytes);

        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        let mut buf = Vec::new();
        let header_end = loop {
            if let Some(pos) = find_crlf_crlf(&buf) {
                break pos + 4;
            }
            if buf.len() > 8192 {
                return Err("WebSocket handshake response headers exceeded 8 KiB".into());
            }
            let mut chunk = [0u8; 1024];
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Err("EOF during WebSocket handshake".into());
            }
            buf.extend_from_slice(&chunk[..n]);
        };

        let header_str = std::str::from_utf8(&buf[..header_end])?;
        let mut lines = header_str.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        if !status_line.starts_with("HTTP/1.1 101 ") {
            return Err(format!("expected 101 Switching Protocols, got {status_line:?}").into());
        }

        let expected_accept = {
            let mut input = Vec::with_capacity(ws_key.len() + WS_ACCEPT_GUID.len());
            input.extend_from_slice(ws_key.as_bytes());
            input.extend_from_slice(WS_ACCEPT_GUID.as_bytes());
            encode_base64(&openssl::sha::sha1(&input))
        };

        let mut got_accept = None;
        for line in lines {
            if let Some((name, value)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("sec-websocket-accept")
            {
                got_accept = Some(value.trim().to_string());
            }
        }
        if got_accept.as_deref() != Some(expected_accept.as_str()) {
            return Err(format!(
                "Sec-WebSocket-Accept mismatch: expected {expected_accept:?}, got {got_accept:?}"
            )
            .into());
        }

        let leftover = buf.split_off(header_end);
        Ok(Self {
            stream,
            buf: leftover,
        })
    }

    /// Sends a masked RFC 6455 text frame (`FIN=1`, opcode `0x1`).
    pub async fn send_text(&mut self, text: &str) -> Result<(), BoxError> {
        self.send_masked_frame(0x81, text.as_bytes()).await
    }

    /// Sends a masked RFC 6455 close frame (`FIN=1`, opcode `0x8`).
    pub async fn send_close(&mut self, code: u16) -> Result<(), BoxError> {
        self.send_masked_frame(0x88, &code.to_be_bytes()).await
    }

    async fn send_masked_frame(&mut self, first_byte: u8, payload: &[u8]) -> Result<(), BoxError> {
        let mask = dunder::random::random_bytes::<4>()?;
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(first_byte);
        if payload.len() <= 125 {
            frame.push(0x80 | (payload.len() as u8));
        } else if payload.len() <= usize::from(u16::MAX) {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.stream.write_all(&frame).await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// Reads the next server frame within `timeout`.
    pub async fn recv_frame(&mut self, timeout: Duration) -> Result<ServerFrame, BoxError> {
        match tokio::time::timeout(timeout, self.recv_frame_inner()).await {
            Ok(res) => res,
            Err(_) => Err(format!("timed out after {timeout:?} waiting for WS frame").into()),
        }
    }

    /// Reads the next JSON text frame within `timeout`, automatically answering server pings.
    pub async fn recv_json(&mut self, timeout: Duration) -> Result<serde_json::Value, BoxError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err("timed out waiting for JSON WS message".into());
            }
            match self.recv_frame(remaining).await? {
                ServerFrame::Text(text) => return Ok(serde_json::from_str(&text)?),
                ServerFrame::Ping(payload) => {
                    self.send_masked_frame(0x8a, &payload).await?;
                }
                ServerFrame::Pong(_) => {}
                other => return Err(format!("expected WS text frame, got {other:?}").into()),
            }
        }
    }

    /// Waits for the server to close the connection (a Close frame or clean EOF).
    pub async fn expect_closed(&mut self, timeout: Duration) -> Result<Option<u16>, BoxError> {
        match self.recv_frame(timeout).await? {
            ServerFrame::Close(code) => Ok(code),
            ServerFrame::Eof => Ok(None),
            other => Err(format!("expected WebSocket close or EOF, got {other:?}").into()),
        }
    }

    async fn recv_frame_inner(&mut self) -> Result<ServerFrame, BoxError> {
        if !self.fill_at_least(2).await? {
            return Ok(ServerFrame::Eof);
        }
        let b0 = self.buf[0];
        let b1 = self.buf[1];
        if (b1 & 0x80) != 0 {
            return Err("server sent a masked frame".into());
        }
        let opcode = b0 & 0x0f;
        let len7 = b1 & 0x7f;
        let (header_len, payload_len) = match len7 {
            0..=125 => (2usize, usize::from(len7)),
            126 => {
                if !self.fill_at_least(4).await? {
                    return Ok(ServerFrame::Eof);
                }
                let n = u16::from_be_bytes([self.buf[2], self.buf[3]]);
                (4usize, usize::from(n))
            }
            127 => {
                if !self.fill_at_least(10).await? {
                    return Ok(ServerFrame::Eof);
                }
                let n = u64::from_be_bytes([
                    self.buf[2],
                    self.buf[3],
                    self.buf[4],
                    self.buf[5],
                    self.buf[6],
                    self.buf[7],
                    self.buf[8],
                    self.buf[9],
                ]);
                let n_usize = usize::try_from(n)?;
                (10usize, n_usize)
            }
            _ => return Err("invalid length byte".into()),
        };

        let total = header_len + payload_len;
        if !self.fill_at_least(total).await? {
            return Ok(ServerFrame::Eof);
        }
        let payload = self.buf[header_len..total].to_vec();
        self.buf.drain(..total);

        match opcode {
            0x1 => Ok(ServerFrame::Text(String::from_utf8(payload)?)),
            0x9 => Ok(ServerFrame::Ping(payload)),
            0xA => Ok(ServerFrame::Pong(payload)),
            0x8 => {
                let code = if payload.len() >= 2 {
                    Some(u16::from_be_bytes([payload[0], payload[1]]))
                } else {
                    None
                };
                Ok(ServerFrame::Close(code))
            }
            other => Err(format!("unexpected server opcode 0x{other:x}").into()),
        }
    }

    async fn fill_at_least(&mut self, needed: usize) -> Result<bool, BoxError> {
        let mut chunk = [0u8; 4096];
        while self.buf.len() < needed {
            let n = self.stream.read(&mut chunk).await?;
            if n == 0 {
                return Ok(false);
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
        Ok(true)
    }
}

fn find_crlf_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, remainder) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(BASE64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(BASE64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(BASE64_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        out.push(BASE64_ALPHABET[(n & 0x3f) as usize] as char);
    }
    match remainder {
        [] => {}
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(BASE64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(BASE64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(BASE64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(BASE64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push(BASE64_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}
