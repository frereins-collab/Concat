// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! Generated vector shapes as frame-sized transparent pictures.
//!
//! A shape's authored size is a fraction of the output frame. It is painted
//! in the centre here; the ordinary clip transform moves, scales and rotates
//! the resulting still in the same compositor path as footage and titles.

use concat_project::model::{
    ShapeGeometry, ShapeKind, ShapeShadow, ShapeStroke, ShapeStrokeAlign, ShapeStyle,
};
use tiny_skia::{Color, FillRule, Mask, Paint, Path, PathBuilder, Pixmap, Rect, Stroke, Transform};

/// A shape encoded for the still-image decoder.
#[derive(Clone, Debug)]
pub struct Rendered {
    /// PNG bytes of a frame-sized transparent picture.
    pub png: Vec<u8>,
    /// Canvas width.
    pub width: u32,
    /// Canvas height.
    pub height: u32,
}

/// A shape ready to become a [`concat_core::frame::Frame`] without encoding
/// and decoding a PNG in between.
#[derive(Clone, Debug)]
pub struct RenderedFrame {
    /// Straight-alpha RGBA bytes.
    pub rgba: Vec<u8>,
    /// Canvas width.
    pub width: u32,
    /// Canvas height.
    pub height: u32,
}

/// Paints a shape and PNG-encodes the transparent canvas.
pub fn render(style: &ShapeStyle, width: u32, height: u32) -> Result<Rendered, String> {
    let canvas = paint(style, width, height)?;
    let png = canvas.encode_png().map_err(|error| error.to_string())?;
    Ok(Rendered { png, width, height })
}

/// Paints a shape and returns straight-alpha pixels for the live monitor.
pub fn render_frame(style: &ShapeStyle, width: u32, height: u32) -> Result<RenderedFrame, String> {
    let canvas = paint(style, width, height)?;
    let mut rgba = Vec::with_capacity(canvas.pixels().len() * 4);
    for pixel in canvas.pixels() {
        let straight = pixel.demultiply();
        rgba.extend_from_slice(&[
            straight.red(),
            straight.green(),
            straight.blue(),
            straight.alpha(),
        ]);
    }
    Ok(RenderedFrame {
        rgba,
        width,
        height,
    })
}

fn paint(style: &ShapeStyle, width: u32, height: u32) -> Result<Pixmap, String> {
    let style = style.clone().tidy();
    let mut canvas = Pixmap::new(width, height)
        .ok_or_else(|| format!("cannot make a {width} by {height} shape canvas"))?;
    let shape_width = (style.width as f32 * width as f32).max(1.0);
    let shape_height = (style.height as f32 * height as f32).max(1.0);
    let Some(path) = outline(
        &style.geometry,
        width as f32 / 2.0,
        height as f32 / 2.0,
        shape_width,
        shape_height,
    ) else {
        return Ok(canvas);
    };

    if let Some(shadow) = style.shadow.as_ref() {
        paint_shadow(&mut canvas, &path, shadow, width, height)?;
    }

    let mut fill = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    fill.set_color(colour(&style.fill).unwrap_or(Color::from_rgba8(124, 58, 237, 255)));
    canvas.fill_path(&path, &fill, FillRule::EvenOdd, Transform::identity(), None);

    if let Some(stroke) = style.stroke.as_ref() {
        paint_stroke(&mut canvas, &path, stroke, width, height)?;
    }
    Ok(canvas)
}

