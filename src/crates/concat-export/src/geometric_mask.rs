// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! CartCut-style clip-local geometric masks.
//!
//! The compositor samples a mask in layer UV space, so one modest,
//! aspect-correct alpha frame can serve every preview and export size.

use std::sync::Arc;

use concat_core::Frame;
use concat_project::model::{GeometricMask, GeometricMaskNode, GeometricMaskShape};
use tiny_skia::{FillRule, Mask, Path, PathBuilder, Transform};

const LONG_EDGE: u32 = 512;
const SHORT_EDGE_MIN: u32 = 64;

pub(crate) fn render(mask: &GeometricMask) -> Option<Arc<Frame>> {
    let mask = mask.clone().tidy();
    let (width, height) = raster_size(mask.box_aspect);
    let path = mask_path(&mask, width, height)?;
    let mut alpha = Mask::new(width, height)?;
    alpha.fill_path(&path, FillRule::EvenOdd, true, Transform::identity());

    let radius = (mask.feather * f64::from(width))
        .round()
        .clamp(0.0, f64::from(width.max(height))) as u32;
    blur_mask(&mut alpha, radius);
    if mask.invert {
        alpha.invert();
    }

    let mut rgba = Vec::with_capacity(Frame::byte_len(width, height));
    for value in alpha.data() {
        rgba.extend_from_slice(&[255, 255, 255, *value]);
    }
    Frame::from_rgba(width, height, rgba).map(Arc::new)
}

fn raster_size(aspect: f64) -> (u32, u32) {
    let aspect = if aspect.is_finite() {
        aspect.clamp(0.01, 100.0)
    } else {
        1.0
    };
    if aspect >= 1.0 {
        (
            LONG_EDGE,
            (f64::from(LONG_EDGE) / aspect)
                .round()
                .clamp(f64::from(SHORT_EDGE_MIN), f64::from(LONG_EDGE)) as u32,
        )
    } else {
        (
            (f64::from(LONG_EDGE) * aspect)
                .round()
                .clamp(f64::from(SHORT_EDGE_MIN), f64::from(LONG_EDGE)) as u32,
            LONG_EDGE,
        )
    }
}

fn mask_path(mask: &GeometricMask, width: u32, height: u32) -> Option<Path> {
    match mask.shape {
        GeometricMaskShape::Rectangle => {
            let points = [(-0.5, -0.5), (0.5, -0.5), (0.5, 0.5), (-0.5, 0.5)];
            rounded_polygon(mask, width, height, &points)
        }
        GeometricMaskShape::Star => {
            let mut points = Vec::with_capacity(10);
            for index in 0..10 {
                let angle =
                    -std::f64::consts::FRAC_PI_2 + f64::from(index) * std::f64::consts::PI / 5.0;
                let radius = if index % 2 == 0 { 0.5 } else { 0.225 };
                points.push((angle.cos() * radius, angle.sin() * radius));
            }
            rounded_polygon(mask, width, height, &points)
        }
        GeometricMaskShape::Heart => heart(mask, width, height),
        GeometricMaskShape::Pen => pen(mask, width, height),
    }
}

fn rounded_polygon(
    mask: &GeometricMask,
    width: u32,
    height: u32,
    unit: &[(f64, f64)],
) -> Option<Path> {
    let points: Vec<_> = unit
        .iter()
        .map(|&(x, y)| map_point(mask, width, height, (x, y)))
        .collect();
    if points.len() < 3 {
        return None;
    }
    let short = (mask.size[0] * f64::from(width))
        .abs()
        .min((mask.size[1] * f64::from(height)).abs()) as f32;
    let radius = mask.roundness as f32 * short * 0.5;
    let mut corners = Vec::with_capacity(points.len());
    for index in 0..points.len() {
        let previous = points[(index + points.len() - 1) % points.len()];
        let current = points[index];
        let next = points[(index + 1) % points.len()];
        let before = distance(previous, current);
        let after = distance(current, next);
        let trim = radius.min(before / 2.0).min(after / 2.0);
        corners.push((
            towards(current, previous, trim, before),
            current,
            towards(current, next, trim, after),
        ));
    }
    let mut path = PathBuilder::new();
    path.move_to(corners[0].0.0, corners[0].0.1);
    for (entry, corner, exit) in corners {
        path.line_to(entry.0, entry.1);
        if distance(entry, exit) < 0.001 {
            path.line_to(corner.0, corner.1);
        } else {
            path.quad_to(corner.0, corner.1, exit.0, exit.1);
        }
    }
    path.close();
    path.finish()
}

fn heart(mask: &GeometricMask, width: u32, height: u32) -> Option<Path> {
    let mut path = PathBuilder::new();
    let top = map_point(mask, width, height, (0.0, -0.28));
    path.move_to(top.0, top.1);
    cubic(
        &mut path,
        mask,
        width,
        height,
        ((0.22, -0.55), (0.55, -0.34), (0.48, -0.03)),
    );
    cubic(
        &mut path,
        mask,
        width,
        height,
        ((0.44, 0.18), (0.18, 0.40), (0.0, 0.5)),
    );
    cubic(
        &mut path,
        mask,
        width,
        height,
        ((-0.18, 0.40), (-0.44, 0.18), (-0.48, -0.03)),
    );
    cubic(
        &mut path,
        mask,
        width,
        height,
        ((-0.55, -0.34), (-0.22, -0.55), (0.0, -0.28)),
    );
    path.close();
    path.finish()
}

