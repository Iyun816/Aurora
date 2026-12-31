//! Where the edge of one body of liquid runs.
//!
//! Nothing is drawn between the two shapes. Each of them gives the space a pull that fades with
//! distance; the pulls add up, and the liquid is where they are strong enough together. A neck is
//! thin because the two pulls barely add up there, and it breaks by itself once the shapes are far
//! enough apart — no timer decides it.

use std::collections::{HashMap, HashSet};

/// Distance to a rounded rectangle; negative inside.
pub fn round_rect(x: f32, y: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let r = r.max(0.0).min(hw.min(hh));
    let (dx, dy) = ((x - cx).abs() - (hw - r), (y - cy).abs() - (hh - r));
    dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r
}

/// A rounded rectangle: middle, half sizes, corner.
#[derive(Clone, Copy, Debug)]
pub struct Box2 {
    pub c: (f32, f32),
    pub h: (f32, f32),
    pub r: f32,
}

impl Box2 {
    pub fn new(c: (f32, f32), h: (f32, f32), r: f32) -> Box2 {
        Box2 { c, h: (h.0.max(0.01), h.1.max(0.01)), r }
    }
    /// From the corner, size and corner radius of a rectangle.
    pub fn at(x: f32, y: f32, w: f32, h: f32, r: f32) -> Box2 {
        Box2::new((x + w / 2.0, y + h / 2.0), (w / 2.0, h / 2.0), r)
    }
    pub fn right(&self) -> f32 {
        self.c.0 + self.h.0
    }
    pub fn distance(&self, x: f32, y: f32) -> f32 {
        round_rect(x, y, self.c.0, self.c.1, self.h.0, self.h.1, self.r)
    }
    /// Flat distance between the two; zero once they touch.
    pub fn gap(&self, other: &Box2) -> f32 {
        let dx = (other.c.0 - self.c.0).abs() - (self.h.0 + other.h.0);
        let dy = (other.c.1 - self.c.1).abs() - (self.h.1 + other.h.1);
        dx.max(0.0).hypot(dy.max(0.0))
    }
}

/// One body of liquid out of two rounded rectangles.
pub struct Body {
    pub a: Box2,
    pub b: Box2,
    /// How far each pull reaches. The neck goes when the gap between them is this wide.
    pub reach: f32,
    /// A moment after the neck breaks: the field gives way by this much and the edges swell.
    pub swell: f32,
}

impl Body {
    /// Positive inside the liquid, negative outside; zero is the edge.
    pub fn field(&self, x: f32, y: f32) -> f32 {
        let reach = self.reach.max(0.5);
        // No ceiling: deep inside a shape the pull is well over one, which is what keeps the
        // inside of a single shape on the inside of the field.
        let pull = |b: &Box2| (1.0 - (b.distance(x, y) - self.swell) / reach).max(0.0);
        pull(&self.a) + pull(&self.b) - 1.0
    }

