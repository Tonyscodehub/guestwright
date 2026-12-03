//! Framing: `u32` little-endian length, then a postcard-encoded `Message`.

use crate::protocol::Message;

/// Frames bigger than this are rejected (a 4K window at 4 bytes/pixel inline is ~33 MiB).
pub const MAX_FRAME: usize = 64 << 20;

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("frame of {0} bytes exceeds the {MAX_FRAME} byte limit")]
    TooLarge(usize),
    #[error("malformed message: {0}")]
    Malformed(#[from] postcard::Error),
}

pub fn encode(msg: &Message) -> Result<Vec<u8>, CodecError> {
    let body = postcard::to_allocvec(msg)?;
    if body.len() > MAX_FRAME {
        return Err(CodecError::TooLarge(body.len()));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// One message's bytes, unframed (for carrying inside another framing).
pub fn to_bytes(msg: &Message) -> Option<Vec<u8>> {
    postcard::to_allocvec(msg).ok()
}

pub fn from_bytes(b: &[u8]) -> Option<Message> {
    postcard::from_bytes(b).ok()
}

/// Accumulates bytes from a stream and yields whole messages.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Next complete message, `Ok(None)` if more bytes are needed.
    pub fn next_message(&mut self) -> Result<Option<Message>, CodecError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_le_bytes(self.buf[..4].try_into().unwrap()) as usize;
        if len > MAX_FRAME {
            return Err(CodecError::TooLarge(len));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let msg = postcard::from_bytes(&self.buf[4..4 + len]);
        self.buf.drain(..4 + len);
        Ok(Some(msg?))
    }

    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::*;

    fn samples() -> Vec<Message> {
        vec![
            Message::Hello {
                version: PROTOCOL_VERSION,
                os: Some(GuestOs::Windows),
                capabilities: caps::SEAMLESS | caps::CLIPBOARD,
                agent_version: "0.1.0".into(),
            },
            Message::WindowCreated(WindowInfo {
                id: 0x1_0042,
                parent: None,
                kind: WindowKind::Normal,
                state: WindowState::Normal,
                title: "Document1 – Word".into(),
                app_id: "WINWORD.EXE".into(),
                rect: Rect::new(-1920, 0, 1280, 800),
                self_decorated: true,
            }),
            Message::FrameReady {
                id: 7,
                seq: 99,
                width: 1280,
                height: 800,
                stride: 5120,
                format: PixelFormat::Bgra8888,
                offset: 1 << 24,
                damage: vec![Rect::new(0, 0, 10, 10), Rect::new(100, 100, 5, 5)],
            },
            Message::Key { evdev: 30, pressed: true },
            Message::ClipboardOffer {
                serial: 5,
                formats: vec!["text/plain;charset=utf-8".into(), "text/html".into()],
                origin: None,
            },
            Message::ClipboardData { request: 1, mime: "image/png".into(), data: vec![0x89, b'P', b'N', b'G'] },
        ]
    }

    #[test]
    fn round_trip_every_sample() {
        for m in samples() {
            let bytes = encode(&m).unwrap();
            let mut d = Decoder::new();
            d.push(&bytes);
            assert_eq!(d.next_message().unwrap(), Some(m));
            assert_eq!(d.buffered(), 0);
        }
    }

    #[test]
    fn byte_at_a_time_stream() {
        let msgs = samples();
        let stream: Vec<u8> = msgs.iter().flat_map(|m| encode(m).unwrap()).collect();
        let mut d = Decoder::new();
        let mut got = vec![];
        for b in stream {
            d.push(&[b]);
            while let Some(m) = d.next_message().unwrap() {
                got.push(m);
            }
        }
        assert_eq!(got, msgs);
    }

    #[test]
    fn oversized_length_is_rejected_before_buffering() {
        let mut d = Decoder::new();
        d.push(&((MAX_FRAME as u32) + 1).to_le_bytes());
        assert!(matches!(d.next_message(), Err(CodecError::TooLarge(_))));
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        let mut d = Decoder::new();
        d.push(&3u32.to_le_bytes());
        d.push(&[0xff, 0xff, 0xff]);
        assert!(matches!(d.next_message(), Err(CodecError::Malformed(_))));
    }
}