fn outline(geometry: &ShapeGeometry, cx: f32, cy: f32, width: f32, height: f32) -> Option<Path> {
    let geometry = geometry.clone().tidy();
    if geometry.kind == ShapeKind::Ellipse {
        return ellipse_outline(&geometry, cx, cy, width, height);
    }

    let unit: Vec<(f32, f32)> = match geometry.kind {
        ShapeKind::Rectangle => vec![(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)],
        ShapeKind::Triangle => regular_points(3, |_| 1.0),
        ShapeKind::Polygon => regular_points(geometry.sides, |_| 1.0),
        ShapeKind::Star => regular_points(geometry.sides * 2, |point| {
            if point % 2 == 0 {
                1.0
            } else {
                geometry.inner_ratio as f32
            }
        }),
        ShapeKind::Ellipse => unreachable!(),
    };
    let points: Vec<_> = unit
        .into_iter()
        .map(|(x, y)| (cx + x * width / 2.0, cy + y * height / 2.0))
        .collect();
    let short = width.min(height);
    let radii: Vec<f32> = if geometry.kind == ShapeKind::Rectangle {
        geometry
            .corner_radii
            .iter()
            .map(|radius| *radius as f32 * short)
            .collect()
    } else {
        vec![geometry.corner_radii[0] as f32 * short; points.len()]
    };
    rounded_polygon(&points, &radii)
}

