use std::fmt;

/// Maximum total payload size of a complete WebSocket text message after reassembling all
/// fragments (16 KiB).
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

/// Maximum payload size of a WebSocket control frame (RFC 6455 section 5.5).
pub const MAX_CONTROL_PAYLOAD_BYTES: usize = 125;

/// RFC 6455 section 1.3 WebSocket handshake GUID concatenated with `Sec-WebSocket-Key`.
pub const WS_ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Standard RFC 6455 close status codes used by the server.
pub const CLOSE_NORMAL: u16 = 1000;
pub const CLOSE_GOING_AWAY: u16 = 1001;
pub const CLOSE_PROTOCOL_ERROR: u16 = 1002;
pub const CLOSE_UNSUPPORTED_DATA: u16 = 1003;
pub const CLOSE_INVALID_PAYLOAD: u16 = 1007;
pub const CLOSE_POLICY_VIOLATION: u16 = 1008;
pub const CLOSE_MESSAGE_TOO_BIG: u16 = 1009;

const OPCODE_CONTINUATION: u8 = 0x0;
const OPCODE_TEXT: u8 = 0x1;
const OPCODE_BINARY: u8 = 0x2;
const OPCODE_CLOSE: u8 = 0x8;
const OPCODE_PING: u8 = 0x9;
const OPCODE_PONG: u8 = 0xA;

/// Upper bound on fragments in a single message (enough for 1-byte fragments up to
/// [`MAX_MESSAGE_BYTES`], while refusing endless zero-length continuation floods).
const MAX_FRAGMENTS_PER_MESSAGE: usize = MAX_MESSAGE_BYTES + 1;

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Validates a client `Sec-WebSocket-Key` header value: canonical standard base64 of
/// exactly 16 bytes (22 alphabet characters followed by `==`, with the unused trailing
/// 4 bits of the 22nd character cleared).
pub fn is_valid_websocket_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.len() != 24 || bytes[22] != b'=' || bytes[23] != b'=' {
        return false;
    }
    let mut last_val = 0u8;
    for &b in &bytes[..22] {
        let Some(val) = decode_base64_char(b) else {
            return false;
        };
        last_val = val;
    }
    // 16 bytes = 128 bits; 22 base64 chars = 132 bits -> low 4 bits must be zero.
    (last_val & 0x0f) == 0
}

/// Encodes arbitrary bytes in standard RFC 4648 base64 with `=` padding.
pub fn encode_base64(input: &[u8]) -> String {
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

/// Encodes a 20-byte SHA-1 handshake digest as a `Sec-WebSocket-Accept` header value.
pub fn accept_key_from_sha1(digest: &[u8; 20]) -> String {
    encode_base64(digest)
}

fn decode_base64_char(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decoded payload of a client Close frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseFrame {
    pub code: Option<u16>,
    pub reason: String,
}

/// Complete WebSocket frame or reassembled text message yielded by [`FrameDecoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientFrame {
    Text(String),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(CloseFrame),
}

/// WebSocket protocol violation detected by [`FrameDecoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsError {
    UnmaskedClientFrame,
    ReservedBitsSet,
    BinaryFrameNotSupported,
    ReservedOpcode(u8),
    FragmentedControlFrame,
    ControlFrameTooLarge,
    UnexpectedContinuation,
    ExpectedContinuation,
    InvalidLengthEncoding,
    MessageTooLarge,
    InvalidUtf8,
    InvalidCloseFrame,
    TooManyFragments,
}

impl WsError {
    /// RFC 6455 close status code corresponding to this error.
    pub const fn close_code(self) -> u16 {
        match self {
            Self::BinaryFrameNotSupported => CLOSE_UNSUPPORTED_DATA,
            Self::MessageTooLarge => CLOSE_MESSAGE_TOO_BIG,
            Self::InvalidUtf8 => CLOSE_INVALID_PAYLOAD,
            Self::UnmaskedClientFrame
            | Self::ReservedBitsSet
            | Self::ReservedOpcode(_)
            | Self::FragmentedControlFrame
            | Self::ControlFrameTooLarge
            | Self::UnexpectedContinuation
            | Self::ExpectedContinuation
            | Self::InvalidLengthEncoding
            | Self::InvalidCloseFrame
            | Self::TooManyFragments => CLOSE_PROTOCOL_ERROR,
        }
    }
}

