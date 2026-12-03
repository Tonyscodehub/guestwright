//! Window pictures in shared memory (seamless mode).
//!
//! The VMM gives the guest an IVSHMEM-style PCI device whose memory is a
//! file the Manager maps too. The Guest Tools capture each app window and
//! write its picture there; the Manager reads it. No copies through the VMM,
//! no serial link.
//!
//! Layout (all little-endian):
//!
//! - Header at 0: magic, version, slot count, data offset, and a counter
//!   bumped on every picture written (so the reader can skip quiet times).
//! - `SLOTS` slot records of `SLOT_SIZE` bytes from `SLOT_TABLE`, one per
//!   captured window: a sequence number (0 = empty, odd while being
//!   written, even when settled), the window's id, where its pixels are,
//!   their size and stride, and a frame counter.
//! - Pixel data from `DATA_OFFSET`: BGRA rows, placed by the writer.
//!
//! The writer bumps a slot's sequence to odd, writes, then to even; the
//! reader copies and keeps the copy only if the sequence was even and
//! unchanged across it (a seqlock).

use std::sync::atomic::{fence, Ordering};

pub const SHM_SIZE: usize = 128 << 20;
pub const MAGIC: u32 = 0x5357_5747; // "GWWS"
pub const VERSION: u32 = 1;
pub const SLOTS: usize = 64;
pub const SLOT_TABLE: usize = 64;
pub const SLOT_SIZE: usize = 64;
pub const DATA_OFFSET: usize = 64 << 10;

const H_MAGIC: usize = 0;
const H_VERSION: usize = 4;
const H_SLOTS: usize = 8;
const H_DATA: usize = 12;
const H_WRITES: usize = 16;

const S_SEQ: usize = 0;
const S_WINDOW: usize = 8;
const S_OFFSET: usize = 16;
const S_WIDTH: usize = 24;
const S_HEIGHT: usize = 28;
const S_STRIDE: usize = 32;
const S_FRAME: usize = 40;

/// A view of the shared memory. Both ends use it through raw pointers: the
/// other side changes it under us, so every access is volatile.
#[derive(Clone, Copy)]
pub struct Surfaces {
    base: *mut u8,
    len: usize,
}

// SAFETY: plain shared memory; the protocol above keeps readers consistent.
unsafe impl Send for Surfaces {}
unsafe impl Sync for Surfaces {}

/// A settled picture of a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotInfo {
    pub slot: usize,
    pub seq: u64,
    pub window: u64,
    pub width: u32,
    pub height: u32,
    pub frame: u64,
}

impl Surfaces {
    /// # Safety
    /// `base` must point at `len` bytes of memory that stay mapped as long
    /// as this (and its copies) are used.
    pub unsafe fn new(base: *mut u8, len: usize) -> Self {
        Self { base, len }
    }

    fn rd64(&self, off: usize) -> u64 {
        // SAFETY: callers keep `off` inside the header and slot table.
        unsafe { std::ptr::read_volatile(self.base.add(off) as *const u64) }
    }
    fn rd32(&self, off: usize) -> u32 {
        // SAFETY: as above.
        unsafe { std::ptr::read_volatile(self.base.add(off) as *const u32) }
    }
    fn wr64(&self, off: usize, v: u64) {
        // SAFETY: as above.
        unsafe { std::ptr::write_volatile(self.base.add(off) as *mut u64, v) }
    }
    fn wr32(&self, off: usize, v: u32) {
        // SAFETY: as above.
        unsafe { std::ptr::write_volatile(self.base.add(off) as *mut u32, v) }
    }
    fn slot_at(slot: usize) -> usize {
        SLOT_TABLE + slot * SLOT_SIZE
    }

    // ---- writer (the Guest Tools) ----

    /// Set up an empty table.
    pub fn init(&self) {
        for i in 0..SLOTS {
            self.wr64(Self::slot_at(i) + S_SEQ, 0);
        }
        self.wr32(H_VERSION, VERSION);
        self.wr32(H_SLOTS, SLOTS as u32);
        self.wr32(H_DATA, DATA_OFFSET as u32);
        self.wr64(H_WRITES, 0);
        fence(Ordering::SeqCst);
        self.wr32(H_MAGIC, MAGIC);
    }