    /// The edge as closed rings of points, in the same space as the boxes.
    pub fn rings(&self, step: f32, bounds: (f32, f32, f32, f32)) -> Vec<Vec<(f32, f32)>> {
        let (x0, y0, w, h) = bounds;
        let step = step.max(0.5);
        let cols = ((w / step).ceil() as usize).max(1);
        let rows = ((h / step).ceil() as usize).max(1);
        let nx = cols + 1;
        let mut v = vec![0.0f32; nx * (rows + 1)];
        for j in 0..=rows {
            let y = y0 + j as f32 * step;
            for i in 0..=cols {
                v[j * nx + i] = self.field(x0 + i as f32 * step, y);
            }
        }
        let at = |i: usize, j: usize| v[j * nx + i];

        // A crossing point is kept by the grid line it lies on, so the two cells that share it
        // agree on exactly one point.
        let mut pts: HashMap<u64, (f32, f32)> = HashMap::new();
        let mut links: HashMap<u64, Vec<u64>> = HashMap::new();
        let across = |av: f32, bv: f32, a: (f32, f32), b: (f32, f32)| {
            let t = if (bv - av).abs() < 1e-9 { 0.5 } else { -av / (bv - av) };
            let t = t.clamp(0.0, 1.0);
            (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
        };

        for j in 0..rows {
            for i in 0..cols {
                let (va, vb, vc, vd) = (at(i, j), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1));
                let count = [va, vb, vc, vd].iter().filter(|v| **v > 0.0).count();
                if count == 0 || count == 4 {
                    continue;
                }
                let (gx, gy) = (x0 + i as f32 * step, y0 + j as f32 * step);
                // Top, right, bottom, left: ends and the two values they join.
                let sides = [
                    (gx, gy, gx + step, gy, va, vb),
                    (gx + step, gy, gx + step, gy + step, vb, vc),
                    (gx, gy + step, gx + step, gy + step, vd, vc),
                    (gx, gy, gx, gy + step, va, vd),
                ];
                let keys: [u64; 4] = [
                    ((j * nx + i) as u64) << 1,
                    (((j * nx + i + 1) as u64) << 1) | 1,
                    (((j + 1) * nx + i) as u64) << 1,
                    (((j * nx + i) as u64) << 1) | 1,
                ];
                let mut cut: Vec<u64> = Vec::with_capacity(4);
                for (k, s) in sides.iter().enumerate() {
                    if (s.4 > 0.0) != (s.5 > 0.0) {
                        pts.entry(keys[k]).or_insert_with(|| across(s.4, s.5, (s.0, s.1), (s.2, s.3)));
                        cut.push(keys[k]);
                    }
                }
                let pairs: &[(usize, usize)] = match cut.len() {
                    2 => &[(0, 1)],
                    // Two corners inside and two outside: which way the edge runs depends on the
                    // middle of the cell.
                    4 if (va + vb + vc + vd) / 4.0 > 0.0 => &[(0, 3), (1, 2)],
                    4 => &[(0, 1), (2, 3)],
                    _ => &[],
                };
                for (p, q) in pairs {
                    let (a, b) = (cut[*p], cut[*q]);
                    links.entry(a).or_default().push(b);
                    links.entry(b).or_default().push(a);
                }
            }
        }

        let mut rings = Vec::new();
        let mut seen: HashSet<u64> = HashSet::new();
        let mut starts: Vec<u64> = links.keys().copied().collect();
        starts.sort_unstable();
        for start in starts {
            if seen.contains(&start) {
                continue;
            }
            let mut ring = Vec::new();
            let mut cur = start;
            let mut prev: Option<u64> = None;
            loop {
                seen.insert(cur);
                if let Some(p) = pts.get(&cur) {
                    ring.push(*p);
                }
                let next = links.get(&cur).and_then(|l| {
                    l.iter().copied().find(|n| Some(*n) != prev && !seen.contains(n))
                });
                match next {
                    Some(n) => {
                        prev = Some(cur);
                        cur = n;
                    }
                    None => break,
                }
            }
            if ring.len() >= 3 {
                rings.push(ring);
            }
        }
        rings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(ring: &[(f32, f32)]) -> f32 {
        let mut s = 0.0;
        for i in 0..ring.len() {
            let (x0, y0) = ring[i];
            let (x1, y1) = ring[(i + 1) % ring.len()];
            s += x0 * y1 - x1 * y0;
        }
        (s / 2.0).abs()
    }

    #[test]
    fn one_box_gives_one_ring_near_its_own_area() {
        let a = Box2::at(0.0, 0.0, 100.0, 40.0, 20.0);
        let body = Body { a, b: Box2::at(400.0, 0.0, 40.0, 40.0, 20.0), reach: 10.0, swell: 0.0 };
        let rings = body.rings(1.0, (-20.0, -20.0, 160.0, 80.0));
        assert_eq!(rings.len(), 1);
        // A stadium 100 by 40 with 20 corners: the two ends are half discs.
        let expect = 60.0 * 40.0 + std::f32::consts::PI * 20.0 * 20.0;
        assert!((area(&rings[0]) - expect).abs() / expect < 0.05, "{}", area(&rings[0]));
    }

    #[test]
    fn far_apart_they_are_two() {
        let body = Body { a: Box2::at(0.0, 0.0, 40.0, 40.0, 20.0), b: Box2::at(200.0, 0.0, 40.0, 40.0, 20.0), reach: 20.0, swell: 0.0 };
        let rings = body.rings(1.0, (-20.0, -20.0, 280.0, 80.0));
        assert_eq!(rings.len(), 2);
    }

    #[test]
    fn a_gap_narrower_than_the_reach_holds_the_two_together() {
        // A gap of 10 against a reach of 20: one body, joined across the gap.
        let body = Body { a: Box2::at(0.0, 0.0, 40.0, 40.0, 20.0), b: Box2::at(50.0, 0.0, 40.0, 40.0, 20.0), reach: 20.0, swell: 0.0 };
        assert_eq!(body.rings(1.0, (-20.0, -20.0, 130.0, 80.0)).len(), 1);
        assert!(body.field(45.0, 20.0) > 0.0);
    }

    #[test]
    fn the_same_gap_breaks_once_the_reach_is_shorter_than_it() {
        let body = Body { a: Box2::at(0.0, 0.0, 40.0, 40.0, 20.0), b: Box2::at(50.0, 0.0, 40.0, 40.0, 20.0), reach: 8.0, swell: 0.0 };
        assert_eq!(body.rings(1.0, (-20.0, -20.0, 130.0, 80.0)).len(), 2);
        assert!(body.field(45.0, 20.0) < 0.0);
    }
}