impl fmt::Display for WsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnmaskedClientFrame => write!(f, "client WebSocket frame was not masked"),
            Self::ReservedBitsSet => write!(f, "WebSocket RSV bits must be zero"),
            Self::BinaryFrameNotSupported => write!(f, "binary WebSocket frames are not supported"),
            Self::ReservedOpcode(op) => write!(f, "unsupported WebSocket opcode 0x{op:x}"),
            Self::FragmentedControlFrame => {
                write!(f, "WebSocket control frame must not be fragmented")
            }
            Self::ControlFrameTooLarge => {
                write!(f, "WebSocket control frame payload exceeds 125 bytes")
            }
            Self::UnexpectedContinuation => {
                write!(f, "unexpected WebSocket continuation frame")
            }
            Self::ExpectedContinuation => {
                write!(
                    f,
                    "expected continuation frame before starting a new message"
                )
            }
            Self::InvalidLengthEncoding => write!(f, "invalid WebSocket payload length encoding"),
            Self::MessageTooLarge => {
                write!(f, "WebSocket message exceeds {MAX_MESSAGE_BYTES} bytes")
            }
            Self::InvalidUtf8 => write!(f, "WebSocket text payload is not valid UTF-8"),
            Self::InvalidCloseFrame => write!(f, "malformed WebSocket close frame"),
            Self::TooManyFragments => write!(f, "WebSocket message has too many fragments"),
        }
    }
}

impl std::error::Error for WsError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Data,
    Close,
    Ping,
    Pong,
}

#[derive(Debug)]
enum DecodeState {
    Header {
        buf: [u8; 14],
        len: usize,
        /// Set once the first 2 bytes are parsed: `(kind, fin, ext_len_bytes, payload_len_if_short)`.
        parsed_head: Option<(FrameKind, bool, usize, Option<usize>)>,
        /// Set once the extended length bytes (if any) are validated.
        validated_len: Option<usize>,
    },
    Payload {
        kind: FrameKind,
        fin: bool,
        mask: [u8; 4],
        remaining: usize,
        mask_offset: usize,
    },
}

impl DecodeState {
    const fn new_header() -> Self {
        Self::Header {
            buf: [0u8; 14],
            len: 0,
            parsed_head: None,
            validated_len: None,
        }
    }
}

