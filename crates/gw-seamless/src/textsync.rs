//! Point-to-point text clipboard sharing between the host and one guest
//! agent, over the `Clipboard*` messages.
//!
//! Each side runs the same `TextSync`: when its own clipboard changes it
//! offers the text; the other side asks for it straight away and puts it on
//! its clipboard. Text one side set because the other offered it isn't
//! offered back, so nothing bounces.

use std::collections::HashSet;

use crate::formats::{normalise_mime, MIME_TEXT};
use crate::protocol::Message;

/// Larger copies aren't shared (the link is a serial port).
pub const MAX_TEXT: usize = 4 << 20;

#[derive(Default)]
pub struct TextSync {
    serial: u64,
    /// What we last offered.
    offered: Option<String>,
    /// What we last put on our clipboard because the peer offered it.
    received: Option<String>,
    next_request: u64,
    waiting: HashSet<u64>,
}

impl TextSync {
    pub fn new() -> Self {
        Self::default()
    }

    /// Our own clipboard holds `text` now (polled or notified).
    pub fn local_changed(&mut self, text: Option<String>) -> Vec<Message> {
        let Some(text) = text else { return vec![] };
        if text.is_empty() || text.len() > MAX_TEXT {
            return vec![];
        }
        if self.received.as_deref() == Some(text.as_str()) || self.offered.as_deref() == Some(text.as_str()) {
            return vec![];
        }
        // A genuinely new copy: the peer's text is no longer what we hold.
        self.received = None;
        self.serial += 1;
        self.offered = Some(text);
        vec![Message::ClipboardOffer { serial: self.serial, formats: vec![MIME_TEXT.into()], origin: None }]
    }

    /// A message from the peer: replies to send, and text to put on our
    /// clipboard, if any.
    pub fn handle(&mut self, msg: Message) -> (Vec<Message>, Option<String>) {
        match msg {
            Message::ClipboardOffer { serial, formats, origin } => {
                if origin.is_some() || !formats.iter().any(|f| normalise_mime(f) == MIME_TEXT) {
                    return (vec![], None);
                }
                self.next_request += 1;
                self.waiting.insert(self.next_request);
                (vec![Message::ClipboardRequest { serial, mime: MIME_TEXT.into(), request: self.next_request }], None)
            }
            Message::ClipboardRequest { serial, request, .. } => match &self.offered {
                Some(t) if serial == self.serial => {
                    (vec![Message::ClipboardData { request, mime: MIME_TEXT.into(), data: t.as_bytes().to_vec() }], None)
                }
                _ => (vec![Message::ClipboardUnavailable { request }], None),
            },
            Message::ClipboardData { request, data, .. } => {
                if !self.waiting.remove(&request) || data.len() > MAX_TEXT {
                    return (vec![], None);
                }
                let text = String::from_utf8_lossy(&data).into_owned();
                self.received = Some(text.clone());
                // Our clipboard now holds the peer's text, not what we offered.
                self.offered = None;
                (vec![], Some(text))
            }
            Message::ClipboardUnavailable { request } => {
                self.waiting.remove(&request);
                (vec![], None)
            }
            Message::Ping(n) => (vec![Message::Pong(n)], None),
            _ => (vec![], None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deliver everything `out` says to `to`, and the replies back, until quiet.
    fn exchange(a: &mut TextSync, b: &mut TextSync, out: Vec<Message>) -> (Option<String>, Option<String>) {
        let (mut set_a, mut set_b) = (None, None);
        let mut to_b = out;
        while !to_b.is_empty() {
            let mut to_a = vec![];
            for m in to_b.drain(..) {
                let (r, s) = b.handle(m);
                to_a.extend(r);
                set_b = s.or(set_b);
            }
            for m in to_a {
                let (r, s) = a.handle(m);
                to_b.extend(r);
                set_a = s.or(set_a);
            }
        }
        (set_a, set_b)
    }

    #[test]
    fn copy_on_one_side_lands_on_the_other_without_echo() {
        let (mut host, mut guest) = (TextSync::new(), TextSync::new());
        let out = host.local_changed(Some("from the host".into()));
        let (_, on_guest) = exchange(&mut host, &mut guest, out);
        assert_eq!(on_guest.as_deref(), Some("from the host"));
        // The guest's clipboard-changed event fires for that: no offer back.
        assert!(guest.local_changed(on_guest).is_empty());
        // Polling the host again with the same text: nothing.
        assert!(host.local_changed(Some("from the host".into())).is_empty());
        // Now the guest copies something.
        let out = guest.local_changed(Some("from the guest".into()));
        let (_, on_host) = exchange(&mut guest, &mut host, out);
        assert_eq!(on_host.as_deref(), Some("from the guest"));
        assert!(host.local_changed(on_host).is_empty());
        // And the host copies its old text again: that's a new copy.
        assert_eq!(host.local_changed(Some("from the host".into())).len(), 1);
    }

    #[test]
    fn stale_requests_are_refused() {
        let mut host = TextSync::new();
        host.local_changed(Some("one".into()));
        host.local_changed(Some("two".into()));
        let (r, _) = host.handle(Message::ClipboardRequest { serial: 1, mime: MIME_TEXT.into(), request: 9 });
        assert_eq!(r, vec![Message::ClipboardUnavailable { request: 9 }]);
        // Data nobody asked for is ignored.
        let (_, set) = host.handle(Message::ClipboardData { request: 42, mime: MIME_TEXT.into(), data: b"x".to_vec() });
        assert_eq!(set, None);
    }
}
