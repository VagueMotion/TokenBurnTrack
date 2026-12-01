use gpui::{PathBuilder, Pixels, Point, point, px};

pub type Segment = ((f32, f32), (f32, f32), (f32, f32));

fn slope(a: (f32, f32), b: (f32, f32)) -> f32 {
    let h = b.0 - a.0;
    if h == 0.0 { 0.0 } else { (b.1 - a.1) / h }
}

pub fn monotone_segments(pts: &[(f32, f32)]) -> Vec<Segment> {
    let n = pts.len();
    if n < 2 {
        return Vec::new();
    }
    let s: Vec<f32> = pts.windows(2).map(|w| slope(w[0], w[1])).collect();
    let mut m = vec![0.0f32; n];
    m[0] = s[0];
    m[n - 1] = s[n - 2];
    for k in 1..n - 1 {
        let (s0, s1) = (s[k - 1], s[k]);
        if s0 * s1 <= 0.0 {
            continue;
        }
        let h0 = pts[k].0 - pts[k - 1].0;
        let h1 = pts[k + 1].0 - pts[k].0;
        let p = (s0 * h1 + s1 * h0) / (h0 + h1);
        m[k] = s0.signum() * s0.abs().min(s1.abs()).min(0.5 * p.abs()) * 2.0;
    }
    pts.windows(2)
        .enumerate()
        .map(|(k, w)| {
            let (a, b) = (w[0], w[1]);
            let t = (b.0 - a.0) / 3.0;
            ((a.0 + t, a.1 + m[k] * t), (b.0 - t, b.1 - m[k + 1] * t), b)
        })
        .collect()
}

pub fn curve_through(builder: &mut PathBuilder, origin: Point<Pixels>, pts: &[(f32, f32)]) {
    let at = |(x, y): (f32, f32)| point(origin.x + px(x), origin.y + px(y));
    for (a, b, to) in monotone_segments(pts) {
        builder.cubic_bezier_to(at(to), at(a), at(b));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_stay_within_neighbouring_values() {
        let pts = [(0.0, 10.0), (10.0, 0.0), (20.0, 0.0), (30.0, 10.0)];
        let segs = monotone_segments(&pts);
        assert_eq!(segs.len(), 3);
        for (a, b, _) in &segs {
            assert!((0.0..=10.0).contains(&a.1));
            assert!((0.0..=10.0).contains(&b.1));
        }
        assert_eq!(segs[1].0.1, 0.0);
        assert_eq!(segs[1].1.1, 0.0);
    }

    #[test]
    fn straight_line_stays_straight() {
        let segs = monotone_segments(&[(0.0, 0.0), (3.0, 3.0), (6.0, 6.0)]);
        assert_eq!(segs[0], ((1.0, 1.0), (2.0, 2.0), (3.0, 3.0)));
    }
}
