// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! Deterministic audio analysis and frame-sized spectrum pictures.
//!
//! The audio callback never runs this code. It hands samples to a worker,
//! which applies the same real FFT and painter used for monitor and export.
//! The authored style lives here for now so this engine stays independent
//! while the document and UI integration are forward-ported.

use realfft::RealFftPlanner;
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Rect, Transform};

/// The layout used to turn frequency bands into a generated visual.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SpectrumMode {
    /// Vertical bars growing from the bottom edge.
    #[default]
    Bars,
    /// Bars mirrored around the horizontal centre line.
    Mirror,
    /// Bars radiating outwards around a circle.
    Radial,
}

/// Resolution-independent analysis and appearance controls.
#[derive(Clone, PartialEq, Debug)]
pub struct SpectrumStyle {
    /// Arrangement of the frequency bars.
    pub mode: SpectrumMode,
    /// Number of logarithmically spaced frequency bands.
    pub bars: u32,
    /// Lowest represented frequency in hertz.
    pub min_frequency: f64,
    /// Highest represented frequency in hertz.
    pub max_frequency: f64,
    /// Temporal smoothing, from immediate at zero to slow decay near one.
    pub smoothing: f64,
    /// Linear multiplier applied after normalization.
    pub sensitivity: f64,
    /// Empty fraction between adjacent bars.
    pub gap: f64,
    /// Colour at the quiet end of the gradient, as `#RRGGBB` or `#RRGGBBAA`.
    pub color_low: String,
    /// Colour at the loud end of the gradient.
    pub color_high: String,
    /// Background colour; transparent by default.
    pub background: String,
    /// Authored width as a fraction of the output frame.
    pub width: f64,
    /// Authored height as a fraction of the output frame.
    pub height: f64,
}

impl SpectrumStyle {
    /// Makes hand-authored analysis and layout values safe and visible.
    #[must_use]
    pub fn tidy(mut self) -> Self {
        let base = Self::default();
        self.bars = self.bars.clamp(8, 256);
        self.min_frequency = if self.min_frequency.is_finite() {
            self.min_frequency.clamp(10.0, 20_000.0)
        } else {
            base.min_frequency
        };
        self.max_frequency = if self.max_frequency.is_finite() {
            self.max_frequency.clamp(self.min_frequency + 1.0, 24_000.0)
        } else {
            base.max_frequency
        };
        self.smoothing = if self.smoothing.is_finite() {
            self.smoothing.clamp(0.0, 0.99)
        } else {
            base.smoothing
        };
        self.sensitivity = if self.sensitivity.is_finite() {
            self.sensitivity.clamp(0.1, 10.0)
        } else {
            base.sensitivity
        };
        self.gap = if self.gap.is_finite() {
            self.gap.clamp(0.0, 0.95)
        } else {
            base.gap
        };
        self.width = if self.width.is_finite() {
            self.width.clamp(0.01, 2.0)
        } else {
            base.width
        };
        self.height = if self.height.is_finite() {
            self.height.clamp(0.01, 2.0)
        } else {
            base.height
        };
        if self.color_low.trim().is_empty() {
            self.color_low = base.color_low;
        }
        if self.color_high.trim().is_empty() {
            self.color_high = base.color_high;
        }
        if self.background.trim().is_empty() {
            self.background = base.background;
        }
        self
    }
}

impl Default for SpectrumStyle {
    fn default() -> Self {
        Self {
            mode: SpectrumMode::Bars,
            bars: 64,
            min_frequency: 20.0,
            max_frequency: 20_000.0,
            smoothing: 0.65,
            sensitivity: 1.0,
            gap: 0.2,
            color_low: "#22d3ee".to_owned(),
            color_high: "#a855f7".to_owned(),
            background: "#00000000".to_owned(),
            width: 0.75,
            height: 0.3,
        }
    }
}

/// A painted spectrum ready to become a video frame.
#[derive(Clone, Debug)]
pub struct RenderedFrame {
    /// Straight-alpha RGBA bytes.
    pub rgba: Vec<u8>,
    /// Canvas width.
    pub width: u32,
    /// Canvas height.
    pub height: u32,
}

/// Stateful temporal smoothing around a reusable real FFT plan.
pub struct Analyzer {
    sample_rate: u32,
    window: usize,
    previous: Vec<f32>,
}

impl Analyzer {
    /// An analyzer for `sample_rate`, using a power-of-two window.
    #[must_use]
    pub fn new(sample_rate: u32, window: usize) -> Self {
        Self {
            sample_rate: sample_rate.max(1),
            window: window.max(32).next_power_of_two(),
            previous: Vec::new(),
        }
    }

    /// Analyses mono samples and applies the style's attack/decay smoothing.
    pub fn analyse(&mut self, samples: &[f32], style: &SpectrumStyle) -> Vec<f32> {
        let style = style.clone().tidy();
        let next = analyse_raw(samples, self.sample_rate, self.window, &style);
        if self.previous.len() != next.len() {
            self.previous = vec![0.0; next.len()];
        }
        let hold = style.smoothing as f32;
        for (previous, value) in self.previous.iter_mut().zip(next) {
            *previous = if value >= *previous {
                value
            } else {
                *previous * hold + value * (1.0 - hold)
            };
        }
        self.previous.clone()
    }

