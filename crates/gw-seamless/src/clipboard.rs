//! Clipboard broker: one shared clipboard across the host desktop and every
//! running guest.
//!
//! Every participant is an `Endpoint`. Copying anywhere produces an *offer*
//! (just the list of formats); the broker gives it a global serial and tells
//! every other endpoint, which announces it on its own native clipboard.
//! Data only moves when someone pastes: the paster's request is routed to
//! the owner and the reply routed back. So host→guest, guest→host and
//! guest→guest are the same path, and nothing big crosses a VM boundary
//! unless it is actually pasted.
//!
//! Loop prevention: when an endpoint sets its native clipboard from a
//! broker offer, its native "clipboard changed" event fires. It re-announces
//! with `origin: Some(serial)`, and the broker drops that echo.

use std::collections::{BTreeSet, HashMap};

use crate::protocol::{Endpoint, Message, Mime};

/// Pasted payloads larger than this are refused (protects the host from a
/// runaway guest). File copies go through the file-transfer path instead.
pub const MAX_CLIPBOARD_BYTES: usize = 256 << 20;

#[derive(Debug, Clone, PartialEq)]
struct Selection {
    serial: u64,
    owner: Endpoint,
    owner_serial: u64,
    formats: Vec<Mime>,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    requester: Endpoint,
    requester_id: u64,
    owner: Endpoint,
}

pub type Outbox = Vec<(Endpoint, Message)>;

#[derive(Debug, Default)]
pub struct Broker {
    endpoints: BTreeSet<Endpoint>,
    current: Option<Selection>,
    pending: HashMap<u64, Pending>,
    next_serial: u64,
    next_request: u64,
}