/// Incremental, I/O-free server-side RFC 6455 frame decoder.
///
/// Enforces every size and protocol rule from the frame header before buffering any payload,
/// holding at most [`MAX_MESSAGE_BYTES`] for an in-progress text message and at most
/// [`MAX_CONTROL_PAYLOAD_BYTES`] for an in-progress control frame.
pub struct FrameDecoder {
    state: DecodeState,
    in_fragmented_text: bool,
    fragment_count: usize,
    message_buf: Vec<u8>,
    control_buf: Vec<u8>,
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self {
            state: DecodeState::new_header(),
            in_fragmented_text: false,
            fragment_count: 0,
            message_buf: Vec::new(),
            control_buf: Vec::new(),
        }
    }

    /// Feeds bytes from `input` into the decoder.
    ///
    /// Returns `(consumed, Some(frame))` as soon as a complete text message or control frame
    /// is decoded (the caller should loop while `consumed < input.len()`), or
    /// `(input.len(), None)` when more bytes are needed.
    pub fn feed(&mut self, input: &[u8]) -> Result<(usize, Option<ClientFrame>), WsError> {
        let mut pos = 0;

        loop {
            match &mut self.state {
                DecodeState::Header {
                    buf,
                    len,
                    parsed_head,
                    validated_len,
                } => {
                    // Step 1: read first 2 bytes and validate flags, opcode, masking, fragmentation.
                    if parsed_head.is_none() {
                        if pos >= input.len() {
                            return Ok((pos, None));
                        }
                        let take = (2 - *len).min(input.len() - pos);
                        buf[*len..*len + take].copy_from_slice(&input[pos..pos + take]);
                        *len += take;
                        pos += take;
                        if *len < 2 {
                            return Ok((pos, None));
                        }

                        let b0 = buf[0];
                        let b1 = buf[1];
                        if (b0 & 0x70) != 0 {
                            return Err(WsError::ReservedBitsSet);
                        }
                        if (b1 & 0x80) == 0 {
                            return Err(WsError::UnmaskedClientFrame);
                        }
                        let fin = (b0 & 0x80) != 0;
                        let opcode = b0 & 0x0f;
                        let len7 = b1 & 0x7f;

                        let kind = match opcode {
                            OPCODE_CONTINUATION => {
                                if !self.in_fragmented_text {
                                    return Err(WsError::UnexpectedContinuation);
                                }
                                FrameKind::Data
                            }
                            OPCODE_TEXT => {
                                if self.in_fragmented_text {
                                    return Err(WsError::ExpectedContinuation);
                                }
                                FrameKind::Data
                            }
                            OPCODE_BINARY => return Err(WsError::BinaryFrameNotSupported),
                            OPCODE_CLOSE => FrameKind::Close,
                            OPCODE_PING => FrameKind::Ping,
                            OPCODE_PONG => FrameKind::Pong,
                            other => return Err(WsError::ReservedOpcode(other)),
                        };

                        let is_control = kind != FrameKind::Data;
                        if is_control {
                            if !fin {
                                return Err(WsError::FragmentedControlFrame);
                            }
                            if len7 > MAX_CONTROL_PAYLOAD_BYTES as u8 {
                                return Err(WsError::ControlFrameTooLarge);
                            }
                        }

                        let (ext_len_bytes, short_len) = match len7 {
                            0..=125 => (0usize, Some(usize::from(len7))),
                            126 => (2usize, None),
                            127 => (8usize, None),
                            _ => return Err(WsError::InvalidLengthEncoding),
                        };

                        if let Some(plen) = short_len {
                            if kind == FrameKind::Data
                                && self.message_buf.len().saturating_add(plen) > MAX_MESSAGE_BYTES
                            {
                                return Err(WsError::MessageTooLarge);
                            }
                            *validated_len = Some(plen);
                        }

                        *parsed_head = Some((kind, fin, ext_len_bytes, short_len));
                    }

                    let Some((kind, fin, ext_len_bytes, _)) = *parsed_head else {
                        return Err(WsError::InvalidLengthEncoding);
                    };

                    // Step 2: read and validate extended length bytes before reading mask or payload.
                    if validated_len.is_none() {
                        let len_end = 2 + ext_len_bytes;
                        if pos >= input.len() {
                            return Ok((pos, None));
                        }
                        let take = (len_end - *len).min(input.len() - pos);
                        buf[*len..*len + take].copy_from_slice(&input[pos..pos + take]);
                        *len += take;
                        pos += take;
                        if *len < len_end {
                            return Ok((pos, None));
                        }

                        let payload_len = if ext_len_bytes == 2 {
                            let len16 = u16::from_be_bytes([buf[2], buf[3]]);
                            if len16 < 126 {
                                return Err(WsError::InvalidLengthEncoding);
                            }
                            usize::from(len16)
                        } else {
                            let len64 = u64::from_be_bytes([
                                buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9],
                            ]);
                            if (len64 & (1u64 << 63)) != 0 || len64 < 65_536 {
                                return Err(WsError::InvalidLengthEncoding);
                            }
                            // Any minimal 64-bit length is >= 65,536, which exceeds MAX_MESSAGE_BYTES.
                            return Err(WsError::MessageTooLarge);
                        };

                        if kind == FrameKind::Data
                            && self.message_buf.len().saturating_add(payload_len)
                                > MAX_MESSAGE_BYTES
                        {
                            return Err(WsError::MessageTooLarge);
                        }
                        *validated_len = Some(payload_len);
                    }

                    let Some(payload_len) = *validated_len else {
                        return Err(WsError::InvalidLengthEncoding);
                    };

                    // Step 3: read 4-byte masking key.
                    let header_total = 2 + ext_len_bytes + 4;
                    if *len < header_total {
                        if pos >= input.len() {
                            return Ok((pos, None));
                        }
                        let take = (header_total - *len).min(input.len() - pos);
                        buf[*len..*len + take].copy_from_slice(&input[pos..pos + take]);
                        *len += take;
                        pos += take;
                        if *len < header_total {
                            return Ok((pos, None));
                        }
                    }

                    let mask = [
                        buf[header_total - 4],
                        buf[header_total - 3],
                        buf[header_total - 2],
                        buf[header_total - 1],
                    ];

                    if payload_len == 0 {
                        self.state = DecodeState::new_header();
                        if let Some(frame) = self.finish_frame(kind, fin)? {
                            return Ok((pos, Some(frame)));
                        }
                        // Non-final empty data fragment: continue decoding from remaining input.
                        continue;
                    }

                    self.state = DecodeState::Payload {
                        kind,
                        fin,
                        mask,
                        remaining: payload_len,
                        mask_offset: 0,
                    };
                }
                DecodeState::Payload {
                    kind,
                    fin,
                    mask,
                    remaining,
                    mask_offset,
                } => {
                    if pos >= input.len() {
                        return Ok((pos, None));
                    }
                    let take = (*remaining).min(input.len() - pos);
                    let target = if *kind == FrameKind::Data {
                        &mut self.message_buf
                    } else {
                        &mut self.control_buf
                    };
                    for &byte in &input[pos..pos + take] {
                        target.push(byte ^ mask[*mask_offset & 3]);
                        *mask_offset += 1;
                    }
                    pos += take;
                    *remaining -= take;

                    if *remaining == 0 {
                        let done_kind = *kind;
                        let done_fin = *fin;
                        self.state = DecodeState::new_header();
                        if let Some(frame) = self.finish_frame(done_kind, done_fin)? {
                            return Ok((pos, Some(frame)));
                        }
                    }
                }
            }
        }
    }

    fn finish_frame(&mut self, kind: FrameKind, fin: bool) -> Result<Option<ClientFrame>, WsError> {
        match kind {
            FrameKind::Data => {
                self.fragment_count += 1;
                if self.fragment_count > MAX_FRAGMENTS_PER_MESSAGE {
                    return Err(WsError::TooManyFragments);
                }
                if !fin {
                    self.in_fragmented_text = true;
                    return Ok(None);
                }
                self.in_fragmented_text = false;
                self.fragment_count = 0;
                let bytes = std::mem::take(&mut self.message_buf);
                let text = String::from_utf8(bytes).map_err(|_| WsError::InvalidUtf8)?;
                Ok(Some(ClientFrame::Text(text)))
            }
            FrameKind::Ping => {
                let payload = std::mem::take(&mut self.control_buf);
                Ok(Some(ClientFrame::Ping(payload)))
            }
            FrameKind::Pong => {
                let payload = std::mem::take(&mut self.control_buf);
                Ok(Some(ClientFrame::Pong(payload)))
            }
            FrameKind::Close => {
                let payload = std::mem::take(&mut self.control_buf);
                let close = parse_close_payload(payload)?;
                Ok(Some(ClientFrame::Close(close)))
            }
        }
    }
}

