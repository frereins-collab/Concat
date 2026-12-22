// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! Import of CartCut `.ngt` projects.
//!
//! An `.ngt` is a ZIP archive whose edit is split between `timeline.json`,
//! `tracks.json`, `renderOptions.json`, and a small schema marker. Import is a
//! conversion, never an in-place rewrite: a new Concat project folder is made
//! beside the archive and the source bytes are left untouched.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use concat_project::model::{
    AppliedFilter, Clip, ClipKey, ClipKind, Crop, CustomFont, GeometricMask, GeometricMaskNode,
    GeometricMaskShape, KeyEase, KeyProperty, MediaItem, MediaKind, ParamKey, Project,
    ShapeGeometry, ShapeKind, ShapeShadow, ShapeStroke, ShapeStrokeAlign, ShapeStyle, TextAlign,
    TextStyle, Timeline, Track, VideoSettings,
};
use concat_project::{DocumentSettings, to_document};
use serde_json::{Map, Value, json};
use zip::ZipArchive;

use crate::projects::{self, ProjectInfo};

const MAX_JSON_ENTRY: u64 = 64 * 1024 * 1024;
const CARTCUT_SCHEMA: u64 = 2;

/// What happened while a CartCut project was converted.
#[derive(Clone, Debug)]
pub struct ImportReport {
    /// The new Concat project, ready to open.
    pub info: ProjectInfo,
    /// Clips converted into the new timeline.
    pub imported_clips: usize,
    /// Elements with no Concat equivalent.
    pub skipped_elements: usize,
    /// Media paths that do not currently resolve to files.
    pub missing_media: usize,
    /// Fidelity notes about features that were simplified or omitted.
    pub warnings: Vec<String>,
}

#[derive(Debug)]
struct Converted {
    name: String,
    settings: DocumentSettings,
    project: Project,
    imported_clips: usize,
    skipped_elements: usize,
    missing_media: usize,
    warnings: Vec<String>,
    project_luts: Vec<ProjectLut>,
}

#[derive(Clone, Debug)]
struct ProjectLut {
    cartcut_id: String,
    package_id: String,
    name: String,
    text: String,
}

/// Converts `source` into a new project folder beside it and returns the
/// project that should be opened. The `.ngt` is never modified.
pub fn import(source: &Path) -> Result<ImportReport, String> {
    if !source.is_file() {
        return Err(format!("{} is not a file", source.display()));
    }
    if source
        .extension()
        .and_then(|part| part.to_str())
        .is_none_or(|part| !part.eq_ignore_ascii_case("ngt"))
    {
        return Err(format!(
            "{} is not a CartCut .ngt project",
            source.display()
        ));
    }

    let preset_roots = cartcut_preset_roots(source);
    let converted = read_with_preset_roots(source, &preset_roots)?;
    let parent = source
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let output_name = format!("{} - Concat", converted.name);
    let root = parent.join(projects::folder_name(&output_name));
    if root.exists() {
        return Err(format!(
            "the import destination already exists: {}",
            root.display()
        ));
    }

    let parent = parent.to_string_lossy();
    let mut info = projects::create(
        &parent,
        &output_name,
        converted.settings.width,
        converted.settings.height,
        converted.settings.rate_num,
        converted.settings.rate_den,
    )?;
    write_project_luts(Path::new(&info.path), &converted.project_luts)?;
    let document = to_document(
        &DocumentSettings {
            name: output_name.clone(),
            ..converted.settings
        },
        &converted.project,
    );
    projects::save(&info.path, &document)?;
    info.name = output_name;

    Ok(ImportReport {
        info,
        imported_clips: converted.imported_clips,
        skipped_elements: converted.skipped_elements,
        missing_media: converted.missing_media,
        warnings: converted.warnings,
    })
}

#[cfg(test)]
fn read(source: &Path) -> Result<Converted, String> {
    read_with_preset_roots(source, &[])
}

fn read_with_preset_roots(source: &Path, preset_roots: &[PathBuf]) -> Result<Converted, String> {
    let file = File::open(source)
        .map_err(|error| format!("could not read {}: {error}", source.display()))?;
    let mut archive = ZipArchive::new(file).map_err(|error| {
        format!(
            "{} is not a readable .ngt archive: {error}",
            source.display()
        )
    })?;

    let timeline = read_json(&mut archive, "timeline.json", true)?
        .ok_or_else(|| "the .ngt archive has no timeline.json".to_owned())?;
    let tracks = read_json(&mut archive, "tracks.json", false)?.unwrap_or(Value::Array(vec![]));
    let options = read_json(&mut archive, "renderOptions.json", false)?
        .unwrap_or_else(|| Value::Object(Map::new()));
    let project_file = read_json(&mut archive, "project.json", false)?
        .unwrap_or_else(|| json!({ "schemaVersion": 1 }));
    let asset_paths = read_json(&mut archive, "assetPaths.json", false)?
        .unwrap_or_else(|| Value::Object(Map::new()));

    let schema = project_file
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    if schema > CARTCUT_SCHEMA {
        return Err(format!(
            "this CartCut project uses format v{schema}; this importer supports through v{CARTCUT_SCHEMA}"
        ));
    }

    let elements = timeline
        .as_object()
        .ok_or_else(|| "the .ngt timeline.json entry is missing or is not an object".to_owned())?;
    let video = video_settings(&options);
    let name = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Imported CartCut project")
        .to_owned();
    let settings = DocumentSettings {
        name: name.clone(),
        width: video.width,
        height: video.height,
        rate_num: video.rate_num,
        rate_den: video.rate_den,
    };

    let available_luts = scan_cartcut_luts(preset_roots);
    let mut converter = Converter::new(source, video, &asset_paths, elements, &available_luts);
    let mut converted_tracks = convert_tracks(&tracks, elements);
    let track_ids: HashSet<String> = converted_tracks
        .iter()
        .map(|track| track.id.clone())
        .collect();
    converter.track_ids = track_ids;

    let mut clips = Vec::new();
    let mut ordered: Vec<(&String, &Value)> = elements.iter().collect();
    ordered.sort_by(|(id_a, a), (id_b, b)| {
        number(a, "priority", 0.0)
            .total_cmp(&number(b, "priority", 0.0))
            .then_with(|| number(a, "startTime", 0.0).total_cmp(&number(b, "startTime", 0.0)))
            .then_with(|| id_a.cmp(id_b))
    });
    for (id, raw) in ordered {
        let Some(element) = raw.as_object() else {
            converter.skipped += 1;
            continue;
        };
        let track_id = converter.track_for(element);
        if !converted_tracks.iter().any(|track| track.id == track_id) {
            converted_tracks.push(Track {
                id: track_id.clone(),
                ..Track::default()
            });
            converter.track_ids.insert(track_id.clone());
        }
        if let Some(clip) = converter.element(id, element, &track_id) {
            clips.push(Arc::new(clip.tidy()));
        }
    }
    if converted_tracks.is_empty() {
        converted_tracks.push(Track {
            id: "T1".to_owned(),
            ..Track::default()
        });
    }

    let mut project = Project::with_video(video);
    project.media = converter.media;
    project.fonts = converter.fonts;
    project.timelines = vec![Arc::new(Timeline {
        id: "TL1".to_owned(),
        name: "CartCut timeline".to_owned(),
        video,
        tracks: converted_tracks,
        clips,
        extra: Map::new(),
    })];
    project.active_timeline_id = "TL1".to_owned();
    for (kind, count) in &converter.unsupported {
        converter.warnings.push(format!(
            "{count} CartCut {kind} element(s) had no Concat equivalent"
        ));
    }
    if converter.animation_keys > 0 {
        converter.warnings.push(format!(
            "{} CartCut animation key(s) were imported across {} clip(s)",
            converter.animation_keys, converter.animated
        ));
    }
    if !converter.flattened_groups.is_empty() {
        converter.warnings.push(format!(
            "{} CartCut group(s) were flattened into {} child clip(s)",
            converter.flattened_groups.len(),
            converter.parented_clips
        ));
    }
    for (property, count) in &converter.unsupported_animation {
        if let Some(property) = property.strip_suffix(" (missing authored keys)") {
            converter.warnings.push(format!(
                "{count} active CartCut {property} animation track(s) could not be imported because authored keys were missing"
            ));
        } else {
            converter.warnings.push(format!(
                "{count} active CartCut {property} animation track(s) had no Concat equivalent"
            ));
        }
    }
    if converter.decorated_media > 0 {
        converter.warnings.push(format!(
            "{} image/video clip(s) used CartCut border or shadow decoration; Concat currently keeps those on shapes only",
            converter.decorated_media
        ));
    }
    if converter.masks_imported > 0 {
        converter.warnings.push(format!(
            "{} static CartCut geometric mask(s) were imported",
            converter.masks_imported
        ));
    }
    if converter.rounded_pen_masks > 0 {
        converter.warnings.push(format!(
            "{} CartCut pen mask(s) used corner roundness; their authored path was kept but extra corner rounding was simplified",
            converter.rounded_pen_masks
        ));
    }
    let mapped_effects = converter.adjustments_imported
        + converter.legacy_filters_imported
        + converter.effects_imported;
    if mapped_effects > 0 {
        converter.warnings.push(format!(
            "{mapped_effects} CartCut colour adjustment, legacy filter, or effect block(s) were mapped to Concat effects"
        ));
    }
    for (effect, count) in &converter.simplified_effects {
        converter.warnings.push(format!(
            "{count} CartCut {effect} effect value(s) used the closest Concat equivalent"
        ));
    }
    for (effect, count) in &converter.unsupported_effects {
        converter.warnings.push(format!(
            "{count} CartCut {effect} effect or LUT reference(s) had no Concat equivalent"
        ));
    }
    if !converter.project_luts.is_empty() {
        converter.warnings.push(format!(
            "{} CartCut user LUT asset(s) were copied into the Concat project",
            converter.project_luts.len()
        ));
    }
    let project_luts: Vec<ProjectLut> = converter.project_luts.values().cloned().collect();
    let project_lut_ids: Vec<&str> = project_luts
        .iter()
        .map(|lut| lut.cartcut_id.as_str())
        .collect();
    let imported_clips = project.active().clips.len();
    project.extra.insert(
        "cartCutImport".to_owned(),
        json!({
            "source": source.to_string_lossy(),
            "schemaVersion": schema,
            "importedClips": imported_clips,
            "skippedElements": converter.skipped,
            "missingMedia": converter.missing_media,
            "masksImported": converter.masks_imported,
            "effectsImported": mapped_effects,
            "userLutsImported": project_lut_ids,
            "unsupportedEffects": converter.unsupported_effects,
            "unsupported": converter.unsupported,
            "warnings": converter.warnings,
        }),
    );
    Ok(Converted {
        name,
        settings,
        project,
        imported_clips,
        skipped_elements: converter.skipped,
        missing_media: converter.missing_media,
        warnings: converter.warnings,
        project_luts,
    })
}

fn read_json<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    required: bool,
) -> Result<Option<Value>, String> {
    let entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) if !required => return Ok(None),
        Err(zip::result::ZipError::FileNotFound) => {
            return Err(format!("the .ngt archive has no {name}"));
        }
        Err(error) => {
            return Err(format!(
                "could not read {name} from the .ngt archive: {error}"
            ));
        }
    };
    if entry.size() > MAX_JSON_ENTRY {
        return Err(format!("the .ngt {name} entry is too large"));
    }
    let mut text = String::new();
    entry
        .take(MAX_JSON_ENTRY + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("could not decode {name}: {error}"))?;
    if text.len() as u64 > MAX_JSON_ENTRY {
        return Err(format!("the .ngt {name} entry is too large"));
    }
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("the .ngt {name} entry is not valid JSON: {error}"))
}

fn video_settings(options: &Value) -> VideoSettings {
    let size = options.get("previewSize").unwrap_or(&Value::Null);
    let width = positive(size.get("w"), 1920.0)
        .round()
        .clamp(16.0, 16_384.0) as u32;
    let height = positive(size.get("h"), 1080.0)
        .round()
        .clamp(16.0, 16_384.0) as u32;
    let fps = positive(options.get("fps"), 60.0).round().clamp(1.0, 240.0) as i64;
    VideoSettings {
        width,
        height,
        rate_num: fps,
        rate_den: 1,
    }
}

fn convert_tracks(raw: &Value, elements: &Map<String, Value>) -> Vec<Track> {
    let mut rows: Vec<(i64, String, bool, bool)> = raw
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|track| {
            let id = text(track, "id", "").trim().to_owned();
            (!id.is_empty()).then(|| {
                (
                    number(track, "index", 0.0) as i64,
                    id,
                    !boolean(track, "hidden", false),
                    boolean(track, "muted", false),
                )
            })
        })
        .collect();
    rows.sort_by_key(|(index, ..)| *index);
    let mut seen = HashSet::new();
    let mut tracks: Vec<Track> = rows
        .into_iter()
        .filter(|(_, id, ..)| seen.insert(id.clone()))
        .map(|(_, id, visible, muted)| Track {
            id,
            visible,
            muted,
            extra: Map::new(),
        })
        .collect();
    for value in elements.values() {
        let id = text(value, "trackId", "").trim();
        if !id.is_empty() && seen.insert(id.to_owned()) {
            tracks.push(Track {
                id: id.to_owned(),
                ..Track::default()
            });
        }
    }
    tracks
}

struct Converter<'a> {
    source: &'a Path,
    video: VideoSettings,
    asset_paths: &'a Value,
    elements: &'a Map<String, Value>,
    track_ids: HashSet<String>,
    media: Vec<MediaItem>,
    media_ids: HashMap<String, String>,
    fonts: Vec<CustomFont>,
    font_paths: HashSet<String>,
    unsupported: BTreeMap<String, usize>,
    warnings: Vec<String>,
    skipped: usize,
    missing_media: usize,
    animated: usize,
    animation_keys: usize,
    unsupported_animation: BTreeMap<String, usize>,
    decorated_media: usize,
    flattened_groups: HashSet<String>,
    parented_clips: usize,
    masks_imported: usize,
    rounded_pen_masks: usize,
    adjustments_imported: usize,
    legacy_filters_imported: usize,
    effects_imported: usize,
    simplified_effects: BTreeMap<String, usize>,
    unsupported_effects: BTreeMap<String, usize>,
    available_luts: &'a HashMap<String, ProjectLut>,
    project_luts: BTreeMap<String, ProjectLut>,
}