    pub fn data_len(&self) -> usize {
        self.len.saturating_sub(DATA_OFFSET)
    }

    /// Write a picture of `window` into `slot`, at `offset` in the data
    /// area (from `Allocator`). `row(y)` gives each row's BGRA pixels.
    pub fn write<'a>(&self, slot: usize, window: u64, offset: usize, width: u32, height: u32, mut row: impl FnMut(u32) -> &'a [u8]) {
        let s = Self::slot_at(slot);
        let stride = width as usize * 4;
        if slot >= SLOTS || DATA_OFFSET + offset + stride * height as usize > self.len {
            return;
        }
        let seq = self.rd64(s + S_SEQ);
        let writing = if seq % 2 == 0 { seq + 1 } else { seq + 2 };
        self.wr64(s + S_SEQ, writing);
        fence(Ordering::SeqCst);
        for y in 0..height {
            let src = row(y);
            let n = src.len().min(stride);
            // SAFETY: bounds checked above.
            unsafe {
                std::ptr::copy_nonoverlapping(src.as_ptr(), self.base.add(DATA_OFFSET + offset + y as usize * stride), n);
            }
        }
        self.wr64(s + S_WINDOW, window);
        self.wr64(s + S_OFFSET, offset as u64);
        self.wr32(s + S_WIDTH, width);
        self.wr32(s + S_HEIGHT, height);
        self.wr32(s + S_STRIDE, stride as u32);
        self.wr64(s + S_FRAME, self.rd64(s + S_FRAME).wrapping_add(1));
        fence(Ordering::SeqCst);
        self.wr64(s + S_SEQ, writing + 1);
        self.wr64(H_WRITES, self.rd64(H_WRITES).wrapping_add(1));
    }

    /// Empty a slot (its window has gone).
    pub fn clear(&self, slot: usize) {
        if slot < SLOTS {
            self.wr64(Self::slot_at(slot) + S_SEQ, 0);
            self.wr64(H_WRITES, self.rd64(H_WRITES).wrapping_add(1));
        }
    }

    // ---- reader (the Manager) ----

    pub fn ready(&self) -> bool {
        self.len >= DATA_OFFSET && self.rd32(H_MAGIC) == MAGIC && self.rd32(H_VERSION) == VERSION
    }

    /// Changes whenever any picture is written or a slot emptied.
    pub fn writes(&self) -> u64 {
        self.rd64(H_WRITES)
    }

    /// Settled slots, by window.
    pub fn slots(&self) -> Vec<SlotInfo> {
        if !self.ready() {
            return vec![];
        }
        let mut out = vec![];
        for i in 0..SLOTS {
            let s = Self::slot_at(i);
            let seq = self.rd64(s + S_SEQ);
            if seq == 0 || seq % 2 == 1 {
                continue;
            }
            fence(Ordering::SeqCst);
            let info = SlotInfo {
                slot: i,
                seq,
                window: self.rd64(s + S_WINDOW),
                width: self.rd32(s + S_WIDTH),
                height: self.rd32(s + S_HEIGHT),
                frame: self.rd64(s + S_FRAME),
            };
            fence(Ordering::SeqCst);
            if self.rd64(s + S_SEQ) == seq {
                out.push(info);
            }
        }
        out
    }

    /// Copy a slot's picture, handing each BGRA row to `row`. False if it
    /// changed meanwhile (try again next frame) or doesn't fit.
    pub fn read(&self, info: &SlotInfo, mut row: impl FnMut(u32, &[u8])) -> bool {
        let s = Self::slot_at(info.slot);
        if self.rd64(s + S_SEQ) != info.seq {
            return false;
        }
        fence(Ordering::SeqCst);
        let offset = self.rd64(s + S_OFFSET) as usize;
        let stride = self.rd32(s + S_STRIDE) as usize;
        let (w, h) = (info.width as usize, info.height as usize);
        if stride < w * 4 || DATA_OFFSET + offset + stride * h > self.len {
            return false;
        }
        let mut buf = vec![0u8; w * 4];
        for y in 0..h {
            // SAFETY: bounds checked above; the copy may tear, which the
            // sequence check below catches.
            unsafe {
                std::ptr::copy_nonoverlapping(self.base.add(DATA_OFFSET + offset + y * stride), buf.as_mut_ptr(), w * 4);
            }
            row(y as u32, &buf);
        }
        fence(Ordering::SeqCst);
        self.rd64(s + S_SEQ) == info.seq
    }
}

