#![forbid(unsafe_code)]

//! One pressure ribbon per stroke. No series of overlapping translucent stamps.
use crate::model::{Point, PointSpan, Stroke, Tool};
use std::ops::RangeInclusive;
#[derive(Clone, Copy, Debug)]
pub struct Vertex {
    pub xy: [f32; 2],
    pub coverage: f32,
}
#[derive(Default, Debug)]
pub struct Mesh {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
}
fn add(m: &mut Mesh, p: [f32; 2], coverage: f32) -> u32 {
    let i = m.vertices.len() as u32;
    m.vertices.push(Vertex { xy: p, coverage });
    i
}
fn tri(m: &mut Mesh, a: u32, b: u32, c: u32) {
    m.indices.extend([a, b, c])
}
fn fan(m: &mut Mesh, p: Point, r: f32, arc: [f32; 2], n: u32, aa: f32, alpha: f32) {
    let stride = if aa > 0. { 2 } else { 1 };
    m.vertices.reserve(1 + ((n + 1) * stride) as usize);
    m.indices.reserve((n * (stride * 6 - 3)) as usize);
    let center = add(m, [p.x, p.y], alpha);
    let base = m.vertices.len() as u32;
    for i in 0..=n {
        let angle = arc[0] + i as f32 / n as f32 * arc[1];
        let (sin, cos) = angle.sin_cos();
        let point = |radius| [p.x + radius * cos, p.y + radius * sin];
        add(m, point(r), alpha);
        if aa > 0. {
            add(m, point(r + aa), 0.);
        }
    }
    for i in 0..n {
        let a = base + i * stride;
        let b = a + stride;
        tri(m, center, a, b);
        if aa > 0. {
            tri(m, a, a + 1, b + 1);
            tri(m, a, b + 1, b);
        }
    }
}
fn ribbon(m: &mut Mesh, p: &[Point], range: RangeInclusive<usize>, stroke: &Stroke, aa: f32) {
    let coverage = |p: Point| {
        if stroke.tool == Tool::Laser {
            p.pressure
        } else {
            1.
        }
    };
    if p.len() == 1 {
        fan(
            m,
            p[0],
            stroke.radius(p[0]),
            [0., std::f32::consts::TAU],
            32,
            aa,
            coverage(p[0]),
        );
        return;
    }
    if p.is_empty() {
        return;
    }
    let base = m.vertices.len() as u32;
    let stride = if aa > 0. { 4 } else { 2 };
    let (first, last) = (*range.start(), *range.end());
    let segments = last - first;
    let caps = usize::from(first == 0) + usize::from(last + 1 == p.len());
    let cap_stride = if aa > 0. { 2 } else { 1 };
    // Reserve the complete ribbon and its end caps together instead of
    // growing the two buffers repeatedly during mesh construction.
    m.vertices
        .reserve((segments + 1) * stride as usize + caps * (1 + 17 * cap_stride));
    m.indices
        .reserve(segments * (stride as usize - 1) * 6 + caps * 16 * (cap_stride * 6 - 3));
    let direction = |a: Point, b: Point| {
        let length = a.dist(b).max(1e-6);
        [(b.x - a.x) / length, (b.y - a.y) / length]
    };
    let mut d0 = if first == 0 {
        [0.; 2]
    } else {
        direction(p[first - 1], p[first])
    };
    for i in range {
        let q = p[i];
        let d1 = p.get(i + 1).map_or([0.; 2], |&next| direction(q, next));
        let (normal, factor) = if i == 0 {
            ([-d1[1], d1[0]], 1.)
        } else if i == p.len() - 1 {
            ([-d0[1], d0[0]], 1.)
        } else {
            let n = [-d0[1] - d1[1], d0[0] + d1[0]];
            let l = n[0].hypot(n[1]);
            if l < 1e-5 {
                ([-d1[1], d1[0]], 1.)
            } else {
                let n = [n[0] / l, n[1] / l];
                let dot = (n[0] * -d1[1] + n[1] * d1[0]).abs().max(0.5);
                (n, 1. / dot)
            }
        };
        d0 = d1;
        let r = stroke.radius(q) * factor;
        let alpha = coverage(q);
        let lanes = [(r + aa, 0.), (r, alpha), (-r, alpha), (-r - aa, 0.)];
        let lanes = if aa > 0. { &lanes[..] } else { &lanes[1..3] };
        for &(distance, alpha) in lanes {
            add(
                m,
                [q.x + normal[0] * distance, q.y + normal[1] * distance],
                alpha,
            );
        }
        if i > first {
            let a = base + ((i - first) as u32 - 1) * stride;
            let b = a + stride;
            for j in 0..stride - 1 {
                tri(m, a + j, b + j, a + j + 1);
                tri(m, a + j + 1, b + j, b + j + 1);
            }
        }
    }
    let a = p[0];
    let b = p[1];
    let end = p[p.len() - 1];
    let prev = p[p.len() - 2];
    if first == 0 {
        fan(
            m,
            a,
            stroke.radius(a),
            [
                (b.y - a.y).atan2(b.x - a.x) + std::f32::consts::FRAC_PI_2,
                std::f32::consts::PI,
            ],
            16,
            aa,
            coverage(a),
        );
    }
    if last + 1 == p.len() {
        fan(
            m,
            end,
            stroke.radius(end),
            [
                (end.y - prev.y).atan2(end.x - prev.x) - std::f32::consts::FRAC_PI_2,
                std::f32::consts::PI,
            ],
            16,
            aa,
            coverage(end),
        );
    }
}
pub fn mesh(stroke: &Stroke, aa: f32) -> Mesh {
    let mut m = Mesh::default();
    let mut samples = Vec::new();
    let mut outline = [Point::EMPTY; Stroke::OUTLINE_POINTS];
    prepare_samples(
        stroke,
        PointSpan::new(stroke.polyline(&mut outline)),
        true,
        &mut samples,
    );
    m.update(
        stroke,
        &samples,
        0..=samples.len().saturating_sub(1),
        aa,
        true,
    );
    m
}