impl<'a> Converter<'a> {
    fn new(
        source: &'a Path,
        video: VideoSettings,
        asset_paths: &'a Value,
        elements: &'a Map<String, Value>,
        available_luts: &'a HashMap<String, ProjectLut>,
    ) -> Self {
        Self {
            source,
            video,
            asset_paths,
            elements,
            track_ids: HashSet::new(),
            media: Vec::new(),
            media_ids: HashMap::new(),
            fonts: Vec::new(),
            font_paths: HashSet::new(),
            unsupported: BTreeMap::new(),
            warnings: Vec::new(),
            skipped: 0,
            missing_media: 0,
            animated: 0,
            animation_keys: 0,
            unsupported_animation: BTreeMap::new(),
            decorated_media: 0,
            flattened_groups: HashSet::new(),
            parented_clips: 0,
            masks_imported: 0,
            rounded_pen_masks: 0,
            adjustments_imported: 0,
            legacy_filters_imported: 0,
            effects_imported: 0,
            simplified_effects: BTreeMap::new(),
            unsupported_effects: BTreeMap::new(),
            available_luts,
            project_luts: BTreeMap::new(),
        }
    }

    fn track_for(&self, element: &Map<String, Value>) -> String {
        let held = element
            .get("trackId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());
        held.map(str::to_owned).unwrap_or_else(|| {
            format!(
                "CC-T{}",
                number_map(element, "priority", 0.0).max(0.0) as u64 + 1
            )
        })
    }

    fn element(&mut self, id: &str, element: &Map<String, Value>, track_id: &str) -> Option<Clip> {
        let mut clip = match element
            .get("filetype")
            .and_then(Value::as_str)
            .unwrap_or("")
        {
            "shape" => Some(self.shape(id, element, track_id)),
            "text" => Some(self.title(id, element, track_id)),
            "video" => self.media_clip(id, element, track_id, ClipKind::Video),
            "audio" => self.media_clip(id, element, track_id, ClipKind::Audio),
            "image" | "gif" => self.media_clip(id, element, track_id, ClipKind::Image),
            "effect" => self.effect_layer(id, element, track_id),
            "group" => return None,
            other => {
                let kind = if other.is_empty() { "unknown" } else { other };
                *self.unsupported.entry(kind.to_owned()).or_default() += 1;
                self.skipped += 1;
                None
            }
        }?;
        if clip.kind.renders_picture() {
            self.import_clip_effects(id, element, &mut clip);
            match import_mask(element, self.video) {
                Ok(Some(mask)) => {
                    if mask.shape == GeometricMaskShape::Pen && mask.roundness > 0.0 {
                        self.rounded_pen_masks += 1;
                    }
                    clip.mask = Some(mask);
                    self.masks_imported += 1;
                }
                Ok(None) => {}
                Err(reason) => self.warnings.push(format!(
                    "CartCut mask on element {id} was skipped: {reason}"
                )),
            }
        }
        let (parents, parent_ids) = parent_chain(self.elements, id);
        let animation = if parents.is_empty() {
            import_animation(&mut clip, element, self.video)
        } else {
            self.parented_clips += 1;
            self.flattened_groups.extend(parent_ids);
            import_parented_transform(&mut clip, element, &parents, self.video)
        };
        if animation.active {
            self.animated += 1;
        }
        self.animation_keys += animation.keys;
        for property in animation.unsupported {
            *self.unsupported_animation.entry(property).or_default() += 1;
        }
        Some(clip)
    }

    fn base_clip(
        &self,
        id: &str,
        element: &Map<String, Value>,
        track_id: &str,
        kind: ClipKind,
        name: String,
    ) -> Clip {
        let start = number_map(element, "startTime", 0.0).max(0.0) / 1000.0;
        let duration = number_map(element, "duration", 1000.0).max(1.0) / 1000.0;
        let mut clip = Clip::blank(id, track_id, kind, name, start, duration);
        let (width, height) = element_box(element, self.video);
        let (center_x, center_y) = element_center(element, width, height);
        clip.offset_x =
            (center_x - f64::from(self.video.width) / 2.0) / f64::from(self.video.width);
        clip.offset_y =
            (center_y - f64::from(self.video.height) / 2.0) / f64::from(self.video.height);
        clip.rotation = number_map(element, "rotation", 0.0);
        clip.scale = (number_map(element, "scale", 10.0) / 10.0).max(0.001);
        clip.opacity = (number_map(element, "opacity", 100.0) / 100.0).clamp(0.0, 1.0);
        clip.flip_h = boolean_map(element, "flipH", false);
        clip.flip_v = boolean_map(element, "flipV", false);
        clip.blend = blend_name(element.get("blend").and_then(Value::as_str));
        clip
    }

    fn shape(&mut self, id: &str, element: &Map<String, Value>, track_id: &str) -> Clip {
        let geometry_value = element.get("geometry").and_then(Value::as_object);
        let (mut geometry, inferred) = shape_geometry(geometry_value, element.get("shape"));
        let label = geometry.kind.label().to_owned();
        let mut clip = self.base_clip(id, element, track_id, ClipKind::Shape, label);
        let (width, height) = element_box(element, self.video);
        let shorter_edge = width.min(height).max(1.0);
        for radius in &mut geometry.corner_radii {
            *radius /= shorter_edge;
        }
        let fill = element
            .get("option")
            .and_then(|option| option.get("fillColor"))
            .and_then(Value::as_str)
            .unwrap_or("#ffffff")
            .to_owned();
        let stroke = decoration_stroke(element, self.video);
        let shadow = decoration_shadow(element, self.video);
        clip.shape = Some(
            ShapeStyle {
                geometry,
                fill,
                width: width / f64::from(self.video.width),
                height: height / f64::from(self.video.height),
                stroke,
                shadow,
            }
            .tidy(),
        );
        if inferred {
            self.warnings.push(format!(
                "shape {id} had only legacy point data; its closest parametric primitive was imported"
            ));
        }
        clip
    }

    fn title(&mut self, id: &str, element: &Map<String, Value>, track_id: &str) -> Clip {
        let content = element
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("Text")
            .to_owned();
        let name = content
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("Text")
            .chars()
            .take(48)
            .collect();
        let mut clip = self.base_clip(id, element, track_id, ClipKind::Text, name);
        let options = element.get("options").and_then(Value::as_object);
        let outline = options.and_then(|options| options.get("outline"));
        let background = element.get("background");
        let align = match options
            .and_then(|options| options.get("align"))
            .and_then(Value::as_str)
        {
            Some("left") => TextAlign::Left,
            Some("right") => TextAlign::Right,
            _ => TextAlign::Center,
        };
        let font_path = self.asset_path(id, "fontpath", text_map(element, "fontpath", ""));
        let font_family = text_map(element, "fontname", "Arial").to_owned();
        if !font_path.is_empty() && self.font_paths.insert(font_path.clone()) {
            self.fonts.push(CustomFont {
                family: font_family.clone(),
                path: font_path,
            });
        }
        let font_weight = text_map(element, "fontweight", "")
            .parse::<f64>()
            .ok()
            .filter(|weight| weight.is_finite())
            .unwrap_or_else(|| {
                if options.is_some_and(|value| boolean_map(value, "isBold", false)) {
                    700.0
                } else {
                    500.0
                }
            });
        let (box_width, box_height) = element_box(element, self.video);
        let background_color = if background.is_some_and(|value| boolean(value, "enable", false)) {
            color_with_opacity(
                text(background.unwrap_or(&Value::Null), "color", "#000000"),
                number(background.unwrap_or(&Value::Null), "opacity", 100.0) / 100.0,
            )
        } else {
            String::new()
        };
        clip.text = Some(
            TextStyle {
                content,
                font_family,
                font_size: number_map(element, "fontsize", 64.0) / f64::from(self.video.height),
                font_weight,
                italic: options.is_some_and(|value| boolean_map(value, "isItalic", false)),
                color: text_map(element, "textcolor", "#ffffff").to_owned(),
                align,
                opacity: (number_map(element, "textOpacity", 100.0) / 100.0).clamp(0.0, 1.0),
                stroke_width: if outline.is_some_and(|value| boolean(value, "enable", false)) {
                    number(outline.unwrap_or(&Value::Null), "size", 0.0)
                        / f64::from(self.video.height)
                } else {
                    0.0
                },
                stroke_color: text(outline.unwrap_or(&Value::Null), "color", "#000000").to_owned(),
                shadow: options
                    .and_then(|options| options.get("shadow"))
                    .is_some_and(|value| boolean(value, "enable", false)),
                background: background_color,
                background_radius: number(background.unwrap_or(&Value::Null), "radius", 0.0)
                    / f64::from(self.video.height),
                background_padding_x: number(background.unwrap_or(&Value::Null), "padding", 0.0)
                    / f64::from(self.video.height),
                background_padding_y: number(background.unwrap_or(&Value::Null), "padding", 0.0)
                    / f64::from(self.video.height),
                line_height: options
                    .and_then(|options| options.get("lineHeight"))
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite())
                    .unwrap_or(1.2),
                tracking: number_map(element, "letterSpacing", 0.0) / f64::from(self.video.height),
                max_width: box_width / f64::from(self.video.width),
                max_height: box_height / f64::from(self.video.height),
            }
            .tidy(),
        );
        clip
    }

