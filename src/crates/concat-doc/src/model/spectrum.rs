// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! An audio-reactive spectrum's authored analysis and appearance.

use super::{Color, Raw};

/// The layout used to turn frequency bands into a generated visual.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub enum SpectrumMode {
    /// Vertical bars growing from the bottom edge.
    #[default]
    Bars,
    /// Bars mirrored around the horizontal centre line.
    Mirror,
    /// Bars radiating outwards around a circle.
    Radial,
    /// A layout this build does not know, kept for a newer build.
    Unknown(Raw),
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
    /// Colour at the quiet end of the gradient.
    pub color_low: Color,
    /// Colour at the loud end of the gradient.
    pub color_high: Color,
    /// Background colour; transparent by default.
    pub background: Color,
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
            color_low: Color {
                r: 0x22,
                g: 0xd3,
                b: 0xee,
                a: 0xff,
            },
            color_high: Color {
                r: 0xa8,
                g: 0x55,
                b: 0xf7,
                a: 0xff,
            },
            background: Color {
                r: 0,
                g: 0,
                b: 0,
                a: 0,
            },
            width: 0.75,
            height: 0.3,
        }
    }
}