pub fn paper_density(x: i32, y: i32) -> f32 {
    let mut hash = (x as u32).wrapping_mul(0x45d9f3b) ^ (y as u32).wrapping_mul(0x119de1f3);
    hash ^= hash >> 16;
    0.32 + 0.68 * (hash & 255) as f32 / 255.0
}

fn append_distinct(points: &mut Vec<Point>, p: Point, stroke: &Stroke) {
    if let Some(prev) = points.last_mut()
        && prev.distance_within(p, Point::MERGE_DISTANCE).is_some()
    {
        prev.merge_sample(p, stroke.pressure_enabled, stroke.tool == Tool::Pencil);
    } else {
        points.push(p);
    }
}

pub fn prepare_samples(
    stroke: &Stroke,
    points: PointSpan<'_>,
    vertex_grain: bool,
    samples: &mut Vec<Point>,
) {
    samples.clear();
    let count = points.len();
    let mut points = points.iter();
    if vertex_grain && stroke.tool == Tool::Pencil && count > 1 {
        // Preserve grain in SVG and on renderers without a repeating
        // texture. Limit subdivisions while retaining the whole path.
        let max_steps = (100_000 / count).clamp(1, 32);
        let Some(mut previous) = points.next() else {
            return;
        };
        samples.push(previous);
        for point in points {
            let steps = ((previous.dist(point) / 2.0).ceil() as usize).clamp(1, max_steps);
            for i in 1..=steps {
                append_distinct(
                    samples,
                    previous.interpolate(point, i as f32 / steps as f32),
                    stroke,
                );
            }
            previous = point;
        }
    } else {
        for point in points {
            append_distinct(samples, point, stroke);
        }
    }
}

/// Join consecutive visible segments in draw order. A zero skip means the
/// segment is visible; a positive skip can exclude a whole indexed block.
pub fn mesh_ranges(
    sample_count: usize,
    chunk: usize,
    skip: Option<impl Fn(usize) -> usize>,
) -> impl Iterator<Item = RangeInclusive<usize>> {
    let end = sample_count.saturating_sub(1);
    let mut first = 0usize;
    let mut dot = sample_count == 1;
    std::iter::from_fn(move || {
        if std::mem::take(&mut dot) {
            return Some(0..=0);
        }
        let Some(skip) = &skip else {
            let start = first;
            first = first.saturating_add(chunk).min(end);
            return (first > start).then_some(start..=first);
        };
        while first < end {
            let count = skip(first);
            if count == 0 {
                break;
            }
            first = (first + count).min(end);
        }
        let start = first;
        // The initial segment was already accepted by the preceding scan.
        if first < end && chunk != 0 {
            first += 1;
            while first < end && first - start < chunk && skip(first) == 0 {
                first += 1;
            }
        }
        (first > start).then_some(start..=first)
    })
}