    /// Clears temporal history after a seek or source change.
    pub fn reset(&mut self) {
        self.previous.fill(0.0);
    }
}

/// Produces logarithmic frequency bands without temporal state.
#[must_use]
pub fn analyse_raw(
    samples: &[f32],
    sample_rate: u32,
    window: usize,
    style: &SpectrumStyle,
) -> Vec<f32> {
    let style = style.clone().tidy();
    let size = window.max(32).next_power_of_two();
    let mut planner = RealFftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(size);
    let mut input = fft.make_input_vec();
    let mut output = fft.make_output_vec();
    let source_start = samples.len().saturating_sub(size);
    let destination_start = size.saturating_sub(samples.len());
    for (index, sample) in samples[source_start..].iter().enumerate() {
        let at = destination_start + index;
        let phase = at as f32 / (size - 1) as f32;
        let hann = 0.5 - 0.5 * (std::f32::consts::TAU * phase).cos();
        input[at] = sample.clamp(-1.0, 1.0) * hann;
    }
    if fft.process(&mut input, &mut output).is_err() {
        return vec![0.0; style.bars as usize];
    }

    let nyquist = sample_rate.max(1) as f64 / 2.0;
    let low = style.min_frequency.min(nyquist).max(1.0);
    let high = style.max_frequency.min(nyquist).max(low + f64::EPSILON);
    let bins_per_hz = size as f64 / sample_rate.max(1) as f64;
    let mut bands = Vec::with_capacity(style.bars as usize);
    for band in 0..style.bars {
        let a = band as f64 / style.bars as f64;
        let b = (band + 1) as f64 / style.bars as f64;
        let start_hz = low * (high / low).powf(a);
        let end_hz = low * (high / low).powf(b);
        let start = (start_hz * bins_per_hz).floor() as usize;
        let end = ((end_hz * bins_per_hz).ceil() as usize)
            .max(start + 1)
            .min(output.len());
        let peak = output[start.min(output.len().saturating_sub(1))..end]
            .iter()
            .map(|value| value.norm())
            .fold(0.0f32, f32::max);
        let amplitude = (peak * 2.0 / size as f32).max(1.0e-9);
        let db = 20.0 * amplitude.log10();
        bands.push((((db + 72.0) / 72.0) * style.sensitivity as f32).clamp(0.0, 1.0));
    }
    bands
}

