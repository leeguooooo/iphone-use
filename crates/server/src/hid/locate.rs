//! Find the AssistiveTouch pointer in screenshots.
//!
//! Ported from ESP32 iPhone Agent (cli/internal/pointer/vision.go),
//! Copyright (c) 2026 Henry Yuan, MIT License — see LICENSE-esp32-iphone-agent
//! in this directory. https://github.com/onehumanbeing/esp32-iphone-agent

/// A grayscale frame (PIL "L" weights), row-major.
#[derive(Clone)]
pub struct Gray {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Gray {
    pub fn from_rgba(width: u32, height: u32, rgba: &[u8]) -> Gray {
        let px = rgba
            .chunks_exact(4)
            .map(|p| {
                ((u32::from(p[0]) * 299 + u32::from(p[1]) * 587 + u32::from(p[2]) * 114 + 500)
                    / 1000) as u8
            })
            .collect();
        Gray {
            w: width as usize,
            h: height as usize,
            px,
        }
    }

    fn same_size(&self, other: &Gray) -> bool {
        self.w == other.w && self.h == other.h && self.px.len() == other.px.len()
    }
}

/// A screen position as fractions (0..1, origin top-left).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Point {
        Point { x, y }
    }
}

/// Luminance change that counts as the pointer having moved.
const CHANGE: i32 = 30;

