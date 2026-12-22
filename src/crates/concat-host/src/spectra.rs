// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! Audio-reactive spectrum frames for monitor and export.
//!
//! The analyser is kept per document item so temporal smoothing survives
//! from one frame to the next. Pixels are held under a `memory://` path in
//! the monitor's reader pool just like live title paintings.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use concat_core::frame::Frame;
use concat_spectrum::{Analyzer, SpectrumStyle};

/// The sample rate every decoded playback span uses.
pub const SAMPLE_RATE: u32 = 48_000;

/// One generated picture ready to be held by the monitor.
#[derive(Clone)]
pub struct SpectrumFrame {
    /// Stable in-memory source name for this spectrum item.
    pub path: PathBuf,
    /// Straight-alpha RGBA pixels at the requested canvas size.
    pub frame: Arc<Frame>,
}

/// Stateful analysers, one per spectrum item.
#[derive(Default)]
pub struct Spectra {
    analyzers: Mutex<HashMap<String, Analyzer>>,
}

impl Spectra {
    /// An empty spectrum renderer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Analyses `samples` and paints the next frame for `key`.
    ///
    /// `key` is a document item id, stable for the item's lifetime. Calling
    /// this repeatedly with the same key applies the authored temporal
    /// smoothing; a new key starts from silence.
    pub fn frame(
        &self,
        key: &str,
        samples: &[f32],
        style: &SpectrumStyle,
        width: u32,
        height: u32,
    ) -> Result<SpectrumFrame, String> {
        let bands = self
            .analyzers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(key.to_owned())
            .or_insert_with(|| Analyzer::new(SAMPLE_RATE, 4096))
            .analyse(samples, style);
        let painted = concat_spectrum::render_frame(&bands, style, width, height)?;
        let frame = Frame::from_rgba(painted.width, painted.height, painted.rgba)
            .ok_or_else(|| "spectrum painter returned the wrong frame size".to_owned())?;
        Ok(SpectrumFrame {
            path: PathBuf::from(format!("memory://spectra/{key}")),
            frame: Arc::new(frame),
        })
    }

    /// Clears one item's decay history after a discontinuous seek.
    pub fn reset(&self, key: &str) {
        if let Some(analyzer) = self
            .analyzers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_mut(key)
        {
            analyzer.reset();
        }
    }

    /// Drops analysers whose items no longer exist.
    pub fn retain(&self, mut keep: impl FnMut(&str) -> bool) {
        self.analyzers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|key, _| keep(key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spectrum_is_a_replaceable_in_memory_still() {
        let spectra = Spectra::new();
        let samples: Vec<f32> = (0..4096)
            .map(|index| (std::f32::consts::TAU * 440.0 * index as f32 / SAMPLE_RATE as f32).sin())
            .collect();
        let painted = spectra
            .frame("item-1", &samples, &SpectrumStyle::default(), 320, 180)
            .expect("paints");
        assert_eq!(painted.path, PathBuf::from("memory://spectra/item-1"));
        assert_eq!((painted.frame.width(), painted.frame.height()), (320, 180));
        assert!(
            painted
                .frame
                .pixels()
                .chunks_exact(4)
                .any(|pixel| pixel[3] > 0)
        );
    }

    #[test]
    fn reset_clears_a_spectrum_decay() {
        let spectra = Spectra::new();
        let style = SpectrumStyle {
            bars: 8,
            smoothing: 0.9,
            ..SpectrumStyle::default()
        };
        let loud = spectra
            .frame("item-1", &vec![1.0; 4096], &style, 64, 64)
            .expect("first");
        spectra.reset("item-1");
        let quiet = spectra
            .frame("item-1", &vec![0.0; 4096], &style, 64, 64)
            .expect("quiet");
        let alpha = |frame: &Frame| {
            frame
                .pixels()
                .chunks_exact(4)
                .map(|pixel| u64::from(pixel[3]))
                .sum::<u64>()
        };
        // Bars deliberately keep a one-pixel baseline, but none of the
        // loud frame's decay remains after reset.
        assert!(alpha(&quiet.frame) < alpha(&loud.frame));
    }
}