impl Broker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Who owns the clipboard right now.
    pub fn owner(&self) -> Option<Endpoint> {
        self.current.as_ref().map(|s| s.owner)
    }

    pub fn current_serial(&self) -> Option<u64> {
        self.current.as_ref().map(|s| s.serial)
    }

    /// A guest connected (or the host desktop came up). Late joiners get the
    /// current clipboard straight away.
    pub fn add_endpoint(&mut self, ep: Endpoint) -> Outbox {
        self.endpoints.insert(ep);
        match &self.current {
            Some(sel) if sel.owner != ep => vec![(ep, self.offer_for(sel))],
            _ => vec![],
        }
    }

    /// A guest shut down or its agent disconnected.
    pub fn remove_endpoint(&mut self, ep: Endpoint) -> Outbox {
        self.endpoints.remove(&ep);
        let mut out = Outbox::new();

        // Requests it owed answers to fail; requests it made are dropped.
        let ids: Vec<u64> = self.pending.keys().copied().collect();
        for id in ids {
            let p = self.pending[&id];
            if p.owner == ep {
                self.pending.remove(&id);
                out.push((p.requester, Message::ClipboardUnavailable { request: p.requester_id }));
            } else if p.requester == ep {
                self.pending.remove(&id);
            }
        }

        if self.owner() == Some(ep) {
            self.current = None;
            out.extend(self.broadcast_except(ep, Message::ClipboardClear));
        }
        out
    }

    fn offer_for(&self, sel: &Selection) -> Message {
        Message::ClipboardOffer {
            serial: sel.serial,
            formats: sel.formats.clone(),
            origin: None,
        }
    }

    fn broadcast_except(&self, skip: Endpoint, msg: Message) -> Outbox {
        self.endpoints
            .iter()
            .filter(|e| **e != skip)
            .map(|e| (*e, msg.clone()))
            .collect()
    }

    /// Handle a clipboard message from `from`. Non-clipboard messages are ignored.
    pub fn handle(&mut self, from: Endpoint, msg: Message) -> Outbox {
        if !self.endpoints.contains(&from) {
            return vec![];
        }
        match msg {
            Message::ClipboardOffer { serial, formats, origin } => {
                if origin.is_some() {
                    // Echo of something we told this endpoint about.
                    return vec![];
                }
                if formats.is_empty() {
                    return self.clear_from(from);
                }
                self.next_serial += 1;
                let sel = Selection {
                    serial: self.next_serial,
                    owner: from,
                    owner_serial: serial,
                    formats,
                };
                let offer = self.offer_for(&sel);
                self.current = Some(sel);
                self.broadcast_except(from, offer)
            }

            Message::ClipboardClear => self.clear_from(from),

            Message::ClipboardRequest { serial, mime, request } => {
                let fail = vec![(from, Message::ClipboardUnavailable { request })];
                let Some(sel) = &self.current else { return fail };
                if sel.serial != serial || sel.owner == from || !sel.formats.contains(&mime) {
                    return fail;
                }
                self.next_request += 1;
                let id = self.next_request;
                self.pending.insert(
                    id,
                    Pending {
                        requester: from,
                        requester_id: request,
                        owner: sel.owner,
                    },
                );
                vec![(
                    sel.owner,
                    Message::ClipboardRequest {
                        serial: sel.owner_serial,
                        mime,
                        request: id,
                    },
                )]
            }

            Message::ClipboardData { request, mime, data } => {
                let Some(p) = self.pending.get(&request).copied() else {
                    return vec![];
                };
                if p.owner != from {
                    return vec![];
                }
                self.pending.remove(&request);
                if data.len() > MAX_CLIPBOARD_BYTES {
                    return vec![(p.requester, Message::ClipboardUnavailable { request: p.requester_id })];
                }
                vec![(
                    p.requester,
                    Message::ClipboardData {
                        request: p.requester_id,
                        mime,
                        data,
                    },
                )]
            }

            Message::ClipboardUnavailable { request } => match self.pending.get(&request).copied() {
                Some(p) if p.owner == from => {
                    self.pending.remove(&request);
                    vec![(p.requester, Message::ClipboardUnavailable { request: p.requester_id })]
                }
                _ => vec![],
            },

            _ => vec![],
        }
    }

    fn clear_from(&mut self, from: Endpoint) -> Outbox {
        if self.owner() != Some(from) {
            return vec![];
        }
        self.current = None;
        self.broadcast_except(from, Message::ClipboardClear)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: Endpoint = Endpoint::Host;
    const WIN: Endpoint = Endpoint::Guest(1);
    const WIN2: Endpoint = Endpoint::Guest(2);
    const TEXT: &str = "text/plain;charset=utf-8";

    fn broker() -> Broker {
        let mut b = Broker::new();
        for e in [HOST, WIN, WIN2] {
            assert!(b.add_endpoint(e).is_empty());
        }
        b
    }

    fn offer(local: u64, formats: &[&str]) -> Message {
        Message::ClipboardOffer {
            serial: local,
            formats: formats.iter().map(|s| s.to_string()).collect(),
            origin: None,
        }
    }

    fn serial_of(out: &Outbox) -> u64 {
        match &out[0].1 {
            Message::ClipboardOffer { serial, .. } => *serial,
            m => panic!("expected offer, got {m:?}"),
        }
    }

    /// Copy at `src`, paste at `dst`; returns what `dst` receives.
    fn copy_paste(b: &mut Broker, src: Endpoint, dst: Endpoint, payload: &[u8]) -> Outbox {
        let out = b.handle(src, offer(77, &[TEXT]));
        assert_eq!(out.len(), 2, "offer goes to the two other endpoints");
        assert!(out.iter().all(|(e, _)| *e != src));
        let g = serial_of(&out);

        let out = b.handle(
            dst,
            Message::ClipboardRequest { serial: g, mime: TEXT.into(), request: 9 },
        );
        assert_eq!(out.len(), 1);
        let (to, Message::ClipboardRequest { serial, request, .. }) = &out[0] else {
            panic!("expected forwarded request")
        };
        assert_eq!(*to, src);
        assert_eq!(*serial, 77, "owner sees its own serial");

        b.handle(
            src,
            Message::ClipboardData { request: *request, mime: TEXT.into(), data: payload.to_vec() },
        )
    }

    #[test]
    fn all_four_directions() {
        for (src, dst) in [(HOST, HOST), (HOST, WIN), (WIN, HOST), (WIN, WIN2)] {
            if src == dst {
                // host -> host never touches the broker: the native clipboard handles it.
                continue;
            }
            let mut b = broker();
            let out = copy_paste(&mut b, src, dst, b"hello");
            assert_eq!(
                out,
                vec![(dst, Message::ClipboardData { request: 9, mime: TEXT.into(), data: b"hello".to_vec() })]
            );
        }
    }

    #[test]
    fn echoes_are_dropped() {
        let mut b = broker();
        let g = serial_of(&b.handle(WIN, offer(1, &[TEXT])));
        let echo = Message::ClipboardOffer { serial: 500, formats: vec![TEXT.into()], origin: Some(g) };
        assert!(b.handle(HOST, echo).is_empty());
        assert_eq!(b.owner(), Some(WIN), "ownership unchanged by the echo");
    }

    #[test]
    fn stale_paste_fails() {
        let mut b = broker();
        let g1 = serial_of(&b.handle(WIN, offer(1, &[TEXT])));
        b.handle(HOST, offer(2, &[TEXT]));
        let out = b.handle(WIN2, Message::ClipboardRequest { serial: g1, mime: TEXT.into(), request: 3 });
        assert_eq!(out, vec![(WIN2, Message::ClipboardUnavailable { request: 3 })]);
    }

    #[test]
    fn unoffered_format_fails() {
        let mut b = broker();
        let g = serial_of(&b.handle(WIN, offer(1, &[TEXT])));
        let out = b.handle(HOST, Message::ClipboardRequest { serial: g, mime: "image/png".into(), request: 4 });
        assert_eq!(out, vec![(HOST, Message::ClipboardUnavailable { request: 4 })]);
    }

    #[test]
    fn only_the_owner_can_answer() {
        let mut b = broker();
        let g = serial_of(&b.handle(WIN, offer(1, &[TEXT])));
        let out = b.handle(HOST, Message::ClipboardRequest { serial: g, mime: TEXT.into(), request: 1 });
        let Message::ClipboardRequest { request, .. } = out[0].1 else { panic!() };
        let forged = Message::ClipboardData { request, mime: TEXT.into(), data: b"evil".to_vec() };
        assert!(b.handle(WIN2, forged).is_empty());
    }

    #[test]
    fn owner_shutting_down_clears_and_fails_pending() {
        let mut b = broker();
        let g = serial_of(&b.handle(WIN, offer(1, &[TEXT])));
        b.handle(HOST, Message::ClipboardRequest { serial: g, mime: TEXT.into(), request: 42 });
        let out = b.remove_endpoint(WIN);
        assert!(out.contains(&(HOST, Message::ClipboardUnavailable { request: 42 })));
        assert!(out.contains(&(HOST, Message::ClipboardClear)));
        assert!(out.contains(&(WIN2, Message::ClipboardClear)));
        assert_eq!(b.owner(), None);
    }

    #[test]
    fn late_joiner_gets_current_offer() {
        let mut b = broker();
        b.handle(HOST, offer(1, &[TEXT, "text/html"]));
        let out = b.add_endpoint(Endpoint::Guest(9));
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0].1, Message::ClipboardOffer { formats, .. } if formats.len() == 2));
    }

    #[test]
    fn clear_only_from_owner() {
        let mut b = broker();
        b.handle(WIN, offer(1, &[TEXT]));
        assert!(b.handle(HOST, Message::ClipboardClear).is_empty());
        assert_eq!(b.handle(WIN, Message::ClipboardClear).len(), 2);
        assert_eq!(b.owner(), None);
    }

    #[test]
    fn unknown_endpoints_are_ignored() {
        let mut b = broker();
        assert!(b.handle(Endpoint::Guest(99), offer(1, &[TEXT])).is_empty());
        assert_eq!(b.owner(), None);
    }
}
