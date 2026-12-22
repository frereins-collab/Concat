// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! Audio-reactive spectrum clips rendered as replaceable in-memory stills.
//!
//! A monitor frame updates the still under one stable `memory://` name. The
//! reader pool drops cuts made from its previous pixels, so the ordinary
//! image compositor sees motion without learning a new dynamic source kind.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use concat_core::frame::Frame;
use concat_export::chains::video_effect_chain;
use concat_export::{ClipKind, ExportClip};
use concat_project::model::{ClipKind as ModelClipKind, Project, SpectrumStyle};

use crate::playback::PCM_RATE;

/// One generated spectrum ready for the compositor.
#[derive(Clone)]
pub struct SpectrumClip {
    /// The document clip this picture represents.
    pub clip_id: String,
    /// An image clip pointing to the in-memory frame.
    pub clip: ExportClip,
    /// Current pixels at the requested timeline instant.
    pub frame: Arc<Frame>,
}

struct State {
    at: f64,
    style: SpectrumStyle,
    analyzer: concat_spectrum::Analyzer,
}

/// The live analyzers kept per document spectrum clip.
#[derive(Default)]
pub struct Spectra {
    states: Mutex<HashMap<String, State>>,
}

impl Spectra {
    /// An empty spectrum renderer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every spectrum as a dynamic export source. The export engine paints
    /// these once per output frame from the final audible mix.
    pub fn export_clips(&self, project: &Project, width: u32, height: u32) -> Vec<ExportClip> {
        let timeline = project.active();
        timeline
            .clips
            .iter()
            .filter(|clip| clip.kind == ModelClipKind::Spectrum)
            .filter_map(|clip| {
                let index = timeline
                    .tracks
                    .iter()
                    .position(|track| track.id == clip.track_id)?;
                Some(ExportClip {
                    hidden: !timeline.tracks[index].visible,
                    muted: true,
                    volume: 0.0,
                    animation: concat_export::flatten::export_keys(clip),
                    flip_h: clip.flip_h,
                    flip_v: clip.flip_v,
                    blend: clip.blend.clone(),
                    mask: clip.mask.clone(),
                    effects: clip.video_effects.clone(),
                    scale: clip.scale,
                    offset_x: clip.offset_x,
                    offset_y: clip.offset_y,
                    rotation: clip.rotation,
                    stretch_x: clip.stretch_x,
                    stretch_y: clip.stretch_y,
                    opacity: clip.opacity,
                    video_filter_chain: video_effect_chain(&clip.video_effects),
                    media_width: Some(width),
                    media_height: Some(height),
                    has_audio: Some(false),
                    spectrum: Some(clip.spectrum.clone().unwrap_or_default().tidy()),
                    ..ExportClip::blank(ClipKind::Spectrum, clip.start, clip.duration, index)
                })
            })
            .collect()
    }

    /// Every spectrum on the active timeline, painted at `time` from the
    /// audible mixed samples ending there.
    pub fn clips_live(
        &self,
        project: &Project,
        width: u32,
        height: u32,
        time: f64,
        samples: &[f32],
    ) -> Vec<SpectrumClip> {
        let timeline = project.active();
        let mut states = self
            .states
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut out = Vec::new();
        for clip in &timeline.clips {
            if clip.kind != ModelClipKind::Spectrum {
                continue;
            }
            let Some(index) = timeline
                .tracks
                .iter()
                .position(|track| track.id == clip.track_id)
            else {
                continue;
            };
            let style = clip.spectrum.clone().unwrap_or_default().tidy();
            let state = states.entry(clip.id.clone()).or_insert_with(|| State {
                at: time,
                style: style.clone(),
                analyzer: concat_spectrum::Analyzer::new(PCM_RATE, 4096),
            });
            if time < state.at || time - state.at > 0.25 || state.style != style {
                state.analyzer.reset();
            }
            state.at = time;
            state.style = style.clone();
            let bands = state.analyzer.analyse(samples, &style);
            let painted = match concat_spectrum::render_frame(&bands, &style, width, height) {
                Ok(frame) => frame,
                Err(error) => {
                    log::warn!("spectrum {}: {error}", clip.id);
                    continue;
                }
            };
            let Some(frame) = Frame::from_rgba(painted.width, painted.height, painted.rgba) else {
                log::warn!(
                    "spectrum {}: painter returned the wrong frame size",
                    clip.id
                );
                continue;
            };
            let path = PathBuf::from(format!("memory://spectra/{}", clip.id));
            out.push(SpectrumClip {
                clip_id: clip.id.clone(),
                clip: ExportClip {
                    path: path.to_string_lossy().into_owned(),
                    hidden: !timeline.tracks[index].visible,
                    muted: true,
                    volume: 0.0,
                    animation: concat_export::flatten::export_keys(clip),
                    flip_h: clip.flip_h,
                    flip_v: clip.flip_v,
                    blend: clip.blend.clone(),
                    mask: clip.mask.clone(),
                    effects: clip.video_effects.clone(),
                    scale: clip.scale,
                    offset_x: clip.offset_x,
                    offset_y: clip.offset_y,
                    rotation: clip.rotation,
                    stretch_x: clip.stretch_x,
                    stretch_y: clip.stretch_y,
                    opacity: clip.opacity,
                    video_filter_chain: video_effect_chain(&clip.video_effects),
                    media_width: Some(width),
                    media_height: Some(height),
                    has_audio: Some(false),
                    ..ExportClip::blank(ClipKind::Image, clip.start, clip.duration, index)
                },
                frame: Arc::new(frame),
            });
        }
        states.retain(|id, _| {
            timeline
                .clips
                .iter()
                .any(|clip| clip.id == *id && clip.kind == ModelClipKind::Spectrum)
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use concat_project::{Command, Editor};

    #[test]
    fn a_spectrum_rejoins_as_a_replaceable_silent_image() {
        let mut editor = Editor::new();
        let id = editor
            .apply(Command::AddSpectrumClip {
                track_id: None,
                start: 1.0,
                duration: Some(3.0),
                style: None,
            })
            .expect("adds")
            .created_id
            .expect("id");
        let samples: Vec<f32> = (0..4096)
            .map(|index| (std::f32::consts::TAU * 440.0 * index as f32 / PCM_RATE as f32).sin())
            .collect();
        let spectra = Spectra::new();
        let exported = spectra.export_clips(editor.project(), 320, 180);
        assert_eq!(exported.len(), 1);
        assert!(matches!(exported[0].kind, ClipKind::Spectrum));
        assert!(exported[0].spectrum.is_some());
        assert!(exported[0].path.is_empty());
        let first = spectra.clips_live(editor.project(), 320, 180, 1.5, &samples);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].clip_id, id);
        assert!(matches!(first[0].clip.kind, ClipKind::Image));
        assert_eq!(first[0].clip.has_audio, Some(false));
        assert!(first[0].clip.path.starts_with("memory://spectra/"));
        assert!(
            first[0]
                .frame
                .pixels()
                .chunks_exact(4)
                .any(|pixel| pixel[3] > 0)
        );

        let silence = vec![0.0; 4096];
        let second = spectra.clips_live(editor.project(), 320, 180, 1.6, &silence);
        assert_eq!(second[0].clip.path, first[0].clip.path);
        assert_ne!(second[0].frame.pixels(), first[0].frame.pixels());
    }
}