/// Paints already-analysed bands onto a transparent frame.
pub fn render_frame(
    bands: &[f32],
    style: &SpectrumStyle,
    width: u32,
    height: u32,
) -> Result<RenderedFrame, String> {
    let style = style.clone().tidy();
    let mut canvas = Pixmap::new(width, height)
        .ok_or_else(|| format!("cannot make a {width} by {height} spectrum canvas"))?;
    if let Some(background) = colour(&style.background)
        && background.alpha() > 0.0
    {
        canvas.fill(background);
    }
    if !bands.is_empty() {
        match style.mode {
            SpectrumMode::Bars | SpectrumMode::Mirror => {
                paint_bars(&mut canvas, bands, &style, width, height);
            }
            SpectrumMode::Radial => paint_radial(&mut canvas, bands, &style, width, height),
        }
    }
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

fn paint_bars(canvas: &mut Pixmap, bands: &[f32], style: &SpectrumStyle, width: u32, height: u32) {
    let area_width = style.width as f32 * width as f32;
    let area_height = style.height as f32 * height as f32;
    let left = (width as f32 - area_width) / 2.0;
    let top = (height as f32 - area_height) / 2.0;
    let cell = area_width / bands.len() as f32;
    let bar_width = (cell * (1.0 - style.gap as f32)).max(0.5);
    for (index, level) in bands.iter().enumerate() {
        let level = level.clamp(0.0, 1.0);
        let mut paint = Paint::default();
        paint.set_color(gradient(style, level));
        let bar_height = (area_height * level).max(1.0);
        let y = if style.mode == SpectrumMode::Mirror {
            top + (area_height - bar_height) / 2.0
        } else {
            top + area_height - bar_height
        };
        if let Some(rect) = Rect::from_xywh(left + index as f32 * cell, y, bar_width, bar_height) {
            canvas.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }
}

fn paint_radial(
    canvas: &mut Pixmap,
    bands: &[f32],
    style: &SpectrumStyle,
    width: u32,
    height: u32,
) {
    let cx = width as f32 / 2.0;
    let cy = height as f32 / 2.0;
    let radius = (style.width as f32 * width as f32).min(style.height as f32 * height as f32) * 0.2;
    let reach = radius * 1.8;
    let step = std::f32::consts::TAU / bands.len() as f32;
    let half = step * (1.0 - style.gap as f32) / 2.0;
    for (index, level) in bands.iter().enumerate() {
        let level = level.clamp(0.0, 1.0);
        let angle = -std::f32::consts::FRAC_PI_2 + index as f32 * step;
        let outer = radius + reach * level;
        let points = [
            polar(cx, cy, radius, angle - half),
            polar(cx, cy, radius, angle + half),
            polar(cx, cy, outer, angle + half),
            polar(cx, cy, outer, angle - half),
        ];
        let mut path = PathBuilder::new();
        path.move_to(points[0].0, points[0].1);
        for point in points.iter().skip(1) {
            path.line_to(point.0, point.1);
        }
        path.close();
        if let Some(path) = path.finish() {
            let mut paint = Paint::default();
            paint.set_color(gradient(style, level));
            canvas.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
}

fn polar(cx: f32, cy: f32, radius: f32, angle: f32) -> (f32, f32) {
    (cx + radius * angle.cos(), cy + radius * angle.sin())
}

fn gradient(style: &SpectrumStyle, level: f32) -> Color {
    let low = colour(&style.color_low).unwrap_or(Color::from_rgba8(34, 211, 238, 255));
    let high = colour(&style.color_high).unwrap_or(Color::from_rgba8(168, 85, 247, 255));
    let mix = |a: f32, b: f32| a + (b - a) * level;
    Color::from_rgba(
        mix(low.red(), high.red()),
        mix(low.green(), high.green()),
        mix(low.blue(), high.blue()),
        mix(low.alpha(), high.alpha()),
    )
    .unwrap_or(low)
}

fn colour(value: &str) -> Option<Color> {
    let value = value.trim().strip_prefix('#')?;
    let (rgb, alpha) = match value.len() {
        6 => (value, 255),
        8 => (&value[..6], u8::from_str_radix(&value[6..], 16).ok()?),
        _ => return None,
    };
    let number = u32::from_str_radix(rgb, 16).ok()?;
    Some(Color::from_rgba8(
        (number >> 16) as u8,
        (number >> 8) as u8,
        number as u8,
        alpha,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sine_lights_the_band_containing_its_frequency() {
        let rate = 48_000;
        let frequency = 1_000.0;
        let samples: Vec<f32> = (0..4096)
            .map(|index| (std::f32::consts::TAU * frequency * index as f32 / rate as f32).sin())
            .collect();
        let style = SpectrumStyle {
            bars: 64,
            smoothing: 0.0,
            ..SpectrumStyle::default()
        };
        let bands = analyse_raw(&samples, rate, 4096, &style);
        let peak = bands
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(index, _)| index)
            .expect("bands");
        let expected = ((frequency as f64 / style.min_frequency).ln()
            / (style.max_frequency / style.min_frequency).ln()
            * style.bars as f64) as usize;
        assert!(
            peak.abs_diff(expected) <= 1,
            "peak {peak}, expected {expected}"
        );
        assert!(bands[peak] > 0.8);
    }

    #[test]
    fn smoothing_holds_a_falling_peak_but_reset_clears_it() {
        let style = SpectrumStyle {
            bars: 8,
            smoothing: 0.8,
            ..SpectrumStyle::default()
        };
        let mut analyzer = Analyzer::new(48_000, 2048);
        let first = analyzer.analyse(&vec![1.0; 2048], &style);
        let falling = analyzer.analyse(&vec![0.0; 2048], &style);
        assert!(falling.iter().sum::<f32>() > 0.0);
        assert!(
            falling
                .iter()
                .zip(first)
                .all(|(after, before)| *after <= before)
        );
        analyzer.reset();
        assert_eq!(analyzer.analyse(&vec![0.0; 2048], &style), vec![0.0; 8]);
    }

    #[test]
    fn every_layout_paints_transparent_rgba() {
        let bands: Vec<f32> = (0..32).map(|index| index as f32 / 31.0).collect();
        for mode in [
            SpectrumMode::Bars,
            SpectrumMode::Mirror,
            SpectrumMode::Radial,
        ] {
            let style = SpectrumStyle {
                mode,
                bars: bands.len() as u32,
                ..SpectrumStyle::default()
            };
            let frame = render_frame(&bands, &style, 320, 180).expect("renders");
            assert_eq!(frame.rgba.len(), 320 * 180 * 4);
            assert!(frame.rgba.chunks_exact(4).any(|pixel| pixel[3] > 0));
            assert!(frame.rgba.chunks_exact(4).any(|pixel| pixel[3] == 0));
        }
    }

    #[test]
    fn invalid_authored_values_are_tidy() {
        let style = SpectrumStyle {
            bars: 1,
            min_frequency: f64::NAN,
            max_frequency: f64::INFINITY,
            smoothing: 4.0,
            sensitivity: -2.0,
            gap: 3.0,
            width: 0.0,
            height: f64::NAN,
            color_low: String::new(),
            color_high: String::new(),
            background: String::new(),
            ..SpectrumStyle::default()
        }
        .tidy();
        assert_eq!(style.bars, 8);
        assert!(style.min_frequency.is_finite());
        assert!(style.max_frequency.is_finite());
        assert_eq!(style.smoothing, 0.99);
        assert_eq!(style.sensitivity, 0.1);
        assert_eq!(style.gap, 0.95);
        assert_eq!(style.width, 0.01);
        assert!(!style.color_low.is_empty());
    }
}
