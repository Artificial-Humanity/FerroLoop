//! WebSocket framing for the Codex app-server control protocol.

const MAX_FRAME_PAYLOAD_BYTES: usize = 1024 * 1024;

pub const OP_CONTINUATION: u8 = 0x0;
pub const OP_TEXT: u8 = 0x1;
pub const OP_BINARY: u8 = 0x2;
pub const OP_CLOSE: u8 = 0x8;
pub const OP_PING: u8 = 0x9;
pub const OP_PONG: u8 = 0xA;

/// One decoded WebSocket frame.
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
}

/// Encode one final (FIN) client frame, masked with `mask` as RFC 6455 section 5.3 requires.
pub fn encode_client_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(14 + payload.len());
    out.push(0x80 | opcode);
    let len = payload.len();
    if len < 126 {
        out.push(0x80 | len as u8);
    } else if let Ok(len) = u16::try_from(len) {
        out.push(0x80 | 126);
        out.extend_from_slice(&len.to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i & 3]));
    out
}

/// Decode the server frame at the start of `buf`: `Ok(None)` when more bytes are needed, else
/// the frame and the bytes it used. Whatever the header alone shows to be invalid (masked,
/// reserved bits, bad control frame, too large) is refused before the payload is awaited.
pub fn decode_server_frame(buf: &[u8]) -> Result<Option<(Frame, usize)>, String> {
    if buf.len() < 2 {
        return Ok(None);
    }
    if buf[0] & 0x70 != 0 {
        return Err("Codex app-server frame has reserved bits set".to_string());
    }
    let fin = buf[0] & 0x80 != 0;
    let opcode = buf[0] & 0x0F;
    if !matches!(
        opcode,
        OP_CONTINUATION | OP_TEXT | OP_BINARY | OP_CLOSE | OP_PING | OP_PONG
    ) {
        return Err(format!("Codex app-server sent unknown opcode 0x{opcode:x}"));
    }
    if buf[1] & 0x80 != 0 {
        return Err("Codex app-server sent a masked frame".to_string());
    }
    let mut pos = 2usize;
    let mut len = u64::from(buf[1] & 0x7F);
    if len == 126 {
        if buf.len() < pos + 2 {
            return Ok(None);
        }
        len = u64::from(u16::from_be_bytes([buf[pos], buf[pos + 1]]));
        pos += 2;
    } else if len == 127 {
        if buf.len() < pos + 8 {
            return Ok(None);
        }
        let mut ext = [0u8; 8];
        ext.copy_from_slice(&buf[pos..pos + 8]);
        len = u64::from_be_bytes(ext);
        pos += 8;
    }
    if opcode & 0x8 != 0 && (!fin || len > 125) {
        return Err("Codex app-server sent a fragmented or oversize control frame".to_string());
    }
    if len > MAX_FRAME_PAYLOAD_BYTES as u64 {
        return Err(format!(
            "Codex app-server frame of {len} bytes exceeds {MAX_FRAME_PAYLOAD_BYTES}"
        ));
    }
    let len = len as usize;
    if buf.len() < pos + len {
        return Ok(None);
    }
    let frame = Frame {
        fin,
        opcode,
        payload: buf[pos..pos + len].to_vec(),
    };
    Ok(Some((frame, pos + len)))
}
