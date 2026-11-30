//! Host-side model of a guest's windows.
//!
//! Turns the agent's window messages into instructions for the host
//! presenter (Wayland or X11): map a new toplevel or popup, update its
//! title/size/state, unmap it. Also translates host pointer positions back
//! into guest desktop coordinates.

use std::collections::BTreeMap;

use crate::protocol::{Message, Rect, WindowId, WindowInfo, WindowKind};

#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    /// Create a host window. `relative_to` is set for popups/dialogs: the
    /// parent and the offset from the parent's top-left.
    Map { info: WindowInfo, relative_to: Option<(WindowId, i32, i32)> },
    Retitle { id: WindowId, title: String },
    Reshape { id: WindowId, rect: Rect },
    State { id: WindowId, state: crate::protocol::WindowState },
    Unmap { id: WindowId },
}

#[derive(Debug, Default)]
pub struct WindowTable {
    windows: BTreeMap<WindowId, WindowInfo>,
    last_seq: BTreeMap<WindowId, u64>,
}

impl WindowTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, id: WindowId) -> Option<&WindowInfo> {
        self.windows.get(&id)
    }

    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    fn relative(&self, info: &WindowInfo) -> Option<(WindowId, i32, i32)> {
        let parent = self.windows.get(&info.parent?)?;
        Some((parent.id, info.rect.x - parent.rect.x, info.rect.y - parent.rect.y))
    }

    /// Feed one agent message; returns what the presenter should do.
    pub fn apply(&mut self, msg: &Message) -> Vec<HostEvent> {
        match msg {
            Message::WindowCreated(info) => {
                if self.windows.contains_key(&info.id) {
                    return self.apply(&Message::WindowChanged(info.clone()));
                }
                let relative_to = match info.kind {
                    WindowKind::Popup | WindowKind::Tooltip | WindowKind::Dialog => self.relative(info),
                    _ => None,
                };
                self.windows.insert(info.id, info.clone());
                vec![HostEvent::Map { info: info.clone(), relative_to }]
            }
            Message::WindowChanged(info) => {
                let Some(old) = self.windows.get(&info.id).cloned() else {
                    // Unknown window: treat as creation (agent restarted, etc.).
                    return self.apply(&Message::WindowCreated(info.clone()));
                };
                let mut out = vec![];
                if old.title != info.title {
                    out.push(HostEvent::Retitle { id: info.id, title: info.title.clone() });
                }
                if old.rect != info.rect {
                    out.push(HostEvent::Reshape { id: info.id, rect: info.rect });
                }
                if old.state != info.state {
                    out.push(HostEvent::State { id: info.id, state: info.state });
                }
                self.windows.insert(info.id, info.clone());
                out
            }
            Message::WindowDestroyed { id } => {
                if self.windows.remove(id).is_none() {
                    return vec![];
                }
                self.last_seq.remove(id);
                // Children (menus, dialogs) go with their parent, deepest first.
                let mut out = vec![];
                let children: Vec<WindowId> = self
                    .windows
                    .values()
                    .filter(|w| w.parent == Some(*id))
                    .map(|w| w.id)
                    .collect();
                for c in children {
                    out.extend(self.apply(&Message::WindowDestroyed { id: c }));
                }
                out.push(HostEvent::Unmap { id: *id });
                out
            }
            _ => vec![],
        }
    }

    /// Accept a frame only if it is newer than the last one shown for that window.
    pub fn accept_frame(&mut self, id: WindowId, seq: u64) -> bool {
        if !self.windows.contains_key(&id) {
            return false;
        }
        let last = self.last_seq.entry(id).or_insert(0);
        if seq > *last || (*last == 0 && seq == 0) {
            *last = seq;
            true
        } else {
            false
        }
    }

    /// Host surface-local pointer position → guest desktop position.
    pub fn to_guest(&self, id: WindowId, local_x: f64, local_y: f64) -> Option<(i32, i32)> {
        let w = self.windows.get(&id)?;
        Some((w.rect.x + local_x.round() as i32, w.rect.y + local_y.round() as i32))
    }

    /// Drop everything (agent disconnected); returns unmaps for all windows.
    pub fn clear(&mut self) -> Vec<HostEvent> {
        let ids: Vec<_> = self.windows.keys().copied().collect();
        self.windows.clear();
        self.last_seq.clear();
        ids.into_iter().map(|id| HostEvent::Unmap { id }).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::WindowState;

    fn win(id: WindowId, parent: Option<WindowId>, kind: WindowKind, rect: Rect) -> WindowInfo {
        WindowInfo {
            id,
            parent,
            kind,
            state: WindowState::Normal,
            title: format!("w{id}"),
            app_id: "NOTEPAD.EXE".into(),
            rect,
            self_decorated: true,
        }
    }

    #[test]
    fn popup_is_placed_relative_to_parent() {
        let mut t = WindowTable::new();
        t.apply(&Message::WindowCreated(win(1, None, WindowKind::Normal, Rect::new(100, 50, 800, 600))));
        let ev = t.apply(&Message::WindowCreated(win(2, Some(1), WindowKind::Popup, Rect::new(110, 80, 200, 300))));
        assert!(matches!(&ev[0], HostEvent::Map { relative_to: Some((1, 10, 30)), .. }));
    }

    #[test]
    fn changes_produce_only_the_differences() {
        let mut t = WindowTable::new();
        let mut w = win(1, None, WindowKind::Normal, Rect::new(0, 0, 640, 480));
        t.apply(&Message::WindowCreated(w.clone()));
        w.title = "Untitled – Notepad".into();
        let ev = t.apply(&Message::WindowChanged(w.clone()));
        assert_eq!(ev, vec![HostEvent::Retitle { id: 1, title: w.title.clone() }]);
        w.state = WindowState::Maximised;
        w.rect = Rect::new(0, 0, 1920, 1080);
        let ev = t.apply(&Message::WindowChanged(w));
        assert_eq!(ev.len(), 2);
    }

    #[test]
    fn destroying_parent_unmaps_children_first() {
        let mut t = WindowTable::new();
        t.apply(&Message::WindowCreated(win(1, None, WindowKind::Normal, Rect::new(0, 0, 10, 10))));
        t.apply(&Message::WindowCreated(win(2, Some(1), WindowKind::Dialog, Rect::new(0, 0, 5, 5))));
        t.apply(&Message::WindowCreated(win(3, Some(2), WindowKind::Popup, Rect::new(0, 0, 2, 2))));
        let ev = t.apply(&Message::WindowDestroyed { id: 1 });
        assert_eq!(
            ev,
            vec![HostEvent::Unmap { id: 3 }, HostEvent::Unmap { id: 2 }, HostEvent::Unmap { id: 1 }]
        );
        assert!(t.is_empty());
    }

    #[test]
    fn stale_frames_are_dropped() {
        let mut t = WindowTable::new();
        t.apply(&Message::WindowCreated(win(1, None, WindowKind::Normal, Rect::new(0, 0, 10, 10))));
        assert!(t.accept_frame(1, 5));
        assert!(!t.accept_frame(1, 4));
        assert!(!t.accept_frame(1, 5));
        assert!(t.accept_frame(1, 6));
        assert!(!t.accept_frame(99, 1), "unknown window");
    }

    #[test]
    fn pointer_translation_handles_negative_monitors() {
        let mut t = WindowTable::new();
        t.apply(&Message::WindowCreated(win(1, None, WindowKind::Normal, Rect::new(-1920, 100, 800, 600))));
        assert_eq!(t.to_guest(1, 10.4, 20.6), Some((-1910, 121)));
        assert_eq!(t.to_guest(2, 0.0, 0.0), None);
    }

    #[test]
    fn duplicate_create_is_an_update() {
        let mut t = WindowTable::new();
        let w = win(1, None, WindowKind::Normal, Rect::new(0, 0, 10, 10));
        t.apply(&Message::WindowCreated(w.clone()));
        assert!(t.apply(&Message::WindowCreated(w)).is_empty());
        assert_eq!(t.len(), 1);
    }
}