/// First-fit allocator for the data area (the writer's side).
#[derive(Debug)]
pub struct Allocator {
    /// Free ranges (offset, length), sorted and coalesced.
    free: Vec<(usize, usize)>,
}

impl Allocator {
    pub fn new(len: usize) -> Self {
        Self { free: vec![(0, len)] }
    }

    pub fn alloc(&mut self, len: usize) -> Option<usize> {
        let len = len.next_multiple_of(4096).max(4096);
        let i = self.free.iter().position(|(_, l)| *l >= len)?;
        let (off, l) = self.free[i];
        if l == len {
            self.free.remove(i);
        } else {
            self.free[i] = (off + len, l - len);
        }
        Some(off)
    }

    pub fn free(&mut self, off: usize, len: usize) {
        let len = len.next_multiple_of(4096).max(4096);
        let i = self.free.iter().position(|(o, _)| *o > off).unwrap_or(self.free.len());
        self.free.insert(i, (off, len));
        // Merge with neighbours.
        if i + 1 < self.free.len() && self.free[i].0 + self.free[i].1 == self.free[i + 1].0 {
            self.free[i].1 += self.free[i + 1].1;
            self.free.remove(i + 1);
        }
        if i > 0 && self.free[i - 1].0 + self.free[i - 1].1 == self.free[i].0 {
            self.free[i - 1].1 += self.free[i].1;
            self.free.remove(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocator_reuses_and_merges() {
        let mut a = Allocator::new(64 << 10);
        let x = a.alloc(10_000).unwrap();
        let y = a.alloc(4096).unwrap();
        let z = a.alloc(20_000).unwrap();
        assert_eq!((x, y, z), (0, 12288, 16384));
        assert!(a.alloc(64 << 10).is_none());
        a.free(y, 4096);
        a.free(x, 10_000);
        assert_eq!(a.alloc(16384), Some(0), "x and y merged");
        a.free(0, 16384);
        a.free(z, 20_000);
        assert_eq!(a.free, vec![(0, 64 << 10)]);
    }

    #[test]
    fn pictures_round_trip() {
        let mut mem = vec![0u64; (DATA_OFFSET + (1 << 20)) / 8];
        // SAFETY: the buffer outlives the view.
        let s = unsafe { Surfaces::new(mem.as_mut_ptr() as *mut u8, mem.len() * 8) };
        assert!(!s.ready());
        s.init();
        assert!(s.ready());
        assert!(s.slots().is_empty());
        let rows: Vec<Vec<u8>> = (0..3).map(|y| vec![y as u8; 2 * 4]).collect();
        s.write(5, 0xabc, 8192, 2, 3, |y| &rows[y as usize]);
        let slots = s.slots();
        assert_eq!(slots.len(), 1);
        let i = slots[0];
        assert_eq!((i.slot, i.window, i.width, i.height, i.frame), (5, 0xabc, 2, 3, 1));
        let mut got = vec![];
        assert!(s.read(&i, |y, r| got.push((y, r[0]))));
        assert_eq!(got, vec![(0, 0), (1, 1), (2, 2)]);
        // A newer write invalidates an old read.
        s.write(5, 0xabc, 8192, 2, 3, |y| &rows[y as usize]);
        assert!(!s.read(&i, |_, _| {}));
        s.clear(5);
        assert!(s.slots().is_empty());
    }
}