fn parse_close_payload(payload: Vec<u8>) -> Result<CloseFrame, WsError> {
    if payload.is_empty() {
        return Ok(CloseFrame {
            code: None,
            reason: String::new(),
        });
    }
    if payload.len() == 1 {
        return Err(WsError::InvalidCloseFrame);
    }
    let code = u16::from_be_bytes([payload[0], payload[1]]);
    if !is_valid_wire_close_code(code) {
        return Err(WsError::InvalidCloseFrame);
    }
    let reason = String::from_utf8(payload[2..].to_vec()).map_err(|_| WsError::InvalidUtf8)?;
    Ok(CloseFrame {
        code: Some(code),
        reason,
    })
}

/// RFC 6455 section 7.4: codes below 1000, above 4999, and reserved pseudo-codes
/// (1004, 1005, 1006, 1015) must not appear on the wire.
const fn is_valid_wire_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

/// Encodes an unmasked server text frame (`FIN=1`, opcode `0x1`).
pub fn encode_text(text: &str) -> Vec<u8> {
    encode_server_frame(OPCODE_TEXT, text.as_bytes())
}

/// Encodes an unmasked server ping frame (`FIN=1`, opcode `0x9`). Payloads longer than
/// 125 bytes are truncated to 125 bytes.
pub fn encode_ping(payload: &[u8]) -> Vec<u8> {
    let clamped = &payload[..payload.len().min(MAX_CONTROL_PAYLOAD_BYTES)];
    encode_server_frame(OPCODE_PING, clamped)
}