    fn media_clip(
        &mut self,
        id: &str,
        element: &Map<String, Value>,
        track_id: &str,
        kind: ClipKind,
    ) -> Option<Clip> {
        let raw_path = text_map(element, "localpath", "");
        if raw_path.is_empty() || raw_path.starts_with("http:") || raw_path.starts_with("https:") {
            *self
                .unsupported
                .entry("remote media".to_owned())
                .or_default() += 1;
            self.skipped += 1;
            return None;
        }
        let path = self.asset_path(id, "localpath", raw_path);
        let media_kind = match kind {
            ClipKind::Video => MediaKind::Video,
            ClipKind::Audio => MediaKind::Audio,
            ClipKind::Image => MediaKind::Image,
            _ => return None,
        };
        let media_id = self.media_for(&path, media_kind, element);
        let name = Path::new(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(match kind {
                ClipKind::Video => "Video",
                ClipKind::Audio => "Audio",
                _ => "Image",
            })
            .to_owned();
        let mut clip = self.base_clip(id, element, track_id, kind, name);
        clip.media_id = media_id;
        let speed = number_map(element, "speed", 1.0).clamp(0.0625, 16.0);
        clip.speed = speed;
        clip.duration = (number_map(element, "duration", 1000.0).max(1.0) / 1000.0 / speed)
            .max(concat_project::model::ranges::MIN_CLIP_DURATION);
        clip.source_start = element
            .get("trim")
            .and_then(|trim| trim.get("startTime"))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .unwrap_or(0.0)
            .max(0.0)
            / 1000.0;
        clip.volume = 10.0_f64.powf(number_map(element, "volumeDb", 0.0) / 20.0);
        clip.muted = boolean_map(element, "audioDetached", false).then_some(true);
        clip.crop = crop_of(element.get("crop"));
        let (width, height) = element_box(element, self.video);
        let (native_width, native_height) = native_box(element, width, height);
        let fit = (f64::from(self.video.width) / native_width)
            .min(f64::from(self.video.height) / native_height);
        clip.stretch_x = width / (native_width * fit);
        clip.stretch_y = height / (native_height * fit);
        if element.get("stroke").is_some() || element.get("shadow").is_some() {
            self.decorated_media += 1;
        }
        Some(clip)
    }

    fn effect_layer(
        &mut self,
        id: &str,
        element: &Map<String, Value>,
        track_id: &str,
    ) -> Option<Clip> {
        let preset = text_map(element, "presetId", "").trim();
        let params = element.get("params").and_then(Value::as_object);
        let mapped = if preset.starts_with("com.user.lut.") {
            let Some(lut) = self.project_lut(preset) else {
                self.skipped += 1;
                return None;
            };
            let mut effect = AppliedFilter::new(lut.package_id);
            effect.params.insert("intensity".to_owned(), 100.0);
            MappedEffect {
                effect,
                strength: 1.0,
                simplified: false,
            }
        } else if let Some(mapped) = map_effect_preset(preset, params) {
            mapped
        } else {
            let name = if preset.is_empty() {
                "unknown preset"
            } else {
                preset
            };
            *self.unsupported_effects.entry(name.to_owned()).or_default() += 1;
            self.skipped += 1;
            return None;
        };
        let name = preset
            .strip_prefix("com.cartcut.")
            .unwrap_or(preset)
            .replace('-', " ");
        let start = number_map(element, "startTime", 0.0).max(0.0) / 1000.0;
        let duration = number_map(element, "duration", 1000.0).max(1.0) / 1000.0;
        let mut clip = Clip::blank(id, track_id, ClipKind::Layer, name, start, duration);
        clip.opacity =
            (number_map(element, "intensity", 100.0) / 100.0).clamp(0.0, 1.0) * mapped.strength;
        clip.video_effects.push(mapped.effect);
        if mapped.simplified {
            *self
                .simplified_effects
                .entry(effect_label(preset))
                .or_default() += 1;
        }
        self.effects_imported += 1;
        Some(clip)
    }

    fn import_clip_effects(&mut self, id: &str, element: &Map<String, Value>, clip: &mut Clip) {
        if let Some(adjust) = element.get("adjust").and_then(Value::as_object) {
            let (effects, simplified) = map_adjustments(adjust);
            if !effects.is_empty() {
                clip.video_effects.extend(effects);
                self.adjustments_imported += 1;
                if simplified {
                    *self
                        .simplified_effects
                        .entry("manual colour adjustment".to_owned())
                        .or_default() += 1;
                }
            }
        }

        if let Some(filter) = element.get("filter").and_then(Value::as_object)
            && boolean_map(filter, "enable", false)
            && let Some(list) = filter.get("list").and_then(Value::as_array)
        {
            for raw in list {
                let Some(raw) = raw.as_object() else {
                    continue;
                };
                let name = text_map(raw, "name", "");
                let value = text_map(raw, "value", "");
                match map_legacy_filter(name, value) {
                    Some((effect, simplified)) => {
                        clip.video_effects.push(effect);
                        self.legacy_filters_imported += 1;
                        if simplified {
                            *self
                                .simplified_effects
                                .entry(format!("legacy {name}"))
                                .or_default() += 1;
                        }
                    }
                    None => {
                        *self
                            .unsupported_effects
                            .entry(format!("legacy {name}"))
                            .or_default() += 1;
                    }
                }
            }
        }

        if let Some(lut) = element.get("lut").and_then(Value::as_object) {
            let preset = text_map(lut, "presetId", "");
            if preset != "com.cartcut.lut.identity" {
                let intensity = number_map(lut, "intensity", 100.0);
                let mapped = if preset.starts_with("com.user.lut.") {
                    self.project_lut(preset).map(|lut| {
                        let mut effect = AppliedFilter::new(lut.package_id);
                        effect
                            .params
                            .insert("intensity".to_owned(), intensity.clamp(0.0, 100.0));
                        effect
                    })
                } else {
                    map_lut(preset, intensity)
                };
                match mapped {
                    Some(effect) => {
                        clip.video_effects.push(effect);
                        self.effects_imported += 1;
                        *self
                            .simplified_effects
                            .entry(format!("LUT {}", effect_label(preset)))
                            .or_default() += 1;
                    }
                    None => {
                        *self
                            .unsupported_effects
                            .entry(format!("LUT {} on {id}", effect_label(preset)))
                            .or_default() += 1;
                    }
                }
            }
        }
    }

    /// Resolves a CartCut user LUT to the project-local Concat package that
    /// will be written after conversion, and remembers it exactly once.
    fn project_lut(&mut self, preset: &str) -> Option<ProjectLut> {
        let Some(lut) = self.available_luts.get(preset).cloned() else {
            *self
                .unsupported_effects
                .entry(format!("user LUT {}", effect_label(preset)))
                .or_default() += 1;
            return None;
        };
        self.project_luts
            .entry(lut.package_id.clone())
            .or_insert_with(|| lut.clone());
        Some(lut)
    }

    fn media_for(&mut self, path: &str, kind: MediaKind, element: &Map<String, Value>) -> String {
        let key = format!("{kind:?}\0{}", path.to_lowercase());
        if let Some(id) = self.media_ids.get(&key) {
            return id.clone();
        }
        let id = format!("m{}", self.media.len() + 1);
        let (element_width, element_height) = element_box(element, self.video);
        let (native_width, native_height) = native_box(element, element_width, element_height);
        let source_duration = number_map(
            element,
            "sourceDuration",
            number_map(element, "duration", 0.0),
        );
        let has_audio = kind == MediaKind::Video && boolean_map(element, "isExistAudio", false);
        let codec = element.get("codec");
        self.media.push(MediaItem {
            id: id.clone(),
            path: path.to_owned(),
            name: Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("Imported media")
                .to_owned(),
            duration: (source_duration > 0.0).then_some(source_duration / 1000.0),
            kind,
            width: (kind != MediaKind::Audio).then_some(native_width.round().max(1.0) as u32),
            height: (kind != MediaKind::Audio).then_some(native_height.round().max(1.0) as u32),
            frame_rate: (kind == MediaKind::Video).then_some(self.video.rate()),
            frame_rate_fraction: (kind == MediaKind::Video)
                .then(|| format!("{}/{}", self.video.rate_num, self.video.rate_den)),
            video_codec: codec
                .and_then(|codec| codec.get("video"))
                .and_then(Value::as_str)
                .filter(|codec| *codec != "default")
                .map(str::to_owned),
            audio_codec: codec
                .and_then(|codec| codec.get("audio"))
                .and_then(Value::as_str)
                .filter(|codec| *codec != "default")
                .map(str::to_owned),
            has_audio,
            ..MediaItem::default()
        });
        self.media_ids.insert(key, id.clone());
        if !Path::new(path).is_file() {
            self.missing_media += 1;
        }
        id
    }

    fn asset_path(&self, id: &str, field: &str, raw: &str) -> String {
        let absolute = local_path(raw);
        if Path::new(&absolute).is_file() {
            return absolute;
        }
        let entry = self
            .asset_paths
            .get("entries")
            .and_then(|entries| entries.get(id))
            .and_then(|entry| entry.get(field));
        let recorded_absolute = entry
            .and_then(|entry| entry.get("abs"))
            .and_then(Value::as_str)
            .map(local_path);
        let relative = entry
            .and_then(|entry| entry.get("rel"))
            .and_then(Value::as_str);
        if recorded_absolute
            .as_deref()
            .is_some_and(|held| held == absolute)
            && let Some(relative) = relative
            && let Some(parent) = self.source.parent()
        {
            let candidate = parent.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
        absolute
    }
}

/// Likely CartCut user-preset roots on this machine, plus a `presets` folder
/// beside the archive for projects moved together with their custom looks.
fn cartcut_preset_roots(source: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(parent) = source.parent() {
        roots.push(parent.join("presets"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
        for app in ["CartCut", "cartcut-app", "com.cartesiancs.cartcut"] {
            roots.push(appdata.join(app).join("presets"));
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        for app in ["CartCut", "cartcut-app", "com.cartesiancs.cartcut"] {
            roots.push(home.join(".config").join(app).join("presets"));
            roots.push(
                home.join("Library")
                    .join("Application Support")
                    .join(app)
                    .join("presets"),
            );
        }
    }
    let mut seen = HashSet::new();
    roots.retain(|root| seen.insert(root.clone()));
    roots
}

/// Reads CartCut's user preset manifests. Only validated 3D `.cube` sources
/// are offered: CartCut also accepts 3DL and image LUTs, while Concat's LUT
/// renderer deliberately accepts the portable `.cube` interchange format.
fn scan_cartcut_luts(roots: &[PathBuf]) -> HashMap<String, ProjectLut> {
    let mut found = HashMap::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut folders: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        folders.sort();
        for folder in folders {
            let Ok(manifest_text) = std::fs::read_to_string(folder.join("manifest.json")) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_str::<Value>(&manifest_text) else {
                continue;
            };
            if manifest.get("kind").and_then(Value::as_str) != Some("lut") {
                continue;
            }
            let Some(id) = manifest
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| id.starts_with("com.user.lut."))
            else {
                continue;
            };
            let render = manifest.get("render");
            if render
                .and_then(|render| render.get("type"))
                .and_then(Value::as_str)
                != Some("lut")
            {
                continue;
            }
            let Some(source) = render
                .and_then(|render| render.get("source"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|source| safe_cube_name(source))
            else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(folder.join(source)) else {
                continue;
            };
            if concat_effects::cube::parse(&text).is_err() {
                continue;
            }
            let name = manifest
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(id)
                .to_owned();
            found.entry(id.to_owned()).or_insert_with(|| ProjectLut {
                cartcut_id: id.to_owned(),
                package_id: format!("cartcut.{}", lut_slug(id)),
                name,
                text,
            });
        }
    }
    found
}

fn safe_cube_name(source: &str) -> bool {
    let path = Path::new(source);
    !path.is_absolute()
        && path.components().count() == 1
        && path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("cube"))
}

fn lut_slug(id: &str) -> String {
    let mut slug = id
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    slug.truncate(64);
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "user-lut".to_owned()
    } else {
        slug
    }
}

fn write_project_luts(root: &Path, luts: &[ProjectLut]) -> Result<(), String> {
    if luts.is_empty() {
        return Ok(());
    }
    let effects = root.join("effects");
    for lut in luts {
        concat_effects::cube::write_package(&effects, &lut.package_id, &lut.name, &lut.text)
            .map_err(|error| format!("could not copy CartCut LUT {}: {error}", lut.cartcut_id))?;
    }
    Ok(())
}

#[derive(Clone)]
struct MappedEffect {
    effect: AppliedFilter,
    /// Multiplied into the effect layer's 0..1 intensity.
    strength: f64,
    simplified: bool,
}

fn map_effect_preset(preset: &str, params: Option<&Map<String, Value>>) -> Option<MappedEffect> {
    let empty = Map::new();
    let params = params.unwrap_or(&empty);
    let number = |key: &str, fallback: f64| number_map(params, key, fallback);
    let mut strength = 1.0;
    let mut simplified = false;
    let (id, values): (&str, Vec<(&str, f64)>) = match effect_label(preset).as_str() {
        "bleach-bypass" => {
            strength = number("amount", 0.7).clamp(0.0, 1.0);
            ("concat.bleach-bypass", vec![])
        }
        "bloom" => {
            simplified = true;
            (
                "concat.glow",
                vec![("amount", number("amount", 0.7) / 3.0 * 100.0)],
            )
        }
        "channel-mixer-bw" => {
            simplified = true;
            ("concat.black-white", vec![])
        }
        "chromatic-aberration" => (
            "concat.chromatic-aberration",
            vec![("shift", number("amount", 0.004) * 1000.0)],
        ),
        "digital-glitch" => {
            simplified = true;
            (
                "concat.rgb-glitch",
                vec![
                    ("amount", number("amount", 0.4) * 100.0),
                    ("frequency", number("rate", 8.0)),
                ],
            )
        }
        "duotone" => {
            simplified = true;
            (
                "concat.duotone",
                vec![("amount", number("contrast", 1.0) / 3.0 * 100.0)],
            )
        }
        "dust-scratches" => {
            simplified = true;
            (
                "concat.dust",
                vec![(
                    "amount",
                    (number("dust", 0.4) + number("scratches", 0.35)) * 50.0,
                )],
            )
        }
        "edge-detect" => {
            simplified = true;
            (
                "concat.neon-edges",
                vec![("amount", number("strength", 1.5) / 6.0 * 100.0)],
            )
        }
        "exposure-contrast" => (
            "concat.adjust",
            vec![
                ("exposure", number("exposure", 0.2)),
                ("contrast", (number("contrast", 1.3) - 1.0) * 100.0),
            ],
        ),
        "faded-film" => {
            simplified = true;
            (
                "concat.film",
                vec![
                    ("grain", number("rolloff", 0.4) * 100.0),
                    ("warmth", number("fade", 0.3) * 100.0),
                ],
            )
        }
        "film-grain" => (
            "concat.film-grain",
            vec![("amount", number("amount", 0.08) * 100.0)],
        ),
        "flicker" => {
            simplified = true;
            (
                "concat.neon-flicker",
                vec![
                    ("rate", number("rate", 8.0)),
                    ("min_opacity", (1.0 - number("amount", 0.25)) * 100.0),
                ],
            )
        }
        "gaussian-blur" => (
            "concat.gaussian-blur",
            vec![("radius", number("radius", 8.0))],
        ),
        "halation" => (
            "concat.halation",
            vec![
                ("amount", number("amount", 0.5) * 50.0),
                ("radius", number("radius", 20.0)),
            ],
        ),
        "halftone" => {
            simplified = true;
            (
                "concat.halftone",
                vec![("size", 720.0 / number("dots", 90.0).max(1.0))],
            )
        }
        "invert" => ("concat.invert", vec![]),
        "kaleidoscope" => {
            simplified = params.len() > 1;
            (
                "concat.kaleidoscope",
                vec![("segments", number("segments", 6.0))],
            )
        }
        "lens-distortion" => {
            simplified = true;
            (
                "concat.fisheye",
                vec![("strength", number("k1", 0.25) * 100.0)],
            )
        }
        "light-sweep" => {
            simplified = true;
            (
                "concat.shine-sweep",
                vec![
                    ("width", number("width", 0.18) * 100.0),
                    ("speed", 1.0 / number("period", 3.0).max(0.2)),
                ],
            )
        }
        "mirror" => {
            simplified = true;
            ("concat.mirror", vec![])
        }
        "motion-blur" => {
            simplified = params.contains_key("angle");
            (
                "concat.motion-blur",
                vec![("length", number("length", 24.0))],
            )
        }
        "pixelate" => ("concat.pixelate", vec![("size", number("size", 16.0))]),
        "posterize" => ("concat.posterize", vec![("levels", number("levels", 6.0))]),
        "radial-blur" => {
            simplified = true;
            (
                "concat.motion-blur",
                vec![("length", number("amount", 0.15) * 60.0)],
            )
        }
        "saturation" => {
            simplified = params.contains_key("vibrance");
            (
                "concat.adjust",
                vec![("saturation", (number("saturation", 1.4) - 1.0) * 50.0)],
            )
        }
        "scanlines" => {
            simplified = true;
            (
                "concat.scanlines",
                vec![
                    ("strength", number("depth", 0.4) * 100.0),
                    ("pitch", 1080.0 / number("lines", 240.0).max(1.0)),
                ],
            )
        }
        "sepia" => {
            strength = number("amount", 1.0).clamp(0.0, 1.0);
            ("concat.sepia", vec![])
        }
        "sharpen" => {
            simplified = params.contains_key("radius");
            ("concat.sharpen", vec![("amount", number("amount", 0.8))])
        }
        "split-tone" => {
            simplified = true;
            (
                "concat.duotone",
                vec![("amount", number("amount", 0.5) * 100.0)],
            )
        }
        "static-noise" => {
            simplified = true;
            (
                "concat.film-grain",
                vec![("amount", number("amount", 0.35) * 40.0)],
            )
        }
        "strobe" => {
            simplified = true;
            (
                "concat.strobe-flash",
                vec![
                    ("strength", (1.0 - number("duty", 0.5)) * 100.0),
                    ("frequency", number("rate", 6.0)),
                ],
            )
        }
        "teal-orange" => {
            simplified = true;
            (
                "concat.teal-orange",
                vec![
                    ("amount", number("strength", 0.6) / 1.5 * 100.0),
                    ("skin", number("skinProtect", 0.5) * 100.0),
                ],
            )
        }
        "temperature" => (
            "concat.adjust",
            vec![
                ("temperature", 6500.0 + number("temperature", 0.35) * 3500.0),
                ("tint", number("tint", 0.0) * 100.0),
            ],
        ),
        "threshold" => {
            simplified = params.len() > 1;
            (
                "concat.threshold",
                vec![("level", number("level", 0.5) * 100.0)],
            )
        }
        "tilt-shift" => {
            simplified = true;
            (
                "concat.tilt-shift",
                vec![
                    ("blur", number("radius", 10.0) / 60.0 * 100.0),
                    ("position", number("focus", 0.5) * 100.0),
                ],
            )
        }
        "vhs" => {
            simplified = true;
            (
                "concat.vhs",
                vec![
                    ("bleed", number("bleed", 0.5) * 100.0),
                    ("lines", number("tracking", 0.4) * 100.0),
                ],
            )
        }
        "vignette" => {
            simplified = params.len() > 1;
            (
                "concat.vignette",
                vec![("strength", number("amount", 0.6) * 100.0)],
            )
        }
        _ => return None,
    };
    let mut effect = AppliedFilter::new(id);
    effect.params.extend(
        values
            .into_iter()
            .filter(|(_, value)| value.is_finite())
            .map(|(key, value)| (key.to_owned(), value)),
    );
    Some(MappedEffect {
        effect,
        strength,
        simplified,
    })
}

fn map_adjustments(adjust: &Map<String, Value>) -> (Vec<AppliedFilter>, bool) {
    let held = |key: &str| number_map(adjust, key, 0.0);
    let mut effect = AppliedFilter::new("concat.adjust");
    let mut simplified = false;
    for (source, target, convert) in [
        ("temperature", "temperature", 45.0),
        ("tint", "tint", 1.0),
        ("saturation", "saturation", 1.0),
        ("contrast", "contrast", 1.0),
        ("highlights", "highlights", 1.0),
        ("shadows", "shadows", 1.0),
        ("whites", "whites", 1.0),
        ("blacks", "blacks", 1.0),
        ("fade", "fade", 1.0),
    ] {
        let value = held(source);
        if value != 0.0 {
            let value = if source == "temperature" {
                6500.0 + value * convert
            } else {
                value * convert
            };
            effect.params.insert(target.to_owned(), value);
        }
    }
    let exposure = held("exposure");
    if exposure != 0.0 {
        effect.params.insert("exposure".to_owned(), exposure / 50.0);
    }
    let brilliance = held("brilliance");
    if brilliance != 0.0 {
        effect
            .params
            .insert("brightness".to_owned(), brilliance * 0.5);
        simplified = true;
    }
    let sharpen = held("sharpen");
    let clarity = held("clarity");
    if sharpen != 0.0 || clarity != 0.0 {
        effect.params.insert(
            "sharpen".to_owned(),
            (sharpen + clarity * 0.5).clamp(0.0, 100.0),
        );
        simplified |= clarity != 0.0;
    }
    let vignette = held("vignette");
    if vignette > 0.0 {
        effect
            .params
            .insert("vignette".to_owned(), vignette.clamp(0.0, 100.0));
    } else if vignette < 0.0 {
        simplified = true;
    }

    let mut effects = Vec::new();
    if !effect.params.is_empty() {
        effects.push(effect);
    }
    let particles = held("particles");
    if particles > 0.0 {
        let mut grain = AppliedFilter::new("concat.film-grain");
        grain
            .params
            .insert("amount".to_owned(), (particles * 0.18).clamp(2.0, 40.0));
        effects.push(grain);
        simplified = true;
    }
    (effects, simplified)
}

fn map_legacy_filter(name: &str, value: &str) -> Option<(AppliedFilter, bool)> {
    let field = |key: &str, fallback: f64| keyed_number(value, key).unwrap_or(fallback);
    let (id, params, simplified): (&str, Vec<(&str, f64)>, bool) = match name {
        "blur" => (
            "concat.gaussian-blur",
            vec![("radius", field("f", 1.0))],
            false,
        ),
        "radialblur" => (
            "concat.motion-blur",
            vec![("length", field("f", 1.0) * 4.0)],
            true,
        ),
        "chromakey" => {
            let red = field("r", 0.0);
            let green = field("g", 255.0);
            let blue = field("b", 0.0);
            let blue_key = blue > green && blue > red;
            (
                if blue_key {
                    "concat.blue-screen"
                } else {
                    "concat.green-screen"
                },
                vec![("similarity", field("f", 0.5) * 100.0), ("softness", 10.0)],
                (!blue_key && (red != 0.0 || green != 255.0 || blue != 0.0))
                    || (blue_key && (red != 0.0 || green != 0.0 || blue != 255.0)),
            )
        }
        _ => return None,
    };
    let mut effect = AppliedFilter::new(id);
    effect.params.extend(
        params
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value)),
    );
    Some((effect, simplified))
}