/// Find the pointer in `before`, given it moved right by `shift` (fraction of
/// the width; negative: left) in `after` and, when `back` is given, moved
/// back where it was.
///
/// Only the pointer moved, so the changed pixels within `reach` of `near` are
/// the pointer at both spots; their centroid sits `shift / 2` right of the
/// first one. With `back`, only pixels that changed there and back count, so a
/// clock's second hand or an animation elsewhere is not taken for the pointer.
pub fn locate_back(
    before: &Gray,
    after: &Gray,
    back: Option<&Gray>,
    near: Point,
    shift: f64,
    reach: Point,
) -> Option<Point> {
    if !before.same_size(after) {
        return None;
    }
    let back = back.filter(|c| c.same_size(before));
    let (w, h) = (before.w, before.h);
    let (fw, fh) = (w as f64, h as f64);
    let left = ((near.x - reach.x) * fw).max(0.0) as usize;
    let top = (((near.y - reach.y) * fh) as i64)
        .max((0.05 * fh) as i64)
        .max(0) as usize; // skip the status bar
    let right = (((near.x + reach.x) * fw) as usize).min(w);
    let bottom = (((near.y + reach.y) * fh) as usize).min(h);
    if right <= left || bottom <= top {
        return None;
    }
    let mut pts = Vec::new();
    for y in top..bottom {
        for x in left..right {
            let i = y * w + x;
            let (a, b) = (i32::from(before.px[i]), i32::from(after.px[i]));
            if (a - b).abs() <= CHANGE {
                continue;
            }
            if let Some(c) = back {
                let c = i32::from(c.px[i]);
                if (c - b).abs() <= CHANGE {
                    continue; // not moved back
                }
                if (c - a).abs() > CHANGE {
                    continue; // changed on its own
                }
            }
            pts.push((x, y));
        }
    }
    let spots = blobs(&pts, (w / 80).max(4));
    let Some(first) = spots.first() else {
        return None;
    };
    let area = (right - left) * (bottom - top);
    if first.len() < 15 || first.len() > area / 4 {
        return None; // nothing moved, or more than a pointer
    }
    // A nudge longer than the pointer is wide leaves two separate spots of
    // about the same size: the one the nudge moved away from (left for a
    // nudge to the right) is where the pointer was. A shorter nudge leaves
    // one merged spot whose centre is `shift / 2` along the nudge from it.
    let (spot, back_by) = match spots.get(1) {
        Some(second) if second.len() * 5 >= first.len() * 2 => {
            let second_first = (centroid(second).0 < centroid(first).0) == (shift >= 0.0);
            (if second_first { second } else { first }, 0.0)
        }
        _ => (first, shift / 2.0),
    };
    let (mut min_x, mut max_x, mut min_y, mut max_y) = (w, 0, h, 0);
    for &(x, y) in spot {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    if (max_x - min_x) as f64 > 0.15 * fw || (max_y - min_y) as f64 > 0.07 * fh {
        return None; // not one compact spot
    }
    let (cx, cy) = centroid(spot);
    Some(Point::new(cx / fw - back_by, cy / fh))
}

fn centroid(pts: &[(usize, usize)]) -> (f64, f64) {
    let n = pts.len().max(1) as f64;
    let sx: usize = pts.iter().map(|p| p.0).sum();
    let sy: usize = pts.iter().map(|p| p.1).sum();
    (sx as f64 / n, sy as f64 / n)
}

/// The changed pixels grouped into spots, largest first: pixels in cells of
/// size `cell`, cells touching (8-way) form one spot. The pointer is a filled
/// disc; a clock's hand or a badge elsewhere is a separate, thinner one.
fn blobs(pts: &[(usize, usize)], cell: usize) -> Vec<Vec<(usize, usize)>> {
    use std::collections::{HashMap, HashSet};
    let mut cells: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
    for (i, &(x, y)) in pts.iter().enumerate() {
        cells.entry((x / cell, y / cell)).or_default().push(i);
    }
    let mut seen = HashSet::new();
    let mut found: Vec<Vec<usize>> = Vec::new();
    let mut keys: Vec<_> = cells.keys().copied().collect();
    keys.sort_unstable();
    for k in keys {
        if !seen.insert(k) {
            continue;
        }
        let mut blob = Vec::new();
        let mut stack = vec![k];
        while let Some(q) = stack.pop() {
            blob.extend_from_slice(&cells[&q]);
            for dy in -1i64..=1 {
                for dx in -1i64..=1 {
                    let (nx, ny) = (q.0 as i64 + dx, q.1 as i64 + dy);
                    if nx < 0 || ny < 0 {
                        continue;
                    }
                    let nb = (nx as usize, ny as usize);
                    if cells.contains_key(&nb) && seen.insert(nb) {
                        stack.push(nb);
                    }
                }
            }
        }
        found.push(blob);
    }
    found.sort_by(|a, b| b.len().cmp(&a.len()));
    found
        .into_iter()
        .map(|blob| blob.into_iter().map(|i| pts[i]).collect())
        .collect()
}

/// More than `frac` of a coarse grid of pixels differ clearly: a new screen,
/// not a moved pointer or a ticking clock.
pub fn changed(a: &Gray, b: &Gray, frac: f64) -> bool {
    if !a.same_size(b) {
        return true;
    }
    const GRID: usize = 64;
    let mut diff = 0;
    for gy in 0..GRID {
        for gx in 0..GRID {
            let i = (gy * a.h / GRID) * a.w + gx * a.w / GRID;
            if (i32::from(a.px[i]) - i32::from(b.px[i])).abs() > 24 {
                diff += 1;
            }
        }
    }
    diff as f64 > frac * (GRID * GRID) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: usize, h: usize, discs: &[(f64, f64)]) -> Gray {
        let mut px = vec![240u8; w * h];
        for &(cx, cy) in discs {
            for y in 0..h {
                for x in 0..w {
                    if ((x as f64 - cx).powi(2) + (y as f64 - cy).powi(2)).sqrt() <= 7.0 {
                        px[y * w + x] = 140;
                    }
                }
            }
        }
        Gray { w, h, px }
    }

    #[test]
    fn finds_the_pointer_from_a_small_nudge() {
        // 400×800 frame, pointer at (100, 400) nudged right by 4 px.
        let before = frame(400, 800, &[(100.0, 400.0)]);
        let after = frame(400, 800, &[(104.0, 400.0)]);
        let p = locate_back(
            &before,
            &after,
            Some(&before.clone()),
            Point::new(0.5, 0.5),
            4.0 / 400.0,
            Point::new(0.5, 0.5),
        )
        .expect("pointer");
        assert!(
            (p.x - 100.0 / 400.0).abs() < 0.005 && (p.y - 0.5).abs() < 0.005,
            "{p:?}"
        );
    }

    #[test]
    fn finds_the_pointer_from_a_nudge_longer_than_it_is_wide() {
        // On an ESP32 over BLE a 12-unit nudge is a fifth of the width: two
        // separate spots, the pointer was at the left one.
        let before = frame(400, 800, &[(100.0, 400.0)]);
        let after = frame(400, 800, &[(180.0, 400.0)]);
        let p = locate_back(
            &before,
            &after,
            Some(&before.clone()),
            Point::new(0.5, 0.5),
            0.025,
            Point::new(0.5, 0.5),
        )
        .expect("pointer");
        assert!(
            (p.x - 100.0 / 400.0).abs() < 0.005 && (p.y - 0.5).abs() < 0.005,
            "{p:?}"
        );
    }

    #[test]
    fn a_nudge_to_the_left_leaves_the_pointer_at_the_right_spot() {
        // Near the right edge the nudge goes left: the pointer was at the
        // right one of the two spots.
        let before = frame(400, 800, &[(360.0, 400.0)]);
        let after = frame(400, 800, &[(280.0, 400.0)]);
        let p = locate_back(
            &before,
            &after,
            None,
            Point::new(0.9, 0.5),
            -0.2,
            Point::new(0.32, 0.08),
        )
        .expect("pointer");
        assert!(
            (p.x - 360.0 / 400.0).abs() < 0.005 && (p.y - 0.5).abs() < 0.005,
            "{p:?}"
        );
    }

    #[test]
    fn a_change_that_does_not_move_back_is_not_the_pointer() {
        let before = frame(400, 800, &[]);
        let after = frame(400, 800, &[(200.0, 300.0)]);
        // `back` still shows the new spot: it changed on its own.
        assert!(locate_back(
            &before,
            &after,
            Some(&after.clone()),
            Point::new(0.5, 0.5),
            0.01,
            Point::new(0.5, 0.5)
        )
        .is_none());
    }

    #[test]
    fn a_new_screen_is_a_change_a_pointer_is_not() {
        let a = frame(400, 800, &[(100.0, 100.0)]);
        let b = frame(400, 800, &[(140.0, 100.0)]);
        assert!(!changed(&a, &b, 0.05));
        let dark = Gray {
            w: 400,
            h: 800,
            px: vec![10; 400 * 800],
        };
        assert!(changed(&a, &dark, 0.05));
    }
}