/// Encodes an unmasked server pong frame (`FIN=1`, opcode `0xA`). Payloads longer than
/// 125 bytes are truncated to 125 bytes.
pub fn encode_pong(payload: &[u8]) -> Vec<u8> {
    let clamped = &payload[..payload.len().min(MAX_CONTROL_PAYLOAD_BYTES)];
    encode_server_frame(OPCODE_PONG, clamped)
}

/// Encodes an unmasked server close frame (`FIN=1`, opcode `0x8`) carrying a status code
/// and optional UTF-8 reason (truncated on a UTF-8 character boundary to at most 123 bytes).
pub fn encode_close(code: u16, reason: &str) -> Vec<u8> {
    let max_reason = MAX_CONTROL_PAYLOAD_BYTES - 2;
    let reason_slice = if reason.len() <= max_reason {
        reason
    } else {
        let mut end = max_reason;
        while end > 0 && !reason.is_char_boundary(end) {
            end -= 1;
        }
        &reason[..end]
    };
    let mut payload = Vec::with_capacity(2 + reason_slice.len());
    payload.extend_from_slice(&code.to_be_bytes());
    payload.extend_from_slice(reason_slice.as_bytes());
    encode_server_frame(OPCODE_CLOSE, &payload)
}

fn encode_server_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let header_len = if len <= 125 {
        2
    } else if len <= usize::from(u16::MAX) {
        4
    } else {
        10
    };
    let mut out = Vec::with_capacity(header_len + len);
    out.push(0x80 | opcode);
    if len <= 125 {
        out.push(len as u8);
    } else if len <= usize::from(u16::MAX) {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mask_frame(first_byte: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(first_byte);
        if payload.len() <= 125 {
            out.push(0x80 | (payload.len() as u8));
        } else if payload.len() <= usize::from(u16::MAX) {
            out.push(0x80 | 126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            out.push(0x80 | 127);
            out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        out.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            out.push(b ^ mask[i & 3]);
        }
        out
    }

    fn decode_all(decoder: &mut FrameDecoder, bytes: &[u8]) -> Result<Vec<ClientFrame>, WsError> {
        let mut frames = Vec::new();
        let mut offset = 0;
        while offset < bytes.len() {
            let (consumed, frame) = decoder.feed(&bytes[offset..])?;
            assert!(consumed > 0, "decoder stalled at offset {offset}");
            offset += consumed;
            if let Some(frame) = frame {
                frames.push(frame);
            }
        }
        Ok(frames)
    }

    fn decode_byte_by_byte(
        decoder: &mut FrameDecoder,
        bytes: &[u8],
    ) -> Result<Vec<ClientFrame>, WsError> {
        let mut frames = Vec::new();
        for &b in bytes {
            let (consumed, frame) = decoder.feed(&[b])?;
            assert_eq!(consumed, 1);
            if let Some(frame) = frame {
                frames.push(frame);
            }
        }
        Ok(frames)
    }

    #[test]
    fn rfc6455_known_answers_and_byte_by_byte_decoding() {
        // RFC 6455 section 1.3 handshake key validation and accept encoding.
        assert!(is_valid_websocket_key("dGhlIHNhbXBsZSBub25jZQ=="));
        assert!(!is_valid_websocket_key("dGhlIHNhbXBsZSBub25jZR==")); // trailing non-zero bits
        assert!(!is_valid_websocket_key("dGhlIHNhbXBsZSBub25jZQ=")); // wrong length
        assert!(!is_valid_websocket_key("dGhlIHNhbXBsZSBub25jZQ!!")); // bad padding
        assert!(!is_valid_websocket_key(""));

        let rfc_sha1: [u8; 20] = [
            0xb3, 0x7a, 0x4f, 0x2c, 0xc0, 0x62, 0x4f, 0x16, 0x90, 0xf6, 0x46, 0x06, 0xcf, 0x38,
            0x59, 0x45, 0xb2, 0xbe, 0xc4, 0xea,
        ];
        assert_eq!(
            accept_key_from_sha1(&rfc_sha1),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );

        // RFC 6455 section 5.7: single-frame masked text "Hello".
        let rfc_masked_hello: &[u8] = &[
            0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58,
        ];
        let mut dec = FrameDecoder::new();
        assert_eq!(
            decode_all(&mut dec, rfc_masked_hello),
            Ok(vec![ClientFrame::Text("Hello".to_string())])
        );
        let mut dec_1b = FrameDecoder::new();
        assert_eq!(
            decode_byte_by_byte(&mut dec_1b, rfc_masked_hello),
            Ok(vec![ClientFrame::Text("Hello".to_string())])
        );

        // Server unmasked text "Hello" matches RFC 6455 section 5.7 verbatim.
        assert_eq!(
            encode_text("Hello"),
            vec![0x81, 0x05, 0x48, 0x65, 0x6c, 0x6c, 0x6f]
        );

        // RFC 6455 section 5.7: fragmented "Hel" + "lo" (as masked client frames),
        // with an interleaved masked Ping ("Hello") between the fragments.
        let frag1 = mask_frame(0x01, b"Hel", [0x11, 0x22, 0x33, 0x44]);
        let rfc_masked_ping: &[u8] = &[
            0x89, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58,
        ];
        let frag2 = mask_frame(0x80, b"lo", [0xaa, 0xbb, 0xcc, 0xdd]);
        let mut stream = Vec::new();
        stream.extend_from_slice(&frag1);
        stream.extend_from_slice(rfc_masked_ping);
        stream.extend_from_slice(&frag2);

        let mut dec = FrameDecoder::new();
        assert_eq!(
            decode_byte_by_byte(&mut dec, &stream),
            Ok(vec![
                ClientFrame::Ping(b"Hello".to_vec()),
                ClientFrame::Text("Hello".to_string()),
            ])
        );

        // Server unmasked Ping and Pong for "Hello" match RFC 6455 section 5.7.
        assert_eq!(
            encode_ping(b"Hello"),
            vec![0x89, 0x05, 0x48, 0x65, 0x6c, 0x6c, 0x6f]
        );
        assert_eq!(
            encode_pong(b"Hello"),
            vec![0x8a, 0x05, 0x48, 0x65, 0x6c, 0x6c, 0x6f]
        );

        // Multi-byte UTF-8 character split across two fragments reassembles validly.
        let utf8_bytes = "héllo".as_bytes(); // 'é' is 0xc3 0xa9 at indices 1..3
        let mut split_utf8 = mask_frame(0x01, &utf8_bytes[..2], [1, 2, 3, 4]);
        split_utf8.extend_from_slice(&mask_frame(0x80, &utf8_bytes[2..], [5, 6, 7, 8]));
        let mut dec = FrameDecoder::new();
        assert_eq!(
            decode_all(&mut dec, &split_utf8),
            Ok(vec![ClientFrame::Text("héllo".to_string())])
        );

        // Exact 16 KiB text message succeeds, and server close encodes code + reason.
        let max_text = "a".repeat(MAX_MESSAGE_BYTES);
        let max_frame = mask_frame(0x81, max_text.as_bytes(), [0xde, 0xad, 0xbe, 0xef]);
        let mut dec = FrameDecoder::new();
        assert_eq!(
            decode_all(&mut dec, &max_frame),
            Ok(vec![ClientFrame::Text(max_text)])
        );
        assert_eq!(
            encode_close(CLOSE_NORMAL, "bye"),
            vec![0x88, 0x05, 0x03, 0xe8, b'b', b'y', b'e']
        );
    }

    #[test]
    fn rejects_protocol_and_size_violations() {
        let mask = [0x12, 0x34, 0x56, 0x78];

        // Oversized single frame: only the 4-byte header (no payload buffered!) must trigger
        // MessageTooLarge immediately.
        let oversized_header_only = vec![0x81, 0x80 | 126, 0x40, 0x01]; // 16385 bytes declared

        // Oversized by fragments: 16380 bytes + second fragment declaring 5 bytes (header only).
        let mut oversized_by_fragments = mask_frame(0x01, &vec![b'a'; 16_380], mask);
        oversized_by_fragments.extend_from_slice(&[0x80, 0x85]); // declares 5 more -> 16385

        // Non-minimal 16-bit length (value 125 encoded with 126 marker).
        let non_minimal_16 = vec![0x81, 0x80 | 126, 0x00, 125];
        // Non-minimal 64-bit length (value 65535 encoded with 127 marker).
        let non_minimal_64 = vec![0x81, 0x80 | 127, 0, 0, 0, 0, 0, 0, 0xff, 0xff];
        // 64-bit length with MSB set.
        let msb_set_64 = vec![0x81, 0x80 | 127, 0x80, 0, 0, 0, 0, 1, 0, 0];
        // Minimal 64-bit length (65536) exceeds 16 KiB -> MessageTooLarge before mask/payload.
        let valid_64_too_big = vec![0x81, 0x80 | 127, 0, 0, 0, 0, 0, 1, 0, 0];

        // Fragmented message followed by a second text frame instead of continuation.
        let mut text_during_frag = mask_frame(0x01, b"abc", mask);
        text_during_frag.extend_from_slice(&mask_frame(0x81, b"def", mask));

        let cases: &[(&str, Vec<u8>, WsError)] = &[
            (
                "unmasked client frame",
                vec![0x81, 0x05, b'H', b'e', b'l', b'l', b'o'],
                WsError::UnmaskedClientFrame,
            ),
            (
                "RSV1 bit set",
                mask_frame(0xc1, b"hi", mask),
                WsError::ReservedBitsSet,
            ),
            (
                "RSV2 bit set",
                mask_frame(0xa1, b"hi", mask),
                WsError::ReservedBitsSet,
            ),
            (
                "RSV3 bit set",
                mask_frame(0x91, b"hi", mask),
                WsError::ReservedBitsSet,
            ),
            (
                "binary frame",
                mask_frame(0x82, b"bin", mask),
                WsError::BinaryFrameNotSupported,
            ),
            (
                "reserved data opcode 0x3",
                mask_frame(0x83, b"", mask),
                WsError::ReservedOpcode(0x3),
            ),
            (
                "reserved control opcode 0xb",
                mask_frame(0x8b, b"", mask),
                WsError::ReservedOpcode(0xb),
            ),
            (
                "fragmented ping",
                mask_frame(0x09, b"hi", mask),
                WsError::FragmentedControlFrame,
            ),
            (
                "oversized ping (declared 126)",
                vec![0x89, 0x80 | 126],
                WsError::ControlFrameTooLarge,
            ),
            (
                "unexpected continuation",
                mask_frame(0x80, b"hi", mask),
                WsError::UnexpectedContinuation,
            ),
            (
                "text frame during fragmented message",
                text_during_frag,
                WsError::ExpectedContinuation,
            ),
            (
                "oversized by declared 16-bit length before payload",
                oversized_header_only,
                WsError::MessageTooLarge,
            ),
            (
                "oversized by fragments before second payload",
                oversized_by_fragments,
                WsError::MessageTooLarge,
            ),
            (
                "minimal 64-bit length refused before payload",
                valid_64_too_big,
                WsError::MessageTooLarge,
            ),
            (
                "non-minimal 16-bit length",
                non_minimal_16,
                WsError::InvalidLengthEncoding,
            ),
            (
                "non-minimal 64-bit length",
                non_minimal_64,
                WsError::InvalidLengthEncoding,
            ),
            (
                "64-bit length with top bit set",
                msb_set_64,
                WsError::InvalidLengthEncoding,
            ),
            (
                "invalid UTF-8 text",
                mask_frame(0x81, &[0xff, 0xfe], mask),
                WsError::InvalidUtf8,
            ),
            (
                "1-byte close frame",
                mask_frame(0x88, &[0x03], mask),
                WsError::InvalidCloseFrame,
            ),
            (
                "reserved close code 1005 on wire",
                mask_frame(0x88, &1005u16.to_be_bytes(), mask),
                WsError::InvalidCloseFrame,
            ),
        ];

        for (label, input, expected) in cases {
            let mut dec = FrameDecoder::new();
            let actual = decode_byte_by_byte(&mut dec, input);
            assert_eq!(actual, Err(*expected), "case {label:?} failed");
        }
    }
}