impl Mesh {
    pub fn update(
        &mut self,
        stroke: &Stroke,
        samples: &[Point],
        range: RangeInclusive<usize>,
        aa: f32,
        vertex_grain: bool,
    ) {
        self.vertices.clear();
        self.indices.clear();
        let end = *range.end() + 1 == samples.len();
        ribbon(self, samples, range, stroke, aa);
        if vertex_grain && stroke.tool == Tool::Pencil {
            for vertex in &mut self.vertices {
                if vertex.coverage != 0. {
                    vertex.coverage *=
                        paper_density(vertex.xy[0].floor() as i32, vertex.xy[1].floor() as i32);
                }
            }
        }
        if end && let Some(points) = stroke.arrow_head() {
            let head = Stroke {
                pressure_enabled: false,
                points: Vec::new(),
                ..*stroke
            };
            let mut samples = points;
            let mut count = 1;
            for point in points.into_iter().skip(1) {
                if samples[count - 1].dist(point) > 0.05 {
                    samples[count] = point;
                    count += 1;
                }
            }
            ribbon(self, &samples[..count], 0..=count - 1, &head, aa);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::InkColor;
    #[test]
    fn mesh_ranges_preserve_visible_segments_and_batch_boundaries() {
        let skip = |segment| if segment == 2 { 3 } else { 0 };
        assert_eq!(
            mesh_ranges(9, 2, Some(skip)).collect::<Vec<_>>(),
            [0..=2, 5..=7, 7..=8]
        );
        let mut dot = mesh_ranges(1, 2, Some(skip));
        assert_eq!(dot.next(), Some(0..=0));
        assert!(dot.next().is_none());
        assert!(mesh_ranges(0, 2, Some(skip)).next().is_none());
    }

    #[test]
    fn batching_ribbons_preserves_the_join_and_emits_caps_once() {
        let stroke = Stroke {
            tool: Tool::Pen,
            color: InkColor::default(),
            width: 8.,
            opacity: 0.5,
            pressure_curve: 1.,
            pressure_enabled: true,
            points: vec![
                Point::new(0., 0., 0.3, [0.; 2]),
                Point::new(40., 40., 0.7, [0.; 2]),
                Point::new(80., 20., 1., [0.; 2]),
            ],
        };
        let mut a = Mesh::default();
        let mut b = Mesh::default();
        a.update(&stroke, &stroke.points, 0..=1, 0.8, false);
        b.update(&stroke, &stroke.points, 1..=2, 0.8, false);
        for (left, right) in a.vertices[4..8].iter().zip(&b.vertices[..4]) {
            assert_eq!(left.xy, right.xy);
            assert_eq!(left.coverage, right.coverage);
        }
        assert_eq!(
            a.indices.len() + b.indices.len(),
            mesh(&stroke, 0.8).indices.len()
        );
    }

    #[test]
    fn degenerate_and_pressure_meshes_are_finite() {
        let mut s = Stroke {
            tool: Tool::Pen,
            color: InkColor::default(),
            width: 10.,
            opacity: 0.3,
            pressure_curve: 1.,
            pressure_enabled: true,
            points: vec![],
        };
        for p in [
            Point::new(0., 0., 0., [0.; 2]),
            Point::new(0., 0., 1., [0.; 2]),
            Point::new(100., 1., 1., [0.; 2]),
            Point::new(0., 0., 0.5, [0.; 2]),
        ] {
            s.points.push(p);
            let m = mesh(&s, 0.75);
            assert!(
                m.vertices
                    .iter()
                    .all(|v| v.xy.iter().all(|v| v.is_finite()))
            );
            assert!(m.indices.iter().all(|i| (*i as usize) < m.vertices.len()));
        }
    }
    #[test]
    fn overlapping_pencil_samples_keep_pressure_and_tilt() {
        let stroke = Stroke {
            tool: Tool::Pencil,
            color: InkColor::default(),
            width: 8.,
            opacity: 0.68,
            pressure_curve: 1.,
            pressure_enabled: true,
            points: vec![
                Point::new(10., 10., 0.02, [0.; 2]),
                Point::new(10., 10., 0.8, [0.; 2]),
                Point::new(10., 10., 0.3, [70., 0.]),
            ],
        };
        let mut samples = Vec::new();
        for vertex_grain in [false, true] {
            prepare_samples(
                &stroke,
                PointSpan::new(&stroke.points),
                vertex_grain,
                &mut samples,
            );
            assert_eq!(samples.len(), 1);
            assert_eq!(samples[0].pressure, 0.8);
            assert_eq!(samples[0].tilt, [70., 0.]);
        }
    }
    #[test]
    fn pencil_density_is_stable_and_tilt_changes_its_width() -> Result<(), serde_json::Error> {
        let mut stroke = Stroke {
            tool: Tool::Pencil,
            color: InkColor::default(),
            width: 8.0,
            opacity: 0.68,
            pressure_curve: 1.0,
            pressure_enabled: true,
            points: vec![
                Point::new(10.0, 10.0, 0.2, [0.; 2]),
                Point::new(70.0, 40.0, 0.9, [60.0, 0.0]),
            ],
        };
        let a = mesh(&stroke, 0.5);
        let b = mesh(&stroke, 0.5);
        assert_eq!(a.indices, b.indices);
        assert!(
            a.vertices
                .iter()
                .zip(&b.vertices)
                .all(|(a, b)| a.coverage == b.coverage && a.xy == b.xy)
        );
        assert!(
            a.vertices
                .iter()
                .any(|v| v.coverage > 0.0 && v.coverage < 0.9)
        );
        let tilted = stroke.radius(stroke.points[1]);
        stroke.points[1].tilt = [0.; 2];
        assert!(tilted > stroke.radius(stroke.points[1]));
        assert!(
            a.vertices
                .iter()
                .all(|v| v.coverage.is_finite() && (0.0..=1.0).contains(&v.coverage))
        );
        let encoded = serde_json::to_string(&stroke)?;
        let decoded: Stroke = serde_json::from_str(&encoded)?;
        assert_eq!(decoded.tool, Tool::Pencil);
        Ok(())
    }
}