fn map_lut(preset: &str, intensity: f64) -> Option<AppliedFilter> {
    let id = match effect_label(preset).as_str() {
        "teal-orange" | "blockbuster" => "concat.teal-orange",
        "golden-hour" | "sunset-glow" => "concat.golden-hour",
        "super-eight" | "tape-transfer" => "concat.super-8",
        "winter-blue" | "arctic" => "concat.winter-cool",
        "mono-neutral" => "concat.mono",
        "mono-contrast" => "concat.high-contrast-mono",
        "vivid-pop" | "vivid-punch" => "concat.vivid",
        "cool-soft" | "cool-punch" => "concat.cool",
        "warm-soft" | "warm-punch" | "tungsten-warm" => "concat.warm",
        "cyber-neon" | "night-city" => "concat.cyberpunk",
        "neon-pop" => "concat.vaporwave",
        _ => return None,
    };
    let mut effect = AppliedFilter::new(id);
    effect
        .params
        .insert("intensity".to_owned(), intensity.clamp(0.0, 100.0));
    Some(effect)
}

fn keyed_number(value: &str, key: &str) -> Option<f64> {
    value.split(':').find_map(|field| {
        let (held, value) = field.split_once('=')?;
        (held == key)
            .then(|| value.parse::<f64>().ok())
            .flatten()
            .filter(|value| value.is_finite())
    })
}

fn effect_label(preset: &str) -> String {
    preset
        .strip_prefix("com.cartcut.lut.")
        .or_else(|| preset.strip_prefix("com.user.lut."))
        .or_else(|| preset.strip_prefix("com.cartcut."))
        .unwrap_or(preset)
        .to_owned()
}

