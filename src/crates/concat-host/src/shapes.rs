// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! Generated shape clips, painted and cached as ordinary still pictures.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use concat_core::frame::Frame;
use concat_export::chains::video_effect_chain;
use concat_export::{ClipKind, ExportClip};
use concat_project::model::{ClipKind as ModelClipKind, Project, ShapeStyle};

use crate::dirs::AppDirs;

/// One document shape ready for the compositor.
#[derive(Clone)]
pub struct ShapeClip {
    /// The document clip this picture represents.
    pub clip_id: String,
    /// An image clip pointing to a cached PNG or an in-memory name.
    pub clip: ExportClip,
    /// Live pixels for the monitor while a gesture is in flight.
    pub frame: Option<Arc<Frame>>,
}

/// The shape painter and its live cache.
pub struct Shapes {
    dir: PathBuf,
    live: Mutex<HashMap<u64, Arc<Frame>>>,
}

impl Shapes {
    /// A painter caching PNGs below the app data directory.
    pub fn new(dirs: &AppDirs) -> Self {
        Self {
            dir: dirs.data.join("shapes"),
            live: Mutex::new(HashMap::new()),
        }
    }

    /// Every shape on the active timeline as a cached image clip.
    pub fn clips(&self, project: &Project, width: u32, height: u32) -> Vec<ShapeClip> {
        self.clips_with(project, width, height, false)
    }

    /// Every shape painted directly to memory for a live monitor gesture.
    pub fn clips_live(&self, project: &Project, width: u32, height: u32) -> Vec<ShapeClip> {
        self.clips_with(project, width, height, true)
    }

    fn clips_with(&self, project: &Project, width: u32, height: u32, live: bool) -> Vec<ShapeClip> {
        let timeline = project.active();
        let mut out = Vec::new();
        for clip in &timeline.clips {
            if clip.kind != ModelClipKind::Shape {
                continue;
            }
            let Some(index) = timeline
                .tracks
                .iter()
                .position(|track| track.id == clip.track_id)
            else {
                continue;
            };
            let style = clip.shape.clone().unwrap_or_default().tidy();
            let painted = if live {
                self.painted_live(&style, width, height)
                    .map(|(path, frame)| (path, Some(frame)))
            } else {
                self.painted(&style, width, height).map(|path| (path, None))
            };
            let (path, frame) = match painted {
                Ok(painted) => painted,
                Err(error) => {
                    log::warn!("shape {}: {error}", clip.id);
                    continue;
                }
            };
            out.push(ShapeClip {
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
                frame,
            });
        }
        out
    }

    fn painted(&self, style: &ShapeStyle, width: u32, height: u32) -> Result<PathBuf, String> {
        let key = key_of(style, width, height);
        let path = self.dir.join(format!("{key:016x}.png"));
        if path.is_file() {
            return Ok(path);
        }
        let rendered = concat_shape::render(style, width, height)?;
        std::fs::create_dir_all(&self.dir).map_err(|error| error.to_string())?;
        std::fs::write(&path, rendered.png).map_err(|error| error.to_string())?;
        Ok(path)
    }

    fn painted_live(
        &self,
        style: &ShapeStyle,
        width: u32,
        height: u32,
    ) -> Result<(PathBuf, Arc<Frame>), String> {
        let key = key_of(style, width, height);
        let path = PathBuf::from(format!("memory://shapes/{key:016x}"));
        if let Some(frame) = self
            .live
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
        {
            return Ok((path, Arc::clone(frame)));
        }
        let rendered = concat_shape::render_frame(style, width, height)?;
        let frame = Arc::new(
            Frame::from_rgba(rendered.width, rendered.height, rendered.rgba)
                .ok_or_else(|| "the shape painter returned a frame of the wrong size".to_owned())?,
        );
        let mut live = self.live.lock().unwrap_or_else(|error| error.into_inner());
        if live.len() >= 32 {
            live.clear();
        }
        live.insert(key, Arc::clone(&frame));
        Ok((path, frame))
    }
}

fn key_of(style: &ShapeStyle, width: u32, height: u32) -> u64 {
    let mut bytes = serde_json::to_vec(style).unwrap_or_default();
    bytes.extend_from_slice(&width.to_le_bytes());
    bytes.extend_from_slice(&height.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    crate::media::fnv1a(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use concat_project::{Command, Editor};
    use std::path::Path;

    #[test]
    fn a_shape_rejoins_as_a_silent_image_clip() {
        let root = std::env::temp_dir().join(format!("concat-shapes-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dirs = AppDirs::under(&root);
        let mut editor = Editor::new();
        let id = editor
            .apply(Command::AddShapeClip {
                track_id: None,
                start: 1.0,
                duration: Some(3.0),
                style: None,
            })
            .expect("adds")
            .created_id
            .expect("id");
        let clips = Shapes::new(&dirs).clips(editor.project(), 320, 180);
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].clip_id, id);
        assert!(matches!(clips[0].clip.kind, ClipKind::Image));
        assert!(Path::new(&clips[0].clip.path).is_file());
        assert_eq!(clips[0].clip.has_audio, Some(false));
        let _ = std::fs::remove_dir_all(root);
    }
}