fn cubic(
    path: &mut PathBuilder,
    mask: &GeometricMask,
    width: u32,
    height: u32,
    points: ((f64, f64), (f64, f64), (f64, f64)),
) {
    let c1 = map_point(mask, width, height, points.0);
    let c2 = map_point(mask, width, height, points.1);
    let end = map_point(mask, width, height, points.2);
    path.cubic_to(c1.0, c1.1, c2.0, c2.1, end.0, end.1);
}

fn pen(mask: &GeometricMask, width: u32, height: u32) -> Option<Path> {
    if mask.path.len() < 3 {
        return None;
    }
    let mut path = PathBuilder::new();
    let first = map_node_point(mask, width, height, &mask.path[0]);
    path.move_to(first.0, first.1);
    for index in 0..mask.path.len() {
        let current = &mask.path[index];
        let next = &mask.path[(index + 1) % mask.path.len()];
        let end = map_node_point(mask, width, height, next);
        match (current.outgoing, next.incoming) {
            (None, None) => path.line_to(end.0, end.1),
            (outgoing, incoming) => {
                let c1 = map_point(
                    mask,
                    width,
                    height,
                    add(current.point, outgoing.unwrap_or([0.0, 0.0])),
                );
                let c2 = map_point(
                    mask,
                    width,
                    height,
                    add(next.point, incoming.unwrap_or([0.0, 0.0])),
                );
                path.cubic_to(c1.0, c1.1, c2.0, c2.1, end.0, end.1);
            }
        }
    }
    path.close();
    path.finish()
}

fn map_node_point(
    mask: &GeometricMask,
    width: u32,
    height: u32,
    node: &GeometricMaskNode,
) -> (f32, f32) {
    map_point(mask, width, height, (node.point[0], node.point[1]))
}

fn map_point(mask: &GeometricMask, width: u32, height: u32, point: (f64, f64)) -> (f32, f32) {
    let x = point.0 * mask.size[0] * f64::from(width);
    let y = point.1 * mask.size[1] * f64::from(height);
    let angle = mask.rotation.to_radians();
    let (sin, cos) = angle.sin_cos();
    (
        (mask.location[0] * f64::from(width) + x * cos - y * sin) as f32,
        (mask.location[1] * f64::from(height) + x * sin + y * cos) as f32,
    )
}

fn add(point: [f64; 2], offset: [f64; 2]) -> (f64, f64) {
    (point[0] + offset[0], point[1] + offset[1])
}

fn distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

fn towards(from: (f32, f32), to: (f32, f32), distance: f32, span: f32) -> (f32, f32) {
    if span <= f32::EPSILON {
        return from;
    }
    let amount = distance / span;
    (
        from.0 + (to.0 - from.0) * amount,
        from.1 + (to.1 - from.1) * amount,
    )
}

fn blur_mask(mask: &mut Mask, radius: u32) {
    if radius == 0 {
        return;
    }
    let width = mask.width() as usize;
    let height = mask.height() as usize;
    let radius = radius as usize;
    let mut source = mask.data().to_vec();
    let mut scratch = vec![0; source.len()];
    for _ in 0..3 {
        box_blur_horizontal(&source, &mut scratch, width, height, radius);
        box_blur_vertical(&scratch, &mut source, width, height, radius);
    }
    mask.data_mut().copy_from_slice(&source);
}

fn box_blur_horizontal(source: &[u8], out: &mut [u8], width: usize, height: usize, r: usize) {
    let divisor = (r * 2 + 1) as u32;
    for y in 0..height {
        let row = y * width;
        let mut sum: u32 = source[row..row + r.min(width - 1) + 1]
            .iter()
            .map(|value| u32::from(*value))
            .sum();
        for x in 0..width {
            out[row + x] = (sum / divisor) as u8;
            if x >= r {
                sum -= u32::from(source[row + x - r]);
            }
            if x + r + 1 < width {
                sum += u32::from(source[row + x + r + 1]);
            }
        }
    }
}

fn box_blur_vertical(source: &[u8], out: &mut [u8], width: usize, height: usize, r: usize) {
    let divisor = (r * 2 + 1) as u32;
    for x in 0..width {
        let mut sum: u32 = (0..=r.min(height - 1))
            .map(|y| u32::from(source[y * width + x]))
            .sum();
        for y in 0..height {
            out[y * width + x] = (sum / divisor) as u8;
            if y >= r {
                sum -= u32::from(source[(y - r) * width + x]);
            }
            if y + r + 1 < height {
                sum += u32::from(source[(y + r + 1) * width + x]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rectangle(invert: bool) -> GeometricMask {
        GeometricMask {
            shape: GeometricMaskShape::Rectangle,
            location: [0.5, 0.5],
            size: [0.5, 0.5],
            rotation: 0.0,
            feather: 0.0,
            roundness: 0.0,
            invert,
            box_aspect: 1.0,
            path: Vec::new(),
        }
    }

    fn alpha(frame: &Frame, x: u32, y: u32) -> u8 {
        frame.pixels()[((y * frame.width() + x) * 4 + 3) as usize]
    }

    #[test]
    fn rectangle_keeps_the_centre_and_drops_the_corner() {
        let frame = render(&rectangle(false)).unwrap();
        assert_eq!(alpha(&frame, 256, 256), 255);
        assert_eq!(alpha(&frame, 0, 0), 0);
    }

    #[test]
    fn inverted_rectangle_keeps_the_corner() {
        let frame = render(&rectangle(true)).unwrap();
        assert_eq!(alpha(&frame, 256, 256), 0);
        assert_eq!(alpha(&frame, 0, 0), 255);
    }
}
