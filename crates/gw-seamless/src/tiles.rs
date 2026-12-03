//! Window pictures as tiles: what changed since the last frame, compressed.
//!
//! Pictures are BGRA, `width * 4` bytes a row. A picture is cut into
//! `TILE`-pixel squares; only squares that differ from the previous frame
//! are sent, each LZ4-compressed (window contents compress very well).

use crate::protocol::Tile;

pub const TILE: u32 = 64;

/// The tiles of `cur` that differ from `prev` (all of them without a
/// previous frame, or if its size differs).
pub fn diff(prev: Option<&[u8]>, cur: &[u8], width: u32, height: u32) -> Vec<Tile> {
    let stride = width as usize * 4;
    let prev = prev.filter(|p| p.len() == cur.len());
    let mut out = vec![];
    let mut buf = Vec::new();
    let mut y = 0;
    while y < height {
        let h = TILE.min(height - y);
        let mut x = 0;
        while x < width {
            let w = TILE.min(width - x);
            let rows = (y..y + h).map(|r| r as usize * stride + x as usize * 4..r as usize * stride + (x + w) as usize * 4);
            let changed = match prev {
                None => true,
                Some(p) => rows.clone().any(|r| p[r.clone()] != cur[r]),
            };
            if changed {
                buf.clear();
                for r in rows {
                    buf.extend_from_slice(&cur[r]);
                }
                out.push(Tile { x: x as u16, y: y as u16, w: w as u16, h: h as u16, lz4: lz4_flex::compress_prepend_size(&buf) });
            }
            x += TILE;
        }
        y += TILE;
    }
    out
}

/// Draw `tiles` into `img` (`width * height` BGRA). False if any didn't fit.
/// The largest window picture we'll take (each side, in pixels): beyond any
/// screen, and within what graphics cards take as one texture.
pub const MAX_SIDE: u32 = 8192;

pub fn apply(img: &mut [u8], width: u32, height: u32, tiles: &[Tile]) -> bool {
    if width > MAX_SIDE || height > MAX_SIDE {
        return false;
    }
    let stride = width as usize * 4;
    if img.len() != stride * height as usize {
        return false;
    }
    for t in tiles {
        let (x, y, w, h) = (t.x as u32, t.y as u32, t.w as u32, t.h as u32);
        if x + w > width || y + h > height {
            return false;
        }
        // The size the guest claims comes first: check it before making
        // room (or a few bytes could ask for gigabytes).
        let row = w as usize * 4;
        let want = row * h as usize;
        if t.lz4.len() < 4 || u32::from_le_bytes(t.lz4[..4].try_into().unwrap()) as usize != want {
            return false;
        }
        let mut px = vec![0u8; want];
        match lz4_flex::decompress_into(&t.lz4[4..], &mut px) {
            Ok(n) if n == want => {}
            _ => return false,
        }
        for r in 0..h as usize {
            let dst = (y as usize + r) * stride + x as usize * 4;
            img[dst..dst + row].copy_from_slice(&px[r * row..(r + 1) * row]);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(w: u32, h: u32, seed: u8) -> Vec<u8> {
        (0..w * h * 4).map(|i| (i as u8).wrapping_mul(seed)).collect()
    }

    #[test]
    fn a_tile_claiming_to_be_huge_is_refused_before_making_room() {
        let mut img = vec![0u8; 64 * 64 * 4];
        // 4 GB claimed, a few bytes sent.
        let mut lz4 = u32::MAX.to_le_bytes().to_vec();
        lz4.extend([0x10, 0x00]);
        let bomb = Tile { x: 0, y: 0, w: 64, h: 64, lz4 };
        assert!(!apply(&mut img, 64, 64, &[bomb]));
        // The right size claimed, too little data.
        let mut lz4 = ((64 * 64 * 4) as u32).to_le_bytes().to_vec();
        lz4.extend([0x10, 0x00]);
        assert!(!apply(&mut img, 64, 64, &[Tile { x: 0, y: 0, w: 64, h: 64, lz4 }]));
        // Too big a picture at all.
        assert!(!apply(&mut [], MAX_SIDE + 1, 1, &[]));
    }

    #[test]
    fn only_changed_tiles_go_and_round_trip() {
        let (w, h) = (150, 70); // tiles at the edges are partial
        let a = picture(w, h, 3);
        let all = diff(None, &a, w, h);
        assert_eq!(all.len(), 3 * 2);
        let mut img = vec![0u8; a.len()];
        assert!(apply(&mut img, w, h, &all));
        assert_eq!(img, a);
        let mut b = a.clone();
        let at = (65 * w as usize + 130) * 4; // row 65, column 130: the last tile
        b[at] ^= 0xff;
        let some = diff(Some(&a), &b, w, h);
        assert_eq!(some.len(), 1);
        assert_eq!((some[0].x, some[0].y, some[0].w, some[0].h), (128, 64, 22, 6));
        assert!(apply(&mut img, w, h, &some));
        assert_eq!(img, b);
        assert!(diff(Some(&b), &b, w, h).is_empty());
    }

    #[test]
    fn plain_areas_compress_well() {
        let (w, h) = (640, 480);
        let white = vec![0xffu8; (w * h * 4) as usize];
        let bytes: usize = diff(None, &white, w, h).iter().map(|t| t.lz4.len()).sum();
        assert!(bytes < white.len() / 50, "{bytes} bytes for {}", white.len());
    }

    #[test]
    fn bad_tiles_are_refused() {
        let mut img = vec![0u8; 16 * 16 * 4];
        let t = Tile { x: 10, y: 10, w: 10, h: 10, lz4: lz4_flex::compress_prepend_size(&[0u8; 400]) };
        assert!(!apply(&mut img, 16, 16, &[t]));
    }
}