fn rounded_polygon(points: &[(f32, f32)], radii: &[f32]) -> Option<Path> {
    if points.len() < 3 {
        return None;
    }
    let mut path = PathBuilder::new();
    let mut corners = Vec::with_capacity(points.len());
    for index in 0..points.len() {
        let previous = points[(index + points.len() - 1) % points.len()];
        let current = points[index];
        let next = points[(index + 1) % points.len()];
        let before = distance(previous, current);
        let after = distance(current, next);
        let trim = radii
            .get(index)
            .copied()
            .unwrap_or_default()
            .max(0.0)
            .min(before / 2.0)
            .min(after / 2.0);
        let entry = towards(current, previous, trim, before);
        let exit = towards(current, next, trim, after);
        corners.push((entry, current, exit));
    }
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

fn ellipse_outline(
    geometry: &ShapeGeometry,
    cx: f32,
    cy: f32,
    width: f32,
    height: f32,
) -> Option<Path> {
    let start = (-90.0 + geometry.arc_start as f32).to_radians();
    let sweep = (geometry.arc_sweep as f32).to_radians();
    let full = geometry.arc_sweep >= 359.999;
    let steps = ((96.0 * geometry.arc_sweep as f32 / 360.0).ceil() as u32).max(2);
    let outer = arc_points(cx, cy, width / 2.0, height / 2.0, start, sweep, steps);
    let mut path = PathBuilder::new();
    if full {
        path.move_to(outer[0].0, outer[0].1);
        for point in outer.iter().skip(1) {
            path.line_to(point.0, point.1);
        }
        path.close();
        if geometry.hole_ratio > 0.0 {
            let ratio = geometry.hole_ratio as f32;
            let inner = arc_points(
                cx,
                cy,
                width / 2.0 * ratio,
                height / 2.0 * ratio,
                start,
                sweep,
                steps,
            );
            path.move_to(inner[0].0, inner[0].1);
            for point in inner.iter().skip(1) {
                path.line_to(point.0, point.1);
            }
            path.close();
        }
    } else if geometry.hole_ratio <= 0.0 {
        path.move_to(cx, cy);
        path.line_to(outer[0].0, outer[0].1);
        for point in outer.iter().skip(1) {
            path.line_to(point.0, point.1);
        }
        path.close();
    } else {
        let ratio = geometry.hole_ratio as f32;
        let inner = arc_points(
            cx,
            cy,
            width / 2.0 * ratio,
            height / 2.0 * ratio,
            start,
            sweep,
            steps,
        );
        path.move_to(outer[0].0, outer[0].1);
        for point in outer.iter().skip(1) {
            path.line_to(point.0, point.1);
        }
        for point in inner.iter().rev() {
            path.line_to(point.0, point.1);
        }
        path.close();
    }
    path.finish()
}

fn arc_points(
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    start: f32,
    sweep: f32,
    steps: u32,
) -> Vec<(f32, f32)> {
    (0..=steps)
        .map(|point| {
            let angle = start + sweep * point as f32 / steps as f32;
            (cx + angle.cos() * rx, cy + angle.sin() * ry)
        })
        .collect()
}

fn paint_stroke(
    canvas: &mut Pixmap,
    path: &Path,
    style: &ShapeStroke,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let style = style.clone().tidy();
    let pixels = (style.width as f32 * width.min(height) as f32).max(0.0);
    if pixels <= 0.0 || style.opacity <= 0.0 {
        return Ok(());
    }
    let mut color = colour(&style.color).unwrap_or(Color::WHITE);
    color.set_alpha(color.alpha() * style.opacity as f32);
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(color);
    let stroke = Stroke {
        width: if style.align == ShapeStrokeAlign::Center {
            pixels
        } else {
            pixels * 2.0
        },
        ..Stroke::default()
    };
    let mut mask = None;
    if style.align != ShapeStrokeAlign::Center {
        let mut clipping = Mask::new(width, height)
            .ok_or_else(|| "cannot allocate the shape stroke mask".to_owned())?;
        clipping.fill_path(path, FillRule::EvenOdd, true, Transform::identity());
        if style.align == ShapeStrokeAlign::Outer {
            clipping.invert();
        }
        mask = Some(clipping);
    }
    canvas.stroke_path(path, &paint, &stroke, Transform::identity(), mask.as_ref());
    Ok(())
}

fn paint_shadow(
    canvas: &mut Pixmap,
    path: &Path,
    style: &ShapeShadow,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let style = style.clone().tidy();
    if style.opacity <= 0.0 {
        return Ok(());
    }
    let transform = Transform::from_translate(
        (style.offset_x * f64::from(width)) as f32,
        (style.offset_y * f64::from(height)) as f32,
    );
    let mut mask = Mask::new(width, height)
        .ok_or_else(|| "cannot allocate the shape shadow mask".to_owned())?;
    mask.fill_path(path, FillRule::EvenOdd, true, transform);
    let radius = (style.blur * f64::from(width.min(height))).round() as u32;
    blur_mask(&mut mask, radius);

    let mut color = colour(&style.color).unwrap_or(Color::BLACK);
    color.set_alpha(color.alpha() * style.opacity as f32);
    let mut paint = Paint::default();
    paint.set_color(color);
    let rect = Rect::from_xywh(0.0, 0.0, width as f32, height as f32)
        .ok_or_else(|| "cannot make the shape shadow bounds".to_owned())?;
    canvas.fill_rect(rect, &paint, Transform::identity(), Some(&mask));
    Ok(())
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

fn regular_points(count: u32, radius: impl Fn(u32) -> f32) -> Vec<(f32, f32)> {
    (0..count)
        .map(|point| {
            let angle =
                -std::f32::consts::FRAC_PI_2 + point as f32 * std::f32::consts::TAU / count as f32;
            let radius = radius(point);
            (angle.cos() * radius, angle.sin() * radius)
        })
        .collect()
}

fn colour(text: &str) -> Option<Color> {
    let hex = text.trim().strip_prefix('#')?;
    let byte = |at: usize| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok();
    match hex.len() {
        6 => Some(Color::from_rgba8(byte(0)?, byte(2)?, byte(4)?, 255)),
        8 => Some(Color::from_rgba8(byte(0)?, byte(2)?, byte(4)?, byte(6)?)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use concat_project::model::{ShapeShadow, ShapeStroke};

    fn alpha(frame: &RenderedFrame, x: u32, y: u32) -> u8 {
        frame.rgba[((y * frame.width + x) * 4 + 3) as usize]
    }

    fn rgba(frame: &RenderedFrame, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * frame.width + x) * 4) as usize;
        frame.rgba[at..at + 4].try_into().expect("pixel")
    }

    #[test]
    fn a_rectangle_is_centred_and_leaves_the_canvas_around_it_clear() {
        let frame = render_frame(&ShapeStyle::default(), 200, 100).expect("paints");
        assert_eq!(alpha(&frame, 100, 50), 255);
        assert_eq!(alpha(&frame, 0, 0), 0);
        assert_eq!(alpha(&frame, 70, 50), 0);
    }

    #[test]
    fn every_primitive_paints_and_encodes() {
        for kind in [
            ShapeKind::Rectangle,
            ShapeKind::Ellipse,
            ShapeKind::Triangle,
            ShapeKind::Polygon,
            ShapeKind::Star,
        ] {
            let style = ShapeStyle {
                geometry: ShapeGeometry {
                    kind,
                    ..ShapeGeometry::default()
                },
                ..ShapeStyle::default()
            };
            let rendered = render(&style, 160, 90).expect("encodes");
            assert!(rendered.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        }
    }

    #[test]
    fn rounding_cuts_the_rectangle_corners_without_moving_its_edges() {
        let style = ShapeStyle {
            geometry: ShapeGeometry {
                corner_radii: [0.25; 4],
                ..ShapeGeometry::default()
            },
            width: 0.6,
            height: 0.6,
            ..ShapeStyle::default()
        };
        let frame = render_frame(&style, 200, 100).expect("paints");
        assert_eq!(alpha(&frame, 40, 20), 0);
        assert!(alpha(&frame, 55, 20) > 100);
        assert_eq!(alpha(&frame, 100, 50), 255);
    }

    #[test]
    fn rectangle_corners_can_be_rounded_independently() {
        let style = ShapeStyle {
            geometry: ShapeGeometry {
                corner_radii: [0.25, 0.0, 0.0, 0.0],
                ..ShapeGeometry::default()
            },
            width: 0.6,
            height: 0.6,
            ..ShapeStyle::default()
        };
        let frame = render_frame(&style, 200, 100).expect("paints");
        assert_eq!(alpha(&frame, 41, 21), 0);
        assert!(alpha(&frame, 158, 21) > 200);
    }

    #[test]
    fn an_ellipse_can_be_a_ring_or_an_open_arc() {
        let ring = ShapeStyle {
            geometry: ShapeGeometry {
                kind: ShapeKind::Ellipse,
                hole_ratio: 0.5,
                ..ShapeGeometry::default()
            },
            width: 0.6,
            height: 0.8,
            ..ShapeStyle::default()
        };
        let frame = render_frame(&ring, 200, 100).expect("ring");
        assert_eq!(alpha(&frame, 100, 50), 0);
        assert!(alpha(&frame, 100, 15) > 200);

        let arc = ShapeStyle {
            geometry: ShapeGeometry {
                kind: ShapeKind::Ellipse,
                arc_sweep: 90.0,
                ..ShapeGeometry::default()
            },
            width: 0.6,
            height: 0.8,
            ..ShapeStyle::default()
        };
        let frame = render_frame(&arc, 200, 100).expect("arc");
        assert!(alpha(&frame, 110, 40) > 200);
        assert_eq!(alpha(&frame, 80, 50), 0);
    }

    #[test]
    fn a_border_and_soft_shadow_are_rasterized_around_the_fill() {
        let style = ShapeStyle {
            fill: "#ff0000".to_owned(),
            width: 0.4,
            height: 0.4,
            stroke: Some(ShapeStroke {
                color: "#00ff00".to_owned(),
                width: 0.04,
                ..ShapeStroke::default()
            }),
            shadow: Some(ShapeShadow {
                color: "#0000ff".to_owned(),
                opacity: 1.0,
                offset_x: 0.1,
                offset_y: 0.0,
                blur: 0.02,
            }),
            ..ShapeStyle::default()
        };
        let frame = render_frame(&style, 200, 100).expect("decorated");
        let fill = rgba(&frame, 100, 50);
        let border = rgba(&frame, 100, 29);
        let shadow = rgba(&frame, 142, 50);
        assert!(fill[0] > 230 && fill[1] < 20, "{fill:?}");
        assert!(border[1] > 160, "{border:?}");
        assert!(shadow[2] > shadow[0] && shadow[3] > 0, "{shadow:?}");
    }
}
