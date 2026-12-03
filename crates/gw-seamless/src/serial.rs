//! Framing for a byte stream that may carry noise: the agent talks to the
//! host over a virtual serial port, and Windows probes serial ports for
//! plug-and-play devices at start-up, so the stream can begin (or be
//! interrupted) with stray bytes.
//!
//! A frame is `A5 47 57 31` ("\xA5GW1"), the body length (u32 LE), the
//! body's CRC-32 (u32 LE), then the body: one `codec`-free postcard
//! `Message`. The decoder hunts for the magic and drops anything that
//! doesn't check out, so it always finds its feet again.

use crate::protocol::Message;

pub const MAGIC: [u8; 4] = [0xa5, b'G', b'W', b'1'];
const HEADER: usize = 12;
/// Serial is slow; nothing sent this way should be bigger than this.
pub const MAX_BODY: usize = 16 << 20;

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// One message, framed.
pub fn encode(msg: &Message) -> Option<Vec<u8>> {
    let body = postcard::to_allocvec(msg).ok()?;
    if body.len() > MAX_BODY {
        return None;
    }
    let mut out = Vec::with_capacity(HEADER + body.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32(&body).to_le_bytes());
    out.extend_from_slice(&body);
    Some(out)
}

#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
    /// Bytes thrown away while looking for a frame, for diagnostics.
    pub skipped: u64,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn skip(&mut self, n: usize) {
        self.buf.drain(..n);
        self.skipped += n as u64;
    }

    /// The next good message, or `None` until more bytes arrive.
    pub fn next_message(&mut self) -> Option<Message> {
        loop {
            // Find the magic (or a possible start of it at the very end).
            match self.buf.windows(4).position(|w| w == MAGIC) {
                Some(0) => {}
                Some(p) => self.skip(p),
                None => {
                    let keep = (1..4).rev().find(|&k| self.buf.len() >= k && self.buf[self.buf.len() - k..] == MAGIC[..k]);
                    let drop = self.buf.len() - keep.unwrap_or(0);
                    self.skip(drop);
                    return None;
                }
            }
            if self.buf.len() < HEADER {
                return None;
            }
            let len = u32::from_le_bytes(self.buf[4..8].try_into().unwrap()) as usize;
            let crc = u32::from_le_bytes(self.buf[8..12].try_into().unwrap());
            if len > MAX_BODY {
                self.skip(1);
                continue;
            }
            if self.buf.len() < HEADER + len {
                return None;
            }
            let body = &self.buf[HEADER..HEADER + len];
            if crc32(body) != crc {
                self.skip(1);
                continue;
            }
            let msg = postcard::from_bytes::<Message>(body).ok();
            self.buf.drain(..HEADER + len);
            if let Some(m) = msg {
                return Some(m);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_through_noise() {
        let a = Message::Ping(7);
        let b = Message::ClipboardData { request: 3, mime: "text/plain;charset=utf-8".into(), data: b"hello".to_vec() };
        let mut stream = vec![0x00, 0xa5, b'G', 0xff, 0xa5]; // noise, including a false start
        stream.extend(encode(&a).unwrap());
        stream.extend_from_slice(b"garbage\xa5GW1\xff\xff\xff\xff"); // bogus header
        stream.extend(encode(&b).unwrap());
        let mut d = Decoder::new();
        // Feed a byte at a time, as a UART would.
        let mut got = vec![];
        for x in stream {
            d.push(&[x]);
            while let Some(m) = d.next_message() {
                got.push(m);
            }
        }
        assert_eq!(got, vec![a, b]);
        assert!(d.skipped > 0);
    }

    #[test]
    fn a_corrupted_frame_is_dropped() {
        let mut f = encode(&Message::Ping(1)).unwrap();
        let last = f.len() - 1;
        f[last] ^= 0xff;
        f.extend(encode(&Message::Pong(2)).unwrap());
        let mut d = Decoder::new();
        d.push(&f);
        assert_eq!(d.next_message(), Some(Message::Pong(2)));
        assert_eq!(d.next_message(), None);
    }

    #[test]
    fn crc_is_standard() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }
}