fn shape_geometry(
    raw: Option<&Map<String, Value>>,
    points: Option<&Value>,
) -> (ShapeGeometry, bool) {
    let inferred = raw.is_none();
    let kind = match raw
        .and_then(|geometry| geometry.get("kind"))
        .and_then(Value::as_str)
    {
        Some("ellipse") => ShapeKind::Ellipse,
        Some("polygon") => {
            if raw.and_then(|g| g.get("count")).and_then(Value::as_u64) == Some(3) {
                ShapeKind::Triangle
            } else {
                ShapeKind::Polygon
            }
        }
        Some("star") => ShapeKind::Star,
        Some("rectangle") => ShapeKind::Rectangle,
        _ => match points.and_then(Value::as_array).map(Vec::len).unwrap_or(4) {
            3 => ShapeKind::Triangle,
            4 => ShapeKind::Rectangle,
            count if count >= 24 => ShapeKind::Ellipse,
            _ => ShapeKind::Polygon,
        },
    };
    let count = raw
        .and_then(|geometry| geometry.get("count"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| points.and_then(Value::as_array).map(Vec::len).unwrap_or(5) as u64);
    let radius = raw.and_then(|geometry| geometry.get("radius"));
    let mut radii = [0.0; 4];
    match radius {
        Some(Value::Array(values)) => {
            for (index, value) in values.iter().take(4).enumerate() {
                radii[index] = value.as_f64().filter(|n| n.is_finite()).unwrap_or(0.0);
            }
        }
        Some(value) => radii.fill(value.as_f64().filter(|n| n.is_finite()).unwrap_or(0.0)),
        None => {}
    }
    let geometry = ShapeGeometry {
        kind,
        sides: count.clamp(3, 64) as u32,
        inner_ratio: raw
            .and_then(|geometry| geometry.get("innerRatio"))
            .and_then(Value::as_f64)
            .unwrap_or(0.5),
        // CartCut radii are converted to fractions later, after the authored
        // element box is known. Store pixels temporarily here.
        corner_radii: radii,
        arc_start: raw
            .and_then(|geometry| geometry.get("arc"))
            .and_then(|arc| arc.get("start"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        arc_sweep: raw
            .and_then(|geometry| geometry.get("arc"))
            .and_then(|arc| arc.get("sweep"))
            .and_then(Value::as_f64)
            .unwrap_or(360.0),
        hole_ratio: raw
            .and_then(|geometry| geometry.get("hole"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    };
    (geometry, inferred)
}

fn decoration_stroke(element: &Map<String, Value>, video: VideoSettings) -> Option<ShapeStroke> {
    let stroke = element.get("stroke")?;
    if !boolean(stroke, "enable", false) {
        return None;
    }
    Some(ShapeStroke {
        color: text(stroke, "color", "#ffffff").to_owned(),
        width: number(stroke, "width", 0.0) / f64::from(video.width.min(video.height)),
        opacity: number(stroke, "opacity", 100.0) / 100.0,
        align: match text(stroke, "align", "center") {
            "inner" => ShapeStrokeAlign::Inner,
            "outer" => ShapeStrokeAlign::Outer,
            _ => ShapeStrokeAlign::Center,
        },
    })
}

fn decoration_shadow(element: &Map<String, Value>, video: VideoSettings) -> Option<ShapeShadow> {
    let shadow = element.get("shadow")?;
    if !boolean(shadow, "enable", false) {
        return None;
    }
    Some(ShapeShadow {
        color: text(shadow, "color", "#000000").to_owned(),
        opacity: number(shadow, "opacity", 100.0) / 100.0,
        offset_x: number(shadow, "offsetX", 0.0) / f64::from(video.width),
        offset_y: number(shadow, "offsetY", 0.0) / f64::from(video.height),
        blur: number(shadow, "blur", 0.0) / f64::from(video.width.min(video.height)),
    })
}

fn element_box(element: &Map<String, Value>, video: VideoSettings) -> (f64, f64) {
    (
        number_map(element, "width", f64::from(video.width)).max(1.0),
        number_map(element, "height", f64::from(video.height)).max(1.0),
    )
}

fn native_box(element: &Map<String, Value>, width: f64, height: f64) -> (f64, f64) {
    let origin = element.get("origin");
    (
        origin
            .and_then(|origin| origin.get("width"))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(width),
        origin
            .and_then(|origin| origin.get("height"))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(height),
    )
}

fn element_center(element: &Map<String, Value>, width: f64, height: f64) -> (f64, f64) {
    let location = element.get("location");
    (
        location
            .and_then(|location| location.get("x"))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .unwrap_or(0.0)
            + width / 2.0,
        location
            .and_then(|location| location.get("y"))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .unwrap_or(0.0)
            + height / 2.0,
    )
}

fn crop_of(raw: Option<&Value>) -> Option<Crop> {
    let raw = raw?;
    let x = number(raw, "x", 0.0);
    let y = number(raw, "y", 0.0);
    let width = number(raw, "width", 1.0);
    let height = number(raw, "height", 1.0);
    let crop = Crop {
        left: x,
        top: y,
        right: 1.0 - x - width,
        bottom: 1.0 - y - height,
    }
    .tidy();
    (!crop.is_none()).then_some(crop)
}

/// Reads CartCut's clip-local mask. Static values are losslessly normalised
/// into fractions of the element box; active mask animation tracks are
/// reported by the common animation importer until Concat has mask keyframes.
fn import_mask(
    element: &Map<String, Value>,
    video: VideoSettings,
) -> Result<Option<GeometricMask>, &'static str> {
    let Some(raw) = element.get("mask") else {
        return Ok(None);
    };
    let Some(raw) = raw.as_object() else {
        return Err("the mask record was not an object");
    };
    let shape = match text_map(raw, "shape", "") {
        "rectangle" => GeometricMaskShape::Rectangle,
        "star" => GeometricMaskShape::Star,
        "heart" => GeometricMaskShape::Heart,
        "pen" => GeometricMaskShape::Pen,
        _ => return Err("its shape was unknown"),
    };
    let location = raw.get("location").and_then(Value::as_object);
    let size = raw.get("size").and_then(Value::as_object);
    let (box_width, box_height) = element_box(element, video);
    let path = if shape == GeometricMaskShape::Pen {
        let Some(nodes) = raw.get("path").and_then(Value::as_array) else {
            return Err("a pen mask had no path");
        };
        let parsed: Option<Vec<_>> = nodes
            .iter()
            .map(|node| {
                let node = node.as_object()?;
                Some(GeometricMaskNode {
                    point: mask_pair(node.get("p")?)?,
                    incoming: optional_mask_pair(node.get("cs"))?,
                    outgoing: optional_mask_pair(node.get("ce"))?,
                })
            })
            .collect();
        let Some(parsed) = parsed else {
            return Err("a pen mask contained an invalid path node");
        };
        if parsed.len() < 3 {
            return Err("a pen mask had fewer than three path nodes");
        }
        parsed
    } else {
        Vec::new()
    };

    Ok(Some(
        GeometricMask {
            shape,
            location: [
                location.map_or(50.0, |value| number_map(value, "x", 50.0)) / 100.0,
                location.map_or(50.0, |value| number_map(value, "y", 50.0)) / 100.0,
            ],
            size: [
                size.map_or(100.0, |value| number_map(value, "width", 100.0))
                    .max(0.0)
                    / 100.0,
                size.map_or(100.0, |value| number_map(value, "height", 100.0))
                    .max(0.0)
                    / 100.0,
            ],
            rotation: number_map(raw, "rotation", 0.0),
            feather: number_map(raw, "feather", 0.0).max(0.0) / box_width.max(1.0),
            roundness: (number_map(raw, "roundness", 0.0) / 100.0).clamp(0.0, 1.0),
            invert: boolean_map(raw, "invert", false),
            box_aspect: box_width / box_height.max(1.0),
            path,
        }
        .tidy(),
    ))
}

fn mask_pair(raw: &Value) -> Option<[f64; 2]> {
    let pair = raw.as_array()?;
    Some([finite_number(pair.first()?)?, finite_number(pair.get(1)?)?])
}

fn optional_mask_pair(raw: Option<&Value>) -> Option<Option<[f64; 2]>> {
    match raw {
        Some(raw) => mask_pair(raw).map(Some),
        None => Some(None),
    }
}

#[derive(Default)]
struct AnimationImport {
    active: bool,
    keys: usize,
    unsupported: Vec<String>,
}

#[derive(Clone, Copy)]
struct CartCutKey {
    linear: bool,
    p: [f64; 2],
    cs: [f64; 2],
    ce: [f64; 2],
}

const MAX_GROUP_DEPTH: usize = 8;
const MAX_FLATTEN_SAMPLES: usize = 36_000;

#[derive(Clone, Default)]
struct SampleLane {
    authored: Vec<CartCutKey>,
    baked: Vec<[f64; 2]>,
}

impl SampleLane {
    fn from_track(track: Option<&Value>, lane: &str, baked_lane: &str) -> Self {
        Self {
            authored: cartcut_keys(track.and_then(|track| track.get(lane))),
            baked: baked_pairs(track.and_then(|track| track.get(baked_lane))),
        }
    }

    fn has_values(&self) -> bool {
        !self.authored.is_empty() || !self.baked.is_empty()
    }

    fn sample(&self, at: f64, fallback: f64) -> f64 {
        if !self.baked.is_empty() {
            return nearest_baked(&self.baked, at);
        }
        sample_authored(&self.authored, at).unwrap_or(fallback)
    }
}

#[derive(Clone, Default)]
struct SampleTrack {
    active: bool,
    x: SampleLane,
    y: SampleLane,
}

impl SampleTrack {
    fn new(animation: Option<&Map<String, Value>>, property: &str) -> Self {
        let track = animation.and_then(|animation| animation.get(property));
        Self {
            active: track.is_some_and(|track| boolean(track, "isActivate", false)),
            x: SampleLane::from_track(track, "x", "ax"),
            y: SampleLane::from_track(track, "y", "ay"),
        }
    }

    fn x(&self, at: Option<f64>, fallback: f64) -> f64 {
        if self.active {
            at.map_or(fallback, |at| self.x.sample(at, fallback))
        } else {
            fallback
        }
    }

    fn y(&self, at: Option<f64>, fallback: f64) -> f64 {
        if self.active {
            at.map_or(fallback, |at| self.y.sample(at, fallback))
        } else {
            fallback
        }
    }

    fn animated(&self) -> bool {
        self.active && (self.x.has_values() || self.y.has_values())
    }
}

#[derive(Clone)]
struct TransformSource {
    start_ms: f64,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    rotation: f64,
    scale: f64,
    opacity: f64,
    position_track: SampleTrack,
    scale_track: SampleTrack,
    rotation_track: SampleTrack,
    opacity_track: SampleTrack,
    size_track: SampleTrack,
}

impl TransformSource {
    fn new(element: &Map<String, Value>) -> Self {
        let animation = element.get("animation").and_then(Value::as_object);
        let (width, height) = (
            number_map(element, "width", 0.0).max(0.0),
            number_map(element, "height", 0.0).max(0.0),
        );
        let location = element.get("location");
        Self {
            start_ms: number_map(element, "startTime", 0.0),
            x: number(location.unwrap_or(&Value::Null), "x", 0.0),
            y: number(location.unwrap_or(&Value::Null), "y", 0.0),
            width,
            height,
            rotation: number_map(element, "rotation", 0.0),
            scale: number_map(element, "scale", 10.0),
            opacity: number_map(element, "opacity", 100.0),
            position_track: SampleTrack::new(animation, "position"),
            scale_track: SampleTrack::new(animation, "scale"),
            rotation_track: SampleTrack::new(animation, "rotation"),
            opacity_track: SampleTrack::new(animation, "opacity"),
            size_track: SampleTrack::new(animation, "size"),
        }
    }

    fn animated(&self) -> bool {
        self.position_track.animated()
            || self.scale_track.animated()
            || self.rotation_track.animated()
            || self.opacity_track.animated()
            || self.size_track.animated()
    }

    fn sample(&self, cursor_ms: f64) -> LocalTransform {
        let local = (cursor_ms >= self.start_ms).then_some(cursor_ms - self.start_ms);
        LocalTransform {
            x: self.position_track.x(local, self.x),
            y: self.position_track.y(local, self.y),
            width: self.size_track.x(local, self.width).max(0.0),
            height: self.size_track.y(local, self.height).max(0.0),
            rotation: self.rotation_track.x(local, self.rotation),
            scale: (self.scale_track.x(local, self.scale) / 10.0).max(0.001),
            opacity: self.opacity_track.x(local, self.opacity).clamp(0.0, 100.0),
        }
    }
}

#[derive(Clone, Copy)]
struct LocalTransform {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    rotation: f64,
    scale: f64,
    opacity: f64,
}

#[derive(Clone, Copy)]
struct Matrix {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Matrix {
    const IDENTITY: Matrix = Matrix {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn local(sample: LocalTransform) -> Matrix {
        let theta = sample.rotation.to_radians();
        let (sin, cos) = theta.sin_cos();
        let a = sample.scale * cos;
        let b = sample.scale * sin;
        let c = -sample.scale * sin;
        let d = sample.scale * cos;
        let cx = sample.width / 2.0;
        let cy = sample.height / 2.0;
        Matrix {
            a,
            b,
            c,
            d,
            e: sample.x + cx - (a * cx + c * cy),
            f: sample.y + cy - (b * cx + d * cy),
        }
    }

    fn multiply(self, next: Matrix) -> Matrix {
        Matrix {
            a: self.a * next.a + self.c * next.b,
            b: self.b * next.a + self.d * next.b,
            c: self.a * next.c + self.c * next.d,
            d: self.b * next.c + self.d * next.d,
            e: self.a * next.e + self.c * next.f + self.e,
            f: self.b * next.e + self.d * next.f + self.f,
        }
    }

    fn point(self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }
}

#[derive(Clone, Copy)]
struct WorldTransform {
    offset_x: f64,
    offset_y: f64,
    scale: f64,
    rotation: f64,
    opacity: f64,
}

fn parent_chain<'a>(
    elements: &'a Map<String, Value>,
    element_id: &str,
) -> (Vec<&'a Map<String, Value>>, Vec<String>) {
    let mut parents = Vec::new();
    let mut ids = Vec::new();
    let mut seen = HashSet::from([element_id.to_owned()]);
    let mut cursor = element_id;
    while parents.len() < MAX_GROUP_DEPTH {
        let Some(parent_id) = elements
            .get(cursor)
            .and_then(|element| element.get("parentId"))
            .and_then(Value::as_str)
            .filter(|parent| !parent.is_empty())
        else {
            break;
        };
        if !seen.insert(parent_id.to_owned()) {
            break;
        }
        let Some(parent) = elements.get(parent_id).and_then(Value::as_object) else {
            break;
        };
        if text_map(parent, "filetype", "") != "group" {
            break;
        }
        parents.push(parent);
        ids.push(parent_id.to_owned());
        cursor = parent_id;
    }
    parents.reverse();
    ids.reverse();
    (parents, ids)
}

fn import_parented_transform(
    clip: &mut Clip,
    element: &Map<String, Value>,
    parents: &[&Map<String, Value>],
    video: VideoSettings,
) -> AnimationImport {
    let mut sources: Vec<TransformSource> = parents
        .iter()
        .map(|parent| TransformSource::new(parent))
        .collect();
    sources.push(TransformSource::new(element));
    let animated = sources.iter().any(TransformSource::animated);
    let start_ms = number_map(element, "startTime", 0.0);
    let duration_ms = clip.duration * 1000.0;
    let samples = if animated {
        sampled_world_transforms(&sources, start_ms, duration_ms, video)
    } else {
        vec![world_transform(&sources, start_ms, video)]
    };

    if let Some(first) = samples.first().copied() {
        clip.offset_x = first.offset_x;
        clip.offset_y = first.offset_y;
        clip.scale = first.scale;
        clip.rotation = first.rotation;
        clip.opacity = first.opacity;
    }

    let mut imported = AnimationImport {
        active: animated,
        ..AnimationImport::default()
    };
    if animated && samples.len() > 1 {
        imported.keys += append_world_keys(clip, &samples, KeyProperty::OffsetX, |sample| {
            sample.offset_x
        });
        imported.keys += append_world_keys(clip, &samples, KeyProperty::OffsetY, |sample| {
            sample.offset_y
        });
        imported.keys +=
            append_world_keys(clip, &samples, KeyProperty::Scale, |sample| sample.scale);
        imported.keys += append_world_keys(clip, &samples, KeyProperty::Rotation, |sample| {
            sample.rotation
        });
        imported.keys += append_world_keys(clip, &samples, KeyProperty::Opacity, |sample| {
            sample.opacity
        });
    }
    imported.unsupported = animation_issues(element);
    imported
}

fn sampled_world_transforms(
    sources: &[TransformSource],
    start_ms: f64,
    duration_ms: f64,
    video: VideoSettings,
) -> Vec<WorldTransform> {
    let frames = ((duration_ms.max(1.0) / 1000.0) * video.rate())
        .ceil()
        .clamp(1.0, MAX_FLATTEN_SAMPLES as f64) as usize;
    (0..=frames)
        .map(|frame| {
            let local_ms = duration_ms * frame as f64 / frames as f64;
            world_transform(sources, start_ms + local_ms, video)
        })
        .collect()
}

fn world_transform(
    sources: &[TransformSource],
    cursor_ms: f64,
    video: VideoSettings,
) -> WorldTransform {
    let mut matrix = Matrix::IDENTITY;
    let mut opacity = 1.0;
    let mut rotation = 0.0;
    let mut child = LocalTransform {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
        rotation: 0.0,
        scale: 1.0,
        opacity: 100.0,
    };
    for source in sources {
        child = source.sample(cursor_ms);
        matrix = matrix.multiply(Matrix::local(child));
        opacity *= child.opacity / 100.0;
        rotation += child.rotation;
    }
    let (center_x, center_y) = matrix.point(child.width / 2.0, child.height / 2.0);
    let last = sources.last().expect("a parented transform has its child");
    let width_factor = if last.width > 0.0 {
        child.width / last.width
    } else {
        1.0
    };
    let height_factor = if last.height > 0.0 {
        child.height / last.height
    } else {
        1.0
    };
    let size_factor = (width_factor.max(0.0) * height_factor.max(0.0)).sqrt();
    WorldTransform {
        offset_x: (center_x - f64::from(video.width) / 2.0) / f64::from(video.width),
        offset_y: (center_y - f64::from(video.height) / 2.0) / f64::from(video.height),
        scale: matrix.a.hypot(matrix.b) * size_factor,
        rotation,
        opacity: opacity.clamp(0.0, 1.0),
    }
}

fn append_world_keys(
    clip: &mut Clip,
    samples: &[WorldTransform],
    property: KeyProperty,
    value: impl Fn(WorldTransform) -> f64,
) -> usize {
    let first = value(samples[0]);
    if !samples
        .iter()
        .skip(1)
        .any(|sample| (value(*sample) - first).abs() > 1e-9)
    {
        return 0;
    }
    let denominator = (samples.len() - 1) as f64;
    clip.keys
        .extend(samples.iter().enumerate().map(|(index, sample)| ClipKey {
            property,
            at: index as f64 / denominator,
            value: value(*sample),
            ease: KeyEase::LINEAR,
        }));
    samples.len()
}

fn animation_issues(element: &Map<String, Value>) -> Vec<String> {
    let Some(animation) = element.get("animation").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut issues = HashSet::new();
    for (property, track) in animation {
        if !boolean(track, "isActivate", false) {
            continue;
        }
        match property.as_str() {
            "position" => {
                let x = SampleLane::from_track(Some(track), "x", "ax");
                let y = SampleLane::from_track(Some(track), "y", "ay");
                if !x.has_values() || !y.has_values() {
                    issues.insert("position (missing authored keys)".to_owned());
                }
            }
            "scale" | "rotation" | "opacity" => {
                if !SampleLane::from_track(Some(track), "x", "ax").has_values() {
                    issues.insert(format!("{property} (missing authored keys)"));
                }
            }
            other => {
                issues.insert(other.to_owned());
            }
        }
    }
    let mut issues: Vec<String> = issues.into_iter().collect();
    issues.sort();
    issues
}

fn import_animation(
    clip: &mut Clip,
    element: &Map<String, Value>,
    video: VideoSettings,
) -> AnimationImport {
    let Some(animation) = element.get("animation").and_then(Value::as_object) else {
        return AnimationImport::default();
    };
    let mut imported = AnimationImport::default();
    let mut unsupported = HashSet::new();
    let duration_ms = clip.duration * 1000.0;
    let (width, height) = element_box(element, video);
    let mut effect_targets = HashSet::new();

    // An effect layer's intensity is its whole-frame opacity in Concat. Do it
    // before the `fx:*` lanes so this universal control wins the opacity target
    // when a simplified preset also folds one of its parameters into strength.
    if clip.kind == ClipKind::Layer
        && let Some(track) = animation.get("intensity")
        && boolean(track, "isActivate", false)
    {
        imported.active = true;
        let strength = map_effect_preset(
            text_map(element, "presetId", ""),
            element.get("params").and_then(Value::as_object),
        )
        .map_or(1.0, |mapped| mapped.strength);
        let count = append_animation_lane(
            clip,
            track,
            "x",
            KeyProperty::Opacity,
            duration_ms,
            |value| (value / 100.0).clamp(0.0, 1.0) * strength,
        );
        imported.keys += count;
        if count == 0 {
            unsupported.insert("intensity (missing authored keys)".to_owned());
        } else {
            effect_targets.insert(EFFECT_OPACITY_TARGET.to_owned());
        }
    }

    for (name, track) in animation {
        if !boolean(track, "isActivate", false) {
            continue;
        }
        imported.active = true;
        match name.as_str() {
            "intensity" if clip.kind == ClipKind::Layer => {}
            property if clip.kind == ClipKind::Layer && property.starts_with("fx:") => {
                match append_effect_animation_lane(
                    clip,
                    element,
                    track,
                    property,
                    duration_ms,
                    &mut effect_targets,
                ) {
                    Ok(count) => imported.keys += count,
                    Err(EffectLaneError::MissingKeys) => {
                        unsupported.insert(format!("{property} (missing authored keys)"));
                    }
                    Err(EffectLaneError::NoEquivalent) => {
                        unsupported.insert(property.to_owned());
                    }
                    Err(EffectLaneError::SharedTarget) => {
                        unsupported.insert(format!("{property} (shared mapped parameter)"));
                    }
                }
            }
            "position" => {
                let x = append_animation_lane(
                    clip,
                    track,
                    "x",
                    KeyProperty::OffsetX,
                    duration_ms,
                    |value| {
                        (value + width / 2.0 - f64::from(video.width) / 2.0)
                            / f64::from(video.width)
                    },
                );
                let y = append_animation_lane(
                    clip,
                    track,
                    "y",
                    KeyProperty::OffsetY,
                    duration_ms,
                    |value| {
                        (value + height / 2.0 - f64::from(video.height) / 2.0)
                            / f64::from(video.height)
                    },
                );
                imported.keys += x + y;
                if x == 0 || y == 0 {
                    unsupported.insert("position (missing authored keys)".to_owned());
                }
            }
            "scale" => {
                let count = append_animation_lane(
                    clip,
                    track,
                    "x",
                    KeyProperty::Scale,
                    duration_ms,
                    |value| value / 10.0,
                );
                imported.keys += count;
                if count == 0 {
                    unsupported.insert("scale (missing authored keys)".to_owned());
                }
            }
            "rotation" => {
                let count = append_animation_lane(
                    clip,
                    track,
                    "x",
                    KeyProperty::Rotation,
                    duration_ms,
                    |value| value,
                );
                imported.keys += count;
                if count == 0 {
                    unsupported.insert("rotation (missing authored keys)".to_owned());
                }
            }
            "opacity" => {
                let count = append_animation_lane(
                    clip,
                    track,
                    "x",
                    KeyProperty::Opacity,
                    duration_ms,
                    |value| value / 100.0,
                );
                imported.keys += count;
                if count == 0 {
                    unsupported.insert("opacity (missing authored keys)".to_owned());
                }
            }
            other => {
                unsupported.insert(other.to_owned());
            }
        }
    }

    imported.unsupported = unsupported.into_iter().collect();
    imported.unsupported.sort();
    imported
}

const EFFECT_OPACITY_TARGET: &str = "@layer-opacity";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EffectLaneError {
    MissingKeys,
    NoEquivalent,
    SharedTarget,
}

/// Imports one CartCut `fx:<key>` lane through the same preset mapping used for
/// its static value. This preserves Concat's parameter units (for example,
/// CartCut bloom amount `0..3` becomes Concat glow amount `0..100`) instead of
/// copying source numbers into unrelated knobs.
fn append_effect_animation_lane(
    clip: &mut Clip,
    element: &Map<String, Value>,
    track: &Value,
    property: &str,
    duration_ms: f64,
    claimed: &mut HashSet<String>,
) -> Result<usize, EffectLaneError> {
    if !duration_ms.is_finite() || duration_ms <= 0.0 {
        return Err(EffectLaneError::MissingKeys);
    }
    let source = property
        .strip_prefix("fx:")
        .filter(|source| !source.is_empty())
        .ok_or(EffectLaneError::NoEquivalent)?;
    let raw_params = element
        .get("params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let fallback = raw_params
        .get(source)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .ok_or(EffectLaneError::NoEquivalent)?;
    let preset = text_map(element, "presetId", "");
    let base = map_effect_preset(preset, Some(&raw_params)).ok_or(EffectLaneError::NoEquivalent)?;
    let keys: Vec<CartCutKey> = cartcut_keys(track.get("x"))
        .into_iter()
        .filter(|key| (0.0..=duration_ms).contains(&key.p[0]))
        .collect();
    if keys.is_empty() {
        return Err(EffectLaneError::MissingKeys);
    }

    let mut mapped = Vec::with_capacity(keys.len());
    for key in &keys {
        mapped.push(
            effect_with_param(preset, &raw_params, source, key.p[1])
                .ok_or(EffectLaneError::NoEquivalent)?,
        );
    }

    // A constant authored lane is still a real lane. Probe either side of its
    // stored fallback so its mapped destination can be identified even when
    // every authored key happens to equal the static value.
    let mut probes = mapped.clone();
    for value in [fallback + 1.0, fallback - 1.0, fallback * 1.1 + 0.1] {
        if value.is_finite()
            && let Some(probe) = effect_with_param(preset, &raw_params, source, value)
        {
            probes.push(probe);
        }
    }
    let mut targets = HashSet::new();
    for probe in &probes {
        mapped_effect_targets(&base, probe, &mut targets);
    }
    if targets.is_empty() {
        return Err(EffectLaneError::NoEquivalent);
    }
    if targets.iter().any(|target| claimed.contains(target)) {
        return Err(EffectLaneError::SharedTarget);
    }
    if mapped.iter().any(|held| held.effect.id != base.effect.id) {
        return Err(EffectLaneError::NoEquivalent);
    }

    let static_intensity = (number_map(element, "intensity", 100.0) / 100.0).clamp(0.0, 1.0);
    let mut ordered_targets: Vec<String> = targets.into_iter().collect();
    ordered_targets.sort();
    for target in &ordered_targets {
        let mut previous: Option<&CartCutKey> = None;
        if target == EFFECT_OPACITY_TARGET {
            for (key, held) in keys.iter().zip(&mapped) {
                clip.keys.push(ClipKey {
                    property: KeyProperty::Opacity,
                    at: (key.p[0] / duration_ms).clamp(0.0, 1.0),
                    value: static_intensity * held.strength,
                    ease: previous.map_or(KeyEase::LINEAR, |before| segment_ease(before, key)),
                });
                previous = Some(key);
            }
        } else {
            let run = clip
                .video_effects
                .first_mut()
                .ok_or(EffectLaneError::NoEquivalent)?
                .keys
                .entry(target.clone())
                .or_default();
            for (key, held) in keys.iter().zip(&mapped) {
                let value = held
                    .effect
                    .params
                    .get(target)
                    .copied()
                    .or_else(|| base.effect.params.get(target).copied())
                    .ok_or(EffectLaneError::NoEquivalent)?;
                run.push(ParamKey {
                    at: (key.p[0] / duration_ms).clamp(0.0, 1.0),
                    value,
                    ease: previous.map_or(KeyEase::LINEAR, |before| segment_ease(before, key)),
                });
                previous = Some(key);
            }
        }
        claimed.insert(target.clone());
    }
    Ok(keys.len() * ordered_targets.len())
}

fn effect_with_param(
    preset: &str,
    params: &Map<String, Value>,
    source: &str,
    value: f64,
) -> Option<MappedEffect> {
    if !value.is_finite() {
        return None;
    }
    let mut params = params.clone();
    params.insert(source.to_owned(), Value::from(value));
    map_effect_preset(preset, Some(&params))
}

fn mapped_effect_targets(base: &MappedEffect, held: &MappedEffect, targets: &mut HashSet<String>) {
    if (base.strength - held.strength).abs() > 1e-9 {
        targets.insert(EFFECT_OPACITY_TARGET.to_owned());
    }
    for (key, value) in &held.effect.params {
        if base
            .effect
            .params
            .get(key)
            .is_none_or(|base| (base - value).abs() > 1e-9)
        {
            targets.insert(key.clone());
        }
    }
}

fn append_animation_lane(
    clip: &mut Clip,
    track: &Value,
    lane: &str,
    property: KeyProperty,
    duration_ms: f64,
    convert: impl Fn(f64) -> f64,
) -> usize {
    if !duration_ms.is_finite() || duration_ms <= 0.0 {
        return 0;
    }
    let keys = cartcut_keys(track.get(lane));
    let mut previous = None;
    let mut count = 0;
    for key in keys
        .into_iter()
        .filter(|key| (0.0..=duration_ms).contains(&key.p[0]))
    {
        let value = convert(key.p[1]);
        if !value.is_finite() {
            continue;
        }
        clip.keys.push(ClipKey {
            property,
            at: (key.p[0] / duration_ms).clamp(0.0, 1.0),
            value,
            ease: previous
                .as_ref()
                .map_or(KeyEase::LINEAR, |before| segment_ease(before, &key)),
        });
        previous = Some(key);
        count += 1;
    }
    count
}

fn cartcut_keys(raw: Option<&Value>) -> Vec<CartCutKey> {
    let mut keys: Vec<CartCutKey> = raw
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|raw| {
            let p = pair(raw.get("p"))?;
            Some(CartCutKey {
                linear: raw.get("type").and_then(Value::as_str) == Some("linear"),
                p,
                cs: pair(raw.get("cs")).unwrap_or(p),
                ce: pair(raw.get("ce")).unwrap_or(p),
            })
        })
        .collect();
    keys.sort_by(|a, b| a.p[0].total_cmp(&b.p[0]));
    let mut unique: Vec<CartCutKey> = Vec::with_capacity(keys.len());
    for key in keys {
        if unique.last().is_some_and(|held| held.p[0] == key.p[0]) {
            *unique.last_mut().unwrap() = key;
        } else {
            unique.push(key);
        }
    }
    unique
}

fn baked_pairs(raw: Option<&Value>) -> Vec<[f64; 2]> {
    let mut pairs: Vec<[f64; 2]> = raw
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| pair(Some(entry)))
        .collect();
    pairs.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let mut unique: Vec<[f64; 2]> = Vec::with_capacity(pairs.len());
    for pair in pairs {
        if unique.last().is_some_and(|held| held[0] == pair[0]) {
            *unique.last_mut().unwrap() = pair;
        } else {
            unique.push(pair);
        }
    }
    unique
}

fn nearest_baked(samples: &[[f64; 2]], at: f64) -> f64 {
    let upper = samples.partition_point(|sample| sample[0] <= at);
    if upper == 0 {
        return samples[0][1];
    }
    if upper == samples.len() {
        return samples[samples.len() - 1][1];
    }
    let before = samples[upper - 1];
    let after = samples[upper];
    if at - before[0] <= after[0] - at {
        before[1]
    } else {
        after[1]
    }
}

fn sample_authored(keys: &[CartCutKey], at: f64) -> Option<f64> {
    let first = keys.first()?;
    if at <= first.p[0] {
        return Some(first.p[1]);
    }
    let last = keys.last().unwrap();
    if at >= last.p[0] {
        return Some(last.p[1]);
    }
    let upper = keys.partition_point(|key| key.p[0] <= at);
    let before = keys[upper - 1];
    let after = keys[upper];
    let duration = after.p[0] - before.p[0];
    if duration <= f64::EPSILON {
        return Some(after.p[1]);
    }
    if before.linear {
        let progress = (at - before.p[0]) / duration;
        return Some(before.p[1] + (after.p[1] - before.p[1]) * progress);
    }

    let x0 = before.p[0];
    let x3 = after.p[0];
    let x1 = before.ce[0].clamp(x0, x3);
    let x2 = after.cs[0].clamp(x0, x3);
    let mut low = 0.0;
    let mut high = 1.0;
    for _ in 0..32 {
        let middle = (low + high) / 2.0;
        if cubic(x0, x1, x2, x3, middle) < at {
            low = middle;
        } else {
            high = middle;
        }
    }
    let progress = (low + high) / 2.0;
    Some(cubic(
        before.p[1],
        before.ce[1],
        after.cs[1],
        after.p[1],
        progress,
    ))
}

fn cubic(a: f64, b: f64, c: f64, d: f64, at: f64) -> f64 {
    let inverse = 1.0 - at;
    inverse * inverse * inverse * a
        + 3.0 * inverse * inverse * at * b
        + 3.0 * inverse * at * at * c
        + at * at * at * d
}

fn pair(raw: Option<&Value>) -> Option<[f64; 2]> {
    let raw = raw?.as_array()?;
    let time = finite_number(raw.first()?)?;
    let value = finite_number(raw.get(1)?)?;
    Some([time, value])
}

fn finite_number(raw: &Value) -> Option<f64> {
    raw.as_f64()
        .or_else(|| raw.as_str()?.parse().ok())
        .filter(|value| value.is_finite())
}

fn segment_ease(previous: &CartCutKey, current: &CartCutKey) -> KeyEase {
    if previous.linear {
        return KeyEase::LINEAR;
    }
    let time = current.p[0] - previous.p[0];
    if time <= f64::EPSILON {
        return KeyEase::LINEAR;
    }
    let x1 = (previous.ce[0] - previous.p[0]) / time;
    let x2 = (current.cs[0] - previous.p[0]) / time;
    let value = current.p[1] - previous.p[1];
    let (y1, y2) = if value.abs() <= f64::EPSILON {
        (0.0, 1.0)
    } else {
        (
            (previous.ce[1] - previous.p[1]) / value,
            (current.cs[1] - previous.p[1]) / value,
        )
    };
    KeyEase([x1, y1, x2, y2]).sane()
}

fn blend_name(raw: Option<&str>) -> String {
    match raw.unwrap_or("source-over") {
        "source-over" => String::new(),
        "lighter" => "add".to_owned(),
        "multiply" | "screen" | "lighten" | "darken" => raw.unwrap().to_owned(),
        _ => String::new(),
    }
}

fn color_with_opacity(color: &str, opacity: f64) -> String {
    let color = color.trim();
    let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    if color.len() == 7 && color.starts_with('#') {
        format!("{color}{alpha:02x}")
    } else {
        color.to_owned()
    }
}

fn local_path(raw: &str) -> String {
    let Some(encoded) = raw.strip_prefix("file:///") else {
        return raw.to_owned();
    };
    let mut bytes = Vec::with_capacity(encoded.len());
    let source = encoded.as_bytes();
    let mut at = 0;
    while at < source.len() {
        if source[at] == b'%'
            && at + 2 < source.len()
            && let (Some(high), Some(low)) = (hex(source[at + 1]), hex(source[at + 2]))
        {
            bytes.push(high * 16 + low);
            at += 3;
        } else {
            bytes.push(source[at]);
            at += 1;
        }
    }
    let decoded = String::from_utf8_lossy(&bytes).into_owned();
    if cfg!(windows) {
        decoded.replace('/', "\\")
    } else {
        format!("/{decoded}")
    }
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn positive(value: Option<&Value>, fallback: f64) -> f64 {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(fallback)
}

fn number(value: &Value, key: &str, fallback: f64) -> f64 {
    value
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(fallback)
}

fn number_map(value: &Map<String, Value>, key: &str, fallback: f64) -> f64 {
    value
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(fallback)
}

fn boolean(value: &Value, key: &str, fallback: bool) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(fallback)
}

fn boolean_map(value: &Map<String, Value>, key: &str, fallback: bool) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(fallback)
}

fn text<'a>(value: &'a Value, key: &str, fallback: &'a str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or(fallback)
}

fn text_map<'a>(value: &'a Map<String, Value>, key: &str, fallback: &'a str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn scratch(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("concat-cartcut-{label}-{}", std::process::id()))
    }

    fn archive(path: &Path, timeline: Value, options: Value) {
        let file = File::create(path).expect("archive file");
        let mut zip = ZipWriter::new(file);
        let options_zip =
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, value) in [
            ("project.json", json!({ "schemaVersion": 2 })),
            ("timeline.json", timeline),
            (
                "tracks.json",
                json!([{ "id": "video-1", "kind": "video", "index": 0 }]),
            ),
            ("renderOptions.json", options),
            ("assetPaths.json", json!({ "version": 1, "entries": {} })),
        ] {
            zip.start_file(name, options_zip).expect("entry");
            zip.write_all(serde_json::to_string(&value).unwrap().as_bytes())
                .expect("entry bytes");
        }
        zip.finish().expect("finished archive");
    }

    fn identity_cube() -> String {
        let mut text = "TITLE \"Portable\"\nLUT_3D_SIZE 2\n".to_owned();
        for blue in 0..2 {
            for green in 0..2 {
                for red in 0..2 {
                    text.push_str(&format!("{red} {green} {blue}\n"));
                }
            }
        }
        text
    }

    #[test]
    fn cartcut_shape_geometry_and_decoration_are_mapped() {
        let root = scratch("shape");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("poster.ngt");
        archive(
            &source,
            json!({
                "card": {
                    "filetype": "shape", "trackId": "video-1", "startTime": 500,
                    "duration": 2500, "location": { "x": 160, "y": 90 },
                    "width": 320, "height": 180, "opacity": 80, "rotation": 15,
                    "geometry": {
                        "kind": "ellipse", "arc": { "start": 20, "sweep": 210 },
                        "hole": 0.4, "radius": [18, 9, 0, 4.5]
                    },
                    "option": { "fillColor": "#112233" },
                    "stroke": { "enable": true, "width": 8, "color": "#abcdef", "opacity": 75, "align": "outer" },
                    "shadow": { "enable": true, "offsetX": 16, "offsetY": 9, "blur": 12, "color": "#000000", "opacity": 50 }
                }
            }),
            json!({ "previewSize": { "w": 1280, "h": 720 }, "fps": 30 }),
        );

        let converted = read(&source).expect("converts");
        let clip = &converted.project.active().clips[0];
        let shape = clip.shape.as_ref().expect("shape style");
        assert_eq!(shape.geometry.kind, ShapeKind::Ellipse);
        assert_eq!(shape.geometry.arc_start, 20.0);
        assert_eq!(shape.geometry.arc_sweep, 210.0);
        assert_eq!(shape.geometry.hole_ratio, 0.4);
        assert_eq!(shape.geometry.corner_radii, [0.1, 0.05, 0.0, 0.025]);
        assert_eq!(shape.fill, "#112233");
        assert_eq!(
            shape.stroke.as_ref().unwrap().align,
            ShapeStrokeAlign::Outer
        );
        assert!((shape.stroke.as_ref().unwrap().width - 8.0 / 720.0).abs() < 1e-9);
        assert!((shape.shadow.as_ref().unwrap().offset_x - 16.0 / 1280.0).abs() < 1e-9);
        assert!((clip.start - 0.5).abs() < 1e-9);
        assert!((clip.duration - 2.5).abs() < 1e-9);
        assert!((clip.opacity - 0.8).abs() < 1e-9);
        assert!((clip.offset_x - -0.25).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn media_and_text_units_are_converted() {
        let root = scratch("media-text");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let media = root.join("clip.mp4");
        std::fs::write(&media, b"not probed during import").unwrap();
        let source = root.join("mixed.ngt");
        archive(
            &source,
            json!({
                "video": {
                    "filetype": "video", "trackId": "video-1", "priority": 1,
                    "localpath": media.to_string_lossy(), "startTime": 1000,
                    "duration": 4000, "speed": 2, "sourceDuration": 10000,
                    "trim": { "startTime": 1000, "endTime": 5000 },
                    "location": { "x": 100, "y": 50 }, "width": 320, "height": 180,
                    "origin": { "width": 1920, "height": 1080 },
                    "scale": 12, "opacity": 75, "rotation": 20, "isExistAudio": true,
                    "crop": { "x": 0.1, "y": 0.2, "width": 0.7, "height": 0.6 }
                },
                "title": {
                    "filetype": "text", "trackId": "video-1", "priority": 2,
                    "startTime": 0, "duration": 3000, "location": { "x": 200, "y": 100 },
                    "width": 400, "height": 120, "text": "Hello CartCut",
                    "textcolor": "#fedcba", "fontsize": 72, "fontname": "Inter",
                    "fontweight": "600", "fontpath": "", "letterSpacing": 3,
                    "options": {
                        "isBold": false, "isItalic": true, "align": "left",
                        "lineHeight": 1.4,
                        "outline": { "enable": true, "size": 4, "color": "#123456" },
                        "shadow": { "enable": true }
                    },
                    "background": {
                        "enable": true, "color": "#010203", "opacity": 50,
                        "padding": 12, "radius": 8
                    }
                }
            }),
            json!({ "previewSize": { "w": 1280, "h": 720 }, "fps": 30 }),
        );

        let converted = read(&source).expect("converts");
        assert_eq!(converted.missing_media, 0);
        let video = converted
            .project
            .active()
            .clips
            .iter()
            .find(|clip| clip.kind == ClipKind::Video)
            .unwrap();
        assert_eq!(video.source_start, 1.0);
        assert_eq!(video.duration, 2.0);
        assert_eq!(video.speed, 2.0);
        assert_eq!(video.scale, 1.2);
        assert_eq!(video.stretch_x, 0.25);
        assert_eq!(video.stretch_y, 0.25);
        assert_eq!(video.opacity, 0.75);
        assert_eq!(video.crop.unwrap().left, 0.1);
        assert!(converted.project.media[0].has_audio);

        let title = converted
            .project
            .active()
            .clips
            .iter()
            .find(|clip| clip.kind == ClipKind::Text)
            .unwrap();
        let style = title.text.as_ref().unwrap();
        assert_eq!(style.content, "Hello CartCut");
        assert_eq!(style.align, TextAlign::Left);
        assert_eq!(style.font_weight, 600.0);
        assert!(style.italic);
        assert_eq!(style.background, "#01020380");
        assert!((style.font_size - 0.1).abs() < 1e-9);
        assert!((style.stroke_width - 4.0 / 720.0).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn import_writes_a_separate_openable_concat_project() {
        let root = scratch("writes");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("simple.ngt");
        archive(
            &source,
            json!({
                "triangle": {
                    "filetype": "shape", "trackId": "video-1", "startTime": 0,
                    "duration": 1000, "location": { "x": 0, "y": 0 },
                    "width": 100, "height": 100,
                    "geometry": { "kind": "polygon", "count": 3 },
                    "option": { "fillColor": "#ffffff" }
                }
            }),
            json!({ "previewSize": { "w": 640, "h": 360 }, "fps": 24 }),
        );
        let before = std::fs::read(&source).unwrap();
        let report = import(&source).expect("imports");
        assert_eq!(report.imported_clips, 1);
        assert_eq!(
            std::fs::read(&source).unwrap(),
            before,
            "source stays untouched"
        );
        let document = projects::read_document(&report.info.path)
            .expect("read result")
            .expect("document");
        let project = concat_project::from_document(&document).expect("Concat document");
        assert_eq!(project.active().video.width, 640);
        assert_eq!(project.active().video.rate_num, 24);
        assert_eq!(project.extra["cartCutImport"]["importedClips"], json!(1));
        assert_eq!(
            project.extra["cartCutImport"]["source"],
            json!(source.to_string_lossy())
        );
        assert_eq!(
            project.active().clips[0]
                .shape
                .as_ref()
                .unwrap()
                .geometry
                .kind,
            ShapeKind::Triangle
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn user_lut_is_copied_into_the_project_and_referenced_by_both_forms() {
        let root = scratch("user-lut");
        let _ = std::fs::remove_dir_all(&root);
        let preset = root.join("presets").join("lut-my-look");
        std::fs::create_dir_all(&preset).unwrap();
        std::fs::write(preset.join("look.cube"), identity_cube()).unwrap();
        std::fs::write(
            preset.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "schema": 1,
                "id": "com.user.lut.my-look",
                "kind": "lut",
                "name": "My Portable Look",
                "render": { "type": "lut", "source": "look.cube" }
            }))
            .unwrap(),
        )
        .unwrap();
        let unsafe_preset = root.join("presets").join("lut-unsafe");
        std::fs::create_dir_all(&unsafe_preset).unwrap();
        std::fs::write(
            unsafe_preset.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "schema": 1,
                "id": "com.user.lut.not-installed",
                "kind": "lut",
                "name": "Unsafe Look",
                "render": { "type": "lut", "source": "../lut-my-look/look.cube" }
            }))
            .unwrap(),
        )
        .unwrap();
        let source = root.join("portable.ngt");
        archive(
            &source,
            json!({
                "graded": {
                    "filetype": "shape", "trackId": "video-1", "startTime": 0,
                    "duration": 1000, "location": { "x": 0, "y": 0 },
                    "width": 100, "height": 100, "option": { "fillColor": "#ffffff" },
                    "lut": { "presetId": "com.user.lut.my-look", "intensity": 62 }
                },
                "layer": {
                    "filetype": "effect", "trackId": "video-2", "startTime": 0,
                    "duration": 1000, "presetId": "com.user.lut.my-look",
                    "params": {}, "intensity": 40
                },
                "missing": {
                    "filetype": "shape", "trackId": "video-1", "startTime": 1000,
                    "duration": 1000, "location": { "x": 0, "y": 0 },
                    "width": 100, "height": 100, "option": { "fillColor": "#ffffff" },
                    "lut": { "presetId": "com.user.lut.not-installed", "intensity": 100 }
                }
            }),
            json!({ "previewSize": { "w": 640, "h": 360 }, "fps": 30 }),
        );

        let report = import(&source).expect("imports");
        let package_id = "cartcut.com-user-lut-my-look";
        let package = Path::new(&report.info.path)
            .join("effects")
            .join(package_id);
        assert!(package.join("effect.toml").is_file());
        assert!(package.join("effect.wgsl").is_file());
        assert!(package.join("look.cube").is_file());

        let document = projects::read_document(&report.info.path)
            .expect("read result")
            .expect("document");
        let project = concat_project::from_document(&document).expect("Concat document");
        let graded = project
            .active()
            .clips
            .iter()
            .find(|clip| clip.id == "graded")
            .unwrap();
        assert_eq!(graded.video_effects[0].id, package_id);
        assert_eq!(graded.video_effects[0].params["intensity"], 62.0);
        let layer = project
            .active()
            .clips
            .iter()
            .find(|clip| clip.id == "layer")
            .unwrap();
        assert_eq!(layer.video_effects[0].id, package_id);
        assert_eq!(layer.video_effects[0].params["intensity"], 100.0);
        assert_eq!(layer.opacity, 0.4);
        assert_eq!(
            project.extra["cartCutImport"]["userLutsImported"],
            json!(["com.user.lut.my-look"])
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| { warning.contains("1 CartCut user LUT asset(s) were copied") })
        );
        assert!(report.warnings.iter().any(|warning| {
            warning.contains("user LUT not-installed") && warning.contains("no Concat equivalent")
        }));

        let mut catalogue = concat_effects::Catalogue::new();
        assert!(
            catalogue
                .load_dir(&Path::new(&report.info.path).join("effects"))
                .is_empty()
        );
        assert!(
            !catalogue
                .video_chain(&[AppliedFilter::new(package_id)])
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn nested_group_transforms_are_flattened_into_the_child() {
        let root = scratch("groups-static");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("grouped.ngt");
        archive(
            &source,
            json!({
                "outer": {
                    "filetype": "group", "trackId": "video-1", "startTime": 0,
                    "duration": 2000, "location": { "x": 100, "y": 50 },
                    "width": 400, "height": 200, "scale": 20, "rotation": 0,
                    "opacity": 50, "name": "Outer"
                },
                "inner": {
                    "filetype": "group", "trackId": "video-1", "parentId": "outer",
                    "startTime": 0, "duration": 2000, "location": { "x": 20, "y": 10 },
                    "width": 200, "height": 100, "scale": 10, "rotation": 90,
                    "opacity": 80, "name": "Inner"
                },
                "child": {
                    "filetype": "shape", "trackId": "video-1", "parentId": "inner",
                    "startTime": 0, "duration": 2000, "location": { "x": 10, "y": 20 },
                    "width": 100, "height": 50, "scale": 10, "rotation": 30,
                    "opacity": 50, "option": { "fillColor": "#ffffff" }
                }
            }),
            json!({ "previewSize": { "w": 1000, "h": 500 }, "fps": 30 }),
        );

        let converted = read(&source).expect("converts");
        assert_eq!(converted.imported_clips, 1);
        assert_eq!(converted.skipped_elements, 0);
        let clip = &converted.project.active().clips[0];
        assert!((clip.offset_x - -0.35).abs() < 1e-9);
        assert!((clip.offset_y - -0.52).abs() < 1e-9);
        assert!((clip.scale - 2.0).abs() < 1e-9);
        assert!((clip.rotation - 120.0).abs() < 1e-9);
        assert!((clip.opacity - 0.2).abs() < 1e-9);
        assert!(clip.keys.is_empty());
        assert!(converted.warnings.iter().any(|warning| {
            warning.contains("2 CartCut group(s) were flattened into 1 child clip")
        }));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn animated_parent_transform_is_sampled_into_world_keys() {
        let root = scratch("groups-animated");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("animated-group.ngt");
        let linear = |time, value| {
            json!({
                "type": "linear", "p": [time, value],
                "cs": [time, value], "ce": [time, value]
            })
        };
        archive(
            &source,
            json!({
                "group": {
                    "filetype": "group", "trackId": "video-1", "startTime": 0,
                    "duration": 1000, "location": { "x": 100, "y": 50 },
                    "width": 200, "height": 100, "scale": 10, "rotation": 0,
                    "opacity": 100, "name": "Turn",
                    "animation": {
                        "rotation": {
                            "isActivate": true,
                            "x": [linear(0, 0), linear(1000, 450)],
                            "ax": [[0, 0], [500, 225], [1000, 450]]
                        }
                    }
                },
                "child": {
                    "filetype": "shape", "trackId": "video-1", "parentId": "group",
                    "startTime": 0, "duration": 1000, "location": { "x": 0, "y": 0 },
                    "width": 100, "height": 50, "scale": 10, "rotation": 0,
                    "opacity": 100, "option": { "fillColor": "#ffffff" }
                }
            }),
            json!({ "previewSize": { "w": 1000, "h": 500 }, "fps": 2 }),
        );

        let converted = read(&source).expect("converts");
        let clip = &converted.project.active().clips[0];
        let x: Vec<_> = clip.keys_on(KeyProperty::OffsetX).collect();
        let y: Vec<_> = clip.keys_on(KeyProperty::OffsetY).collect();
        let rotation: Vec<_> = clip.keys_on(KeyProperty::Rotation).collect();
        assert_eq!(x.len(), 3);
        assert_eq!(y.len(), 3);
        assert_eq!(rotation.len(), 3);
        assert!((x[0].value - -0.35).abs() < 1e-9);
        assert!((y[0].value - -0.35).abs() < 1e-9);
        assert!((x[2].value - -0.275).abs() < 1e-9);
        assert!((y[2].value - -0.4).abs() < 1e-9);
        assert!((rotation[2].value - 450.0).abs() < 1e-9);
        assert!(x.iter().all(|key| key.ease == KeyEase::LINEAR));
        assert!(
            converted
                .warnings
                .iter()
                .any(|warning| warning.contains("9 CartCut animation key(s) were imported"))
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn authored_animation_keys_and_bezier_handles_are_imported() {
        let root = scratch("animation");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("animated.ngt");
        let linear = |time, value| {
            json!({
                "type": "linear", "p": [time, value],
                "cs": [time, value], "ce": [time, value]
            })
        };
        archive(
            &source,
            json!({
                "animated": {
                    "filetype": "shape", "trackId": "video-1", "startTime": 0,
                    "duration": 2000, "location": { "x": 100, "y": 50 },
                    "width": 200, "height": 100,
                    "option": { "fillColor": "#ffffff" },
                    "animation": {
                        "position": {
                            "isActivate": true,
                            "x": [
                                { "type": "cubic", "p": [0, 100], "cs": [0, 100], "ce": [250, 150] },
                                { "type": "cubic", "p": [1000, 300], "cs": [750, 250], "ce": [1000, 300] }
                            ],
                            "y": [linear(0, 50), linear(1000, 150)], "ax": [], "ay": []
                        },
                        "scale": {
                            "isActivate": true,
                            "x": [linear(0, 10), linear(2000, 20)], "ax": []
                        },
                        "rotation": {
                            "isActivate": true,
                            "x": [linear(0, 0), linear(2000, 450)], "ax": []
                        },
                        "opacity": {
                            "isActivate": true,
                            "x": [linear(0, 100), linear(2000, 25)], "ax": []
                        },
                        "size": {
                            "isActivate": true,
                            "x": [linear(0, 200)], "y": [linear(0, 100)], "ax": [], "ay": []
                        }
                    }
                }
            }),
            json!({ "previewSize": { "w": 1000, "h": 500 }, "fps": 30 }),
        );

        let converted = read(&source).expect("converts");
        let clip = &converted.project.active().clips[0];
        let values = |property| {
            clip.keys_on(property)
                .map(|key| (key.at, key.value, key.ease))
                .collect::<Vec<_>>()
        };
        let x = values(KeyProperty::OffsetX);
        let y = values(KeyProperty::OffsetY);
        let scale = values(KeyProperty::Scale);
        let rotation = values(KeyProperty::Rotation);
        let opacity = values(KeyProperty::Opacity);
        assert_eq!(x.len(), 2);
        assert!((x[0].0 - 0.0).abs() < 1e-9 && (x[0].1 - -0.3).abs() < 1e-9);
        assert!((x[1].0 - 0.5).abs() < 1e-9 && (x[1].1 - -0.1).abs() < 1e-9);
        assert_eq!(x[1].2, KeyEase([0.25, 0.25, 0.75, 0.75]));
        assert!((y[0].1 - -0.3).abs() < 1e-9 && (y[1].1 - -0.1).abs() < 1e-9);
        assert_eq!(y[1].2, KeyEase::LINEAR);
        assert_eq!(
            scale.iter().map(|key| key.1).collect::<Vec<_>>(),
            vec![1.0, 2.0]
        );
        assert_eq!(
            rotation.iter().map(|key| key.1).collect::<Vec<_>>(),
            vec![0.0, 450.0]
        );
        assert_eq!(
            opacity.iter().map(|key| key.1).collect::<Vec<_>>(),
            vec![1.0, 0.25]
        );
        assert!(
            converted
                .warnings
                .iter()
                .any(|warning| warning.contains("10 CartCut animation key(s) were imported"))
        );
        assert!(
            converted
                .warnings
                .iter()
                .any(|warning| warning.contains("active CartCut size animation"))
        );
        assert!(
            !converted
                .warnings
                .iter()
                .any(|warning| warning.contains("static values"))
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn static_geometric_masks_and_pen_handles_are_imported() {
        let root = scratch("masks");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("masks.ngt");
        archive(
            &source,
            json!({
                "rectangle": {
                    "filetype": "shape", "trackId": "video-1", "startTime": 0,
                    "duration": 1000, "location": { "x": 0, "y": 0 },
                    "width": 200, "height": 100, "option": { "fillColor": "#ffffff" },
                    "mask": {
                        "shape": "rectangle", "location": { "x": 25, "y": 75 },
                        "size": { "width": 50, "height": 40 }, "rotation": 30,
                        "feather": 8, "roundness": 20, "invert": true
                    },
                    "animation": {
                        "maskRotation": { "isActivate": true, "x": [] }
                    }
                },
                "pen": {
                    "filetype": "shape", "trackId": "video-1", "startTime": 1000,
                    "duration": 1000, "location": { "x": 0, "y": 0 },
                    "width": 100, "height": 200, "option": { "fillColor": "#ffffff" },
                    "mask": {
                        "shape": "pen", "location": { "x": 50, "y": 50 },
                        "size": { "width": 100, "height": 100 },
                        "rotation": 0, "feather": 0, "roundness": 0,
                        "path": [
                            { "p": [-0.5, -0.5], "ce": [0.1, 0.0] },
                            { "p": [0.5, -0.5], "cs": [-0.1, 0.0] },
                            { "p": [0.0, 0.5] }
                        ]
                    }
                },
                "bad-pen": {
                    "filetype": "shape", "trackId": "video-1", "startTime": 2000,
                    "duration": 1000, "location": { "x": 0, "y": 0 },
                    "width": 100, "height": 100, "option": { "fillColor": "#ffffff" },
                    "mask": {
                        "shape": "pen", "path": [{ "p": [0, 0] }]
                    }
                }
            }),
            json!({ "previewSize": { "w": 1000, "h": 500 }, "fps": 30 }),
        );

        let converted = read(&source).expect("converts");
        let rectangle = converted
            .project
            .active()
            .clips
            .iter()
            .find(|clip| clip.id == "rectangle")
            .unwrap()
            .mask
            .as_ref()
            .unwrap();
        assert_eq!(rectangle.shape, GeometricMaskShape::Rectangle);
        assert_eq!(rectangle.location, [0.25, 0.75]);
        assert_eq!(rectangle.size, [0.5, 0.4]);
        assert_eq!(rectangle.rotation, 30.0);
        assert!((rectangle.feather - 0.04).abs() < 1e-9);
        assert_eq!(rectangle.roundness, 0.2);
        assert!(rectangle.invert);
        assert_eq!(rectangle.box_aspect, 2.0);

        let pen = converted
            .project
            .active()
            .clips
            .iter()
            .find(|clip| clip.id == "pen")
            .unwrap()
            .mask
            .as_ref()
            .unwrap();
        assert_eq!(pen.shape, GeometricMaskShape::Pen);
        assert_eq!(pen.box_aspect, 0.5);
        assert_eq!(pen.path.len(), 3);
        assert_eq!(pen.path[0].outgoing, Some([0.1, 0.0]));
        assert_eq!(pen.path[1].incoming, Some([-0.1, 0.0]));
        assert!(
            converted
                .project
                .active()
                .clips
                .iter()
                .any(|clip| { clip.id == "bad-pen" && clip.mask.is_none() })
        );
        assert!(converted.warnings.iter().any(|warning| {
            warning.contains("2 static CartCut geometric mask(s) were imported")
        }));
        assert!(
            converted
                .warnings
                .iter()
                .any(|warning| { warning.contains("active CartCut maskRotation animation") })
        );
        assert!(converted.warnings.iter().any(|warning| {
            warning.contains("bad-pen") && warning.contains("fewer than three")
        }));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn adjustments_filters_luts_and_effect_layers_are_mapped() {
        let root = scratch("effects");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("effects.ngt");
        archive(
            &source,
            json!({
                "video": {
                    "filetype": "video", "trackId": "video-1", "startTime": 0,
                    "duration": 2000, "localpath": "C:/missing/effects.mp4",
                    "width": 640, "height": 360, "location": { "x": 0, "y": 0 },
                    "origin": { "width": 640, "height": 360 }, "speed": 1,
                    "trim": { "startTime": 0 }, "codec": { "video": "h264", "audio": "aac" },
                    "adjust": {
                        "temperature": 20, "exposure": 50, "clarity": 40,
                        "particles": 50, "vignette": -20
                    },
                    "filter": {
                        "enable": true,
                        "list": [
                            { "name": "blur", "value": "f=7" },
                            { "name": "chromakey", "value": "r=0:g=0:b=255:f=0.4" }
                        ]
                    },
                    "lut": { "presetId": "com.cartcut.lut.teal-orange", "intensity": 65 }
                },
                "blur-layer": {
                    "filetype": "effect", "trackId": "video-2", "startTime": 0,
                    "duration": 1000, "presetId": "com.cartcut.gaussian-blur",
                    "params": { "radius": 12 }, "intensity": 75,
                    "animation": {
                        "intensity": { "isActivate": true, "x": [
                            { "type": "linear", "p": [0, 0] },
                            { "type": "linear", "p": [1000, 100] }
                        ] },
                        "fx:radius": { "isActivate": true, "x": [
                            { "p": [0, 4], "ce": [250, 4] },
                            { "p": [1000, 20], "cs": [750, 20] }
                        ] }
                    }
                },
                "bloom-layer": {
                    "filetype": "effect", "trackId": "video-2", "startTime": 1000,
                    "duration": 1000, "presetId": "com.cartcut.bloom",
                    "params": { "threshold": 0.7, "radius": 16, "amount": 0.9 },
                    "intensity": 50,
                    "animation": { "fx:threshold": { "isActivate": true, "x": [
                        { "type": "linear", "p": [0, 0.2] },
                        { "type": "linear", "p": [1000, 0.8] }
                    ] } }
                },
                "missing-layer": {
                    "filetype": "effect", "trackId": "video-2", "startTime": 2000,
                    "duration": 1000, "presetId": "com.example.unknown",
                    "params": {}, "intensity": 100
                }
            }),
            json!({ "previewSize": { "w": 640, "h": 360 }, "fps": 30 }),
        );

        let converted = read(&source).expect("converts");
        assert_eq!(converted.imported_clips, 3);
        assert_eq!(converted.skipped_elements, 1);

        let video = converted
            .project
            .active()
            .clips
            .iter()
            .find(|clip| clip.id == "video")
            .unwrap();
        let ids: Vec<_> = video
            .video_effects
            .iter()
            .map(|effect| effect.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "concat.adjust",
                "concat.film-grain",
                "concat.gaussian-blur",
                "concat.blue-screen",
                "concat.teal-orange"
            ]
        );
        let adjust = &video.video_effects[0];
        assert_eq!(adjust.params["temperature"], 7400.0);
        assert_eq!(adjust.params["exposure"], 1.0);
        assert_eq!(adjust.params["sharpen"], 20.0);
        assert_eq!(video.video_effects[1].params["amount"], 9.0);
        assert_eq!(video.video_effects[2].params["radius"], 7.0);
        assert_eq!(video.video_effects[3].params["similarity"], 40.0);
        assert_eq!(video.video_effects[4].params["intensity"], 65.0);
        assert!(
            !concat_export::chains::video_effect_chain(&video.video_effects).is_empty(),
            "the mapped clip effects resolve in Concat's catalogue"
        );

        let blur = converted
            .project
            .active()
            .clips
            .iter()
            .find(|clip| clip.id == "blur-layer")
            .unwrap();
        assert_eq!(blur.kind, ClipKind::Layer);
        assert_eq!(blur.opacity, 0.75);
        assert_eq!(blur.video_effects[0].id, "concat.gaussian-blur");
        assert_eq!(blur.video_effects[0].params["radius"], 12.0);
        let opacity: Vec<_> = blur
            .keys
            .iter()
            .filter(|key| key.property == KeyProperty::Opacity)
            .collect();
        assert_eq!(opacity.len(), 2);
        assert_eq!((opacity[0].at, opacity[0].value), (0.0, 0.0));
        assert_eq!((opacity[1].at, opacity[1].value), (1.0, 1.0));
        let radius = &blur.video_effects[0].keys["radius"];
        assert_eq!(radius.len(), 2);
        assert_eq!((radius[0].at, radius[0].value), (0.0, 4.0));
        assert_eq!((radius[1].at, radius[1].value), (1.0, 20.0));
        assert_eq!(radius[1].ease, KeyEase([0.25, 0.0, 0.75, 1.0]));
        assert!(
            !concat_export::chains::video_effect_chain(&blur.video_effects).is_empty(),
            "the mapped layer effect resolves in Concat's catalogue"
        );

        let bloom = converted
            .project
            .active()
            .clips
            .iter()
            .find(|clip| clip.id == "bloom-layer")
            .unwrap();
        assert_eq!(bloom.opacity, 0.5);
        assert_eq!(bloom.video_effects[0].id, "concat.glow");
        assert!((bloom.video_effects[0].params["amount"] - 30.0).abs() < 1e-9);

        assert!(
            converted
                .warnings
                .iter()
                .any(|warning| { warning.contains("6 CartCut colour adjustment") })
        );
        assert!(converted.warnings.iter().any(|warning| {
            warning.contains("com.example.unknown") && warning.contains("no Concat equivalent")
        }));
        assert!(
            converted
                .warnings
                .iter()
                .any(|warning| { warning.contains("4 CartCut animation key(s) were imported") })
        );
        assert!(
            converted
                .warnings
                .iter()
                .all(|warning| { !warning.contains("active CartCut intensity animation") })
        );
        assert!(
            converted
                .warnings
                .iter()
                .any(|warning| { warning.contains("active CartCut fx:threshold animation") })
        );
        assert!(converted.warnings.iter().any(|warning| {
            warning.contains("bloom") && warning.contains("closest Concat equivalent")
        }));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_newer_cartcut_schema_is_refused() {
        let root = scratch("schema");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("future.ngt");
        let file = File::create(&source).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        for (name, text) in [
            ("project.json", r#"{"schemaVersion":99}"#),
            ("timeline.json", "{}"),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        assert!(read(&source).unwrap_err().contains("format v99"));
        let _ = std::fs::remove_dir_all(root);
    }
}
