// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! Native screen and microphone recording for the editor window.
//!
//! A recording is deliberately a file before it is an edit. The window starts
//! one recorder, stops it, and then sends the finished path through the same
//! media probe and import path as a file picked from disk. That keeps capture
//! policy out of the project model and makes recordings portable media.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::AppDirs;

/// Which native source is being captured.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordingKind {
    /// The complete desktop, including the pointer.
    Screen,
    /// The operating system's default audio input device.
    Microphone,
    /// The desktop and default microphone, muxed into one MP4 when stopped.
    ScreenWithMicrophone,
    /// The operating system's default output, captured through loopback.
    SystemAudio,
    /// The desktop and system output, muxed into one MP4 when stopped.
    ScreenWithSystemAudio,
    /// The desktop, microphone and system output as three separate tracks.
    ScreenWithMicrophoneAndSystemAudio,
}

/// Files salvaged from captures whose process did not reach a normal stop.
#[derive(Debug, Default)]
pub struct RecoveryReport {
    /// Finished media files ready for the normal probe/import path.
    pub files: Vec<PathBuf>,
    /// Markers that could not yet be recovered, kept for a later launch.
    pub errors: Vec<String>,
}

/// The media produced by stopping a capture, including any emergency salvage.
#[derive(Debug)]
pub struct StopResult {
    /// One normal output, or the usable components recovered after a failure.
    pub files: Vec<PathBuf>,
    /// Whether normal finalisation failed and the recovery path was used.
    pub recovered: bool,
    /// The original finalisation error when `recovered` is true.
    pub warning: Option<String>,
}

/// The two operating-system device lists offered by recording settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioDeviceKind {
    /// Devices that can provide microphone/input samples.
    Microphone,
    /// Devices whose output mix can be captured through loopback.
    SystemOutput,
}

/// One selectable audio device. `id` is CPAL's stable identifier and is
/// suitable for storing in preferences; `name` is only for display.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioDeviceInfo {
    /// CPAL's host-qualified stable device identifier.
    pub id: String,
    /// Human-readable device name supplied by the operating system.
    pub name: String,
    /// Whether this device is the current operating-system default.
    pub is_default: bool,
}

/// Lists the currently connected devices that can serve `kind`.
pub fn audio_devices(kind: AudioDeviceKind) -> Result<Vec<AudioDeviceInfo>, String> {
    use cpal::traits::{DeviceTrait, HostTrait};

    let host = cpal::default_host();
    let default_id = match kind {
        AudioDeviceKind::Microphone => host.default_input_device(),
        AudioDeviceKind::SystemOutput => host.default_output_device(),
    }
    .and_then(|device| device.id().ok())
    .map(|id| id.to_string());
    let devices = host
        .devices()
        .map_err(|error| format!("could not list audio devices: {error}"))?;
    let mut rows = Vec::new();
    for device in devices {
        let supported = match kind {
            AudioDeviceKind::Microphone => device.supports_input(),
            AudioDeviceKind::SystemOutput => device.supports_output(),
        };
        if !supported {
            continue;
        }
        let Ok(id) = device.id().map(|id| id.to_string()) else {
            continue;
        };
        let name = device
            .description()
            .map(|description| description.name().to_owned())
            .unwrap_or_else(|_| id.clone());
        rows.push(AudioDeviceInfo {
            is_default: default_id.as_deref() == Some(id.as_str()),
            id,
            name,
        });
    }
    rows.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(rows)
}

/// The one recorder owned by the desktop host.
#[derive(Default)]
pub struct Recorder {
    active: Option<Active>,
    paused: bool,
    recovery: Option<PathBuf>,
}

enum Active {
    Screen(ScreenRecording),
    Microphone(AudioRecording),
    SystemAudio(AudioRecording),
    ScreenAudio(CombinedRecording),
}

impl Recorder {
    /// The capture that is running, or `None` while idle.
    pub fn kind(&self) -> Option<RecordingKind> {
        self.active.as_ref().map(|active| match active {
            Active::Screen(_) => RecordingKind::Screen,
            Active::Microphone(_) => RecordingKind::Microphone,
            Active::SystemAudio(_) => RecordingKind::SystemAudio,
            Active::ScreenAudio(recording) => recording.kind,
        })
    }

    /// Whether the active capture is paused.
    pub fn is_paused(&self) -> bool {
        self.active.is_some() && self.paused
    }

    /// Starts a full-desktop recording at the project's frame rate.
    pub fn start_screen(&mut self, dirs: &AppDirs, fps: f64) -> Result<PathBuf, String> {
        self.ensure_idle()?;
        if !cfg!(windows) {
            return Err("native screen recording is currently available on Windows".to_owned());
        }
        let output = output_path(dirs, RecordingKind::Screen)?;
        let recovery = write_recovery_marker(&output, RecordingKind::Screen)?;
        match start_screen_capture(output.clone(), fps) {
            Ok(recording) => {
                self.active = Some(Active::Screen(recording));
                self.recovery = Some(recovery);
                Ok(output)
            }
            Err(error) => {
                remove_recovery_marker(&recovery);
                Err(error)
            }
        }
    }

    /// Starts recording the operating system's default input device.
    pub fn start_microphone(
        &mut self,
        dirs: &AppDirs,
        device_id: Option<&str>,
    ) -> Result<PathBuf, String> {
        self.ensure_idle()?;
        let output = output_path(dirs, RecordingKind::Microphone)?;
        let recovery = write_recovery_marker(&output, RecordingKind::Microphone)?;
        match start_microphone_capture(output.clone(), device_id) {
            Ok(recording) => {
                self.active = Some(Active::Microphone(recording));
                self.recovery = Some(recovery);
                Ok(output)
            }
            Err(error) => {
                remove_recovery_marker(&recovery);
                Err(error)
            }
        }
    }

    /// Starts recording the default Windows output device through WASAPI
    /// loopback, without routing it through the speakers a second time.
    pub fn start_system_audio(
        &mut self,
        dirs: &AppDirs,
        device_id: Option<&str>,
    ) -> Result<PathBuf, String> {
        self.ensure_idle()?;
        if !cfg!(windows) {
            return Err("system audio recording is currently available on Windows".to_owned());
        }
        let output = output_path(dirs, RecordingKind::SystemAudio)?;
        let recovery = write_recovery_marker(&output, RecordingKind::SystemAudio)?;
        match start_system_audio_capture(output.clone(), device_id) {
            Ok(recording) => {
                self.active = Some(Active::SystemAudio(recording));
                self.recovery = Some(recovery);
                Ok(output)
            }
            Err(error) => {
                remove_recovery_marker(&recovery);
                Err(error)
            }
        }
    }

    /// Starts the desktop and default microphone together. They are captured
    /// independently so the audio callback never waits on the video encoder,
    /// then muxed without re-encoding the picture when stopped.
    pub fn start_screen_with_microphone(
        &mut self,
        dirs: &AppDirs,
        fps: f64,
        device_id: Option<&str>,
    ) -> Result<PathBuf, String> {
        self.start_screen_with_audio(
            dirs,
            fps,
            RecordingKind::ScreenWithMicrophone,
            &[(AudioSource::Microphone, device_id)],
        )
    }

    /// Starts the desktop with the sound playing through the default output.
    pub fn start_screen_with_system_audio(
        &mut self,
        dirs: &AppDirs,
        fps: f64,
        device_id: Option<&str>,
    ) -> Result<PathBuf, String> {
        self.start_screen_with_audio(
            dirs,
            fps,
            RecordingKind::ScreenWithSystemAudio,
            &[(AudioSource::System, device_id)],
        )
    }

    /// Starts the desktop, microphone and system output. The two audio sources
    /// remain separate tracks so the editor can mix or detach them later.
    pub fn start_screen_with_microphone_and_system_audio(
        &mut self,
        dirs: &AppDirs,
        fps: f64,
        microphone_device_id: Option<&str>,
        system_device_id: Option<&str>,
    ) -> Result<PathBuf, String> {
        self.start_screen_with_audio(
            dirs,
            fps,
            RecordingKind::ScreenWithMicrophoneAndSystemAudio,
            &[
                (AudioSource::Microphone, microphone_device_id),
                (AudioSource::System, system_device_id),
            ],
        )
    }

    fn start_screen_with_audio(
        &mut self,
        dirs: &AppDirs,
        fps: f64,
        kind: RecordingKind,
        sources: &[(AudioSource, Option<&str>)],
    ) -> Result<PathBuf, String> {
        self.ensure_idle()?;
        if !cfg!(windows) {
            return Err("native screen recording is currently available on Windows".to_owned());
        }
        let output = output_path(dirs, kind)?;
        let recovery = write_recovery_marker(&output, kind)?;
        let video_path = output.with_extension("video.part.mp4");
        let screen = match start_screen_capture(video_path, fps) {
            Ok(screen) => screen,
            Err(error) => {
                remove_recovery_marker(&recovery);
                return Err(error);
            }
        };
        let mut audio = Vec::with_capacity(sources.len());
        for (source, device_id) in sources {
            let path = output.with_extension(format!("{}.part.wav", source.slug()));
            match start_audio_capture(path, *source, *device_id) {
                Ok(recording) => audio.push(recording),
                Err(error) => {
                    for recording in audio {
                        recording.discard();
                    }
                    screen.discard();
                    remove_recovery_marker(&recovery);
                    return Err(error);
                }
            }
        }
        self.active = Some(Active::ScreenAudio(CombinedRecording {
            kind,
            screen,
            audio,
            output: output.clone(),
        }));
        self.recovery = Some(recovery);
        Ok(output)
    }

    /// Stops the active capture and returns its finished or recovered files.
    pub fn stop(&mut self) -> Result<StopResult, String> {
        self.paused = false;
        let result = match self
            .active
            .take()
            .ok_or_else(|| "no recording is running".to_owned())?
        {
            Active::Screen(recording) => recording.finish(),
            Active::Microphone(recording) => recording.finish(),
            Active::SystemAudio(recording) => recording.finish(),
            Active::ScreenAudio(recording) => recording.finish(),
        };
        let recovery = self.recovery.take();
        match result {
            Ok(path) => {
                if let Some(marker) = recovery {
                    remove_recovery_marker(&marker);
                }
                Ok(StopResult {
                    files: vec![path],
                    recovered: false,
                    warning: None,
                })
            }
            Err(error) => {
                let Some(marker) = recovery else {
                    return Err(error);
                };
                match recover_marker(&marker) {
                    Ok(files) if !files.is_empty() => {
                        remove_recovery_marker(&marker);
                        Ok(StopResult {
                            files,
                            recovered: true,
                            warning: Some(error),
                        })
                    }
                    Ok(_) => Err(error),
                    Err(recovery_error) => Err(format!(
                        "{error}; the partial recording could not be recovered: {recovery_error}"
                    )),
                }
            }
        }
    }

    /// Pauses the active capture without including the pause in its output.
    pub fn pause(&mut self) -> Result<(), String> {
        if self.paused {
            return Err("the recording is already paused".to_owned());
        }
        match self
            .active
            .as_mut()
            .ok_or_else(|| "no recording is running".to_owned())?
        {
            Active::Screen(recording) => recording.pause()?,
            Active::Microphone(recording) | Active::SystemAudio(recording) => recording.pause()?,
            Active::ScreenAudio(recording) => recording.pause()?,
        }
        self.paused = true;
        Ok(())
    }

    /// Resumes a paused capture as the next contiguous output section.
    pub fn resume(&mut self) -> Result<(), String> {
        if !self.paused {
            return Err("the recording is not paused".to_owned());
        }
        match self
            .active
            .as_mut()
            .ok_or_else(|| "no recording is running".to_owned())?
        {
            Active::Screen(recording) => recording.resume()?,
            Active::Microphone(recording) | Active::SystemAudio(recording) => recording.resume()?,
            Active::ScreenAudio(recording) => recording.resume()?,
        }
        self.paused = false;
        Ok(())
    }

    /// Stops capture without keeping a partial file. Used when the host exits.
    pub fn discard(&mut self) {
        self.paused = false;
        if let Some(active) = self.active.take() {
            match active {
                Active::Screen(recording) => recording.discard(),
                Active::Microphone(recording) => recording.discard(),
                Active::SystemAudio(recording) => recording.discard(),
                Active::ScreenAudio(recording) => recording.discard(),
            }
        }
        if let Some(marker) = self.recovery.take() {
            remove_recovery_marker(&marker);
        }
    }

    fn ensure_idle(&self) -> Result<(), String> {
        if self.active.is_some() {
            Err("another recording is already running".to_owned())
        } else {
            Ok(())
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.discard();
    }
}

struct ScreenSegment {
    child: Child,
    path: PathBuf,
    _job: ChildJob,
}

#[cfg(windows)]
struct ChildJob(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for ChildJob {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by CreateJobObjectW, is owned by
        // this guard, and is closed exactly once here.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(not(windows))]
struct ChildJob;

struct ScreenRecording {
    current: Option<ScreenSegment>,
    segments: Vec<PathBuf>,
    output: PathBuf,
    fps: f64,
    started: std::time::Instant,
}

impl ScreenRecording {
    fn pause(&mut self) -> Result<(), String> {
        let segment = self
            .current
            .take()
            .ok_or_else(|| "screen recording is already paused".to_owned())?;
        let path = finish_screen_segment(segment)?;
        self.segments.push(path);
        Ok(())
    }

    fn resume(&mut self) -> Result<(), String> {
        if self.current.is_some() {
            return Err("screen recording is not paused".to_owned());
        }
        let path = screen_segment_path(&self.output, self.segments.len());
        self.current = Some(start_screen_segment(path, self.fps)?);
        Ok(())
    }

    fn finish(mut self) -> Result<PathBuf, String> {
        if let Some(segment) = self.current.take() {
            match finish_screen_segment(segment) {
                Ok(path) => self.segments.push(path),
                Err(error) => return Err(error),
            }
        }
        if self.segments.is_empty() {
            return Err("the screen recording contains no captured sections".to_owned());
        }
        let result = if self.segments.len() == 1 {
            std::fs::rename(&self.segments[0], &self.output)
                .map_err(|error| format!("could not finish screen recording: {error}"))
                .and_then(|_| completed_file(self.output.clone(), "screen recording"))
        } else {
            concat_screen_segments(&self.segments, &self.output)
        };
        if result.is_ok() {
            for path in &self.segments {
                let _ = std::fs::remove_file(path);
            }
        } else {
            let _ = std::fs::remove_file(&self.output);
        }
        result
    }

    fn discard(mut self) {
        if let Some(mut segment) = self.current.take() {
            let _ = segment.child.kill();
            let _ = segment.child.wait();
            let _ = std::fs::remove_file(segment.path);
        }
        self.remove_files();
    }

    fn remove_files(&self) {
        for path in &self.segments {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_file(&self.output);
    }
}

struct AudioRecording {
    stream: cpal::Stream,
    sender: SyncSender<Vec<i16>>,
    writer: JoinHandle<Result<u64, String>>,
    failure: Arc<Mutex<Option<String>>>,
    output: PathBuf,
    started: std::time::Instant,
    source: AudioSource,
}

impl AudioRecording {
    fn pause(&self) -> Result<(), String> {
        use cpal::traits::StreamTrait;
        self.stream
            .pause()
            .map_err(|error| format!("could not pause {} capture: {error}", self.source.label()))
    }

    fn resume(&self) -> Result<(), String> {
        use cpal::traits::StreamTrait;
        self.stream
            .play()
            .map_err(|error| format!("could not resume {} capture: {error}", self.source.label()))
    }

    fn finish(self) -> Result<PathBuf, String> {
        let Self {
            stream,
            sender,
            writer,
            failure,
            output,
            source,
            ..
        } = self;
        // Dropping the stream releases the callback's sender. Dropping our
        // sender after it lets the writer drain every queued block and then
        // finalize the WAV header.
        drop(stream);
        drop(sender);
        let writer_result = writer
            .join()
            .map_err(|_| format!("{} WAV writer thread panicked", source.label()))
            .and_then(|result| result);
        let capture_failure = locked(&failure).take();
        let written_samples = match (capture_failure, writer_result) {
            (Some(error), _) => {
                return Err(format!("{} recording failed: {error}", source.label()));
            }
            (None, Err(error)) => return Err(error),
            (None, Ok(samples)) => samples,
        };
        if written_samples == 0 {
            return Err(format!(
                "the {} recording contains no samples",
                source.label()
            ));
        }
        completed_file(output, &format!("{} recording", source.label()))
    }

    fn discard(self) {
        let Self {
            stream,
            sender,
            writer,
            output,
            ..
        } = self;
        drop(stream);
        drop(sender);
        let _ = writer.join();
        let _ = std::fs::remove_file(output);
    }
}

struct CombinedRecording {
    kind: RecordingKind,
    screen: ScreenRecording,
    audio: Vec<AudioRecording>,
    output: PathBuf,
}

impl CombinedRecording {
    fn pause(&mut self) -> Result<(), String> {
        let mut paused = 0;
        for recording in &self.audio {
            if let Err(error) = recording.pause() {
                for recording in self.audio[..paused].iter().rev() {
                    let _ = recording.resume();
                }
                return Err(error);
            }
            paused += 1;
        }
        if let Err(error) = self.screen.pause() {
            for recording in self.audio.iter().rev() {
                let _ = recording.resume();
            }
            return Err(error);
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<(), String> {
        self.screen.resume()?;
        let mut resumed = 0;
        for recording in &self.audio {
            if let Err(error) = recording.resume() {
                for recording in self.audio[..resumed].iter().rev() {
                    let _ = recording.pause();
                }
                let _ = self.screen.pause();
                return Err(error);
            }
            resumed += 1;
        }
        Ok(())
    }

    fn finish(self) -> Result<PathBuf, String> {
        let audio_meta: Vec<(Duration, AudioSource)> = self
            .audio
            .iter()
            .map(|recording| {
                (
                    recording
                        .started
                        .checked_duration_since(self.screen.started)
                        .unwrap_or_default(),
                    recording.source,
                )
            })
            .collect();
        // Stop audio first. The screen's file remains the duration authority;
        // final callbacks must not extend the finished movie.
        let mut audio_files = Vec::with_capacity(self.audio.len());
        let mut failures = Vec::new();
        for (recording, (delay, source)) in self.audio.into_iter().zip(audio_meta) {
            match recording.finish() {
                Ok(path) => audio_files.push((path, delay, source)),
                Err(error) => failures.push(error),
            }
        }
        let video = self.screen.finish();
        let video = match video {
            Ok(path) => Some(path),
            Err(error) => {
                failures.push(error);
                None
            }
        };
        if !failures.is_empty() {
            return Err(failures.join("; "));
        }
        let video = video.expect("a successful combined recording has video");
        let inputs: Vec<MuxInput<'_>> = audio_files
            .iter()
            .map(|(path, delay, source)| MuxInput {
                path,
                delay: *delay,
                source: *source,
            })
            .collect();
        let result = mux_recording(&video, &inputs, &self.output);
        if result.is_ok() {
            let _ = std::fs::remove_file(video);
            for (audio, _, _) in audio_files {
                let _ = std::fs::remove_file(audio);
            }
        } else {
            let _ = std::fs::remove_file(&self.output);
        }
        result
    }

    fn discard(self) {
        self.screen.discard();
        for recording in self.audio {
            recording.discard();
        }
        let _ = std::fs::remove_file(self.output);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AudioSource {
    Microphone,
    System,
}

impl AudioSource {
    fn label(self) -> &'static str {
        match self {
            Self::Microphone => "microphone",
            Self::System => "system audio",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Microphone => "Microphone",
            Self::System => "System Audio",
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::Microphone => "microphone",
            Self::System => "system-audio",
        }
    }
}

fn start_screen_capture(output: PathBuf, fps: f64) -> Result<ScreenRecording, String> {
    let path = screen_segment_path(&output, 0);
    let current = start_screen_segment(path, fps)?;
    Ok(ScreenRecording {
        current: Some(current),
        segments: Vec::new(),
        output,
        fps,
        started: std::time::Instant::now(),
    })
}

fn start_screen_segment(path: PathBuf, fps: f64) -> Result<ScreenSegment, String> {
    let ffmpeg = ffmpeg_program();
    let args = screen_arguments(fps, &path);
    let mut command = Command::new(&ffmpeg);
    command
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_child_window(&mut command);
    let mut child = command.spawn().map_err(|error| {
        format!(
            "could not start screen recording with {}: {error}",
            ffmpeg.display()
        )
    })?;
    let job = match attach_child_job(&child) {
        Ok(job) => job,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
    };
    Ok(ScreenSegment {
        child,
        path,
        _job: job,
    })
}

fn finish_screen_segment(mut segment: ScreenSegment) -> Result<PathBuf, String> {
    if let Some(mut input) = segment.child.stdin.take() {
        let _ = input.write_all(b"q\n");
        let _ = input.flush();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        match segment.child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = segment.child.kill();
                break segment
                    .child
                    .wait()
                    .map_err(|error| format!("could not stop screen recording: {error}"))?;
            }
            Err(error) => return Err(format!("could not stop screen recording: {error}")),
        }
    };
    if !status.success() {
        let _ = std::fs::remove_file(&segment.path);
        return Err(format!("screen recorder exited with {status}"));
    }
    completed_file(segment.path, "screen recording section")
}

fn screen_segment_path(output: &Path, index: usize) -> PathBuf {
    let stem = output
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("recording");
    output.with_file_name(format!("{stem}.section-{index:04}.part.mp4"))
}

fn start_microphone_capture(
    output: PathBuf,
    device_id: Option<&str>,
) -> Result<AudioRecording, String> {
    start_audio_capture(output, AudioSource::Microphone, device_id)
}

fn start_system_audio_capture(
    output: PathBuf,
    device_id: Option<&str>,
) -> Result<AudioRecording, String> {
    start_audio_capture(output, AudioSource::System, device_id)
}

fn start_audio_capture(
    output: PathBuf,
    source: AudioSource,
    device_id: Option<&str>,
) -> Result<AudioRecording, String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    let device = if let Some(id) = device_id {
        let parsed = cpal::DeviceId::from_str(id).map_err(|_| {
            format!(
                "the selected {} has an invalid device id; choose it again in Settings > Recording devices",
                source.label()
            )
        })?;
        host.device_by_id(&parsed).ok_or_else(|| {
            format!(
                "the selected {} is no longer available; choose another device in Settings > Recording devices",
                source.label()
            )
        })?
    } else {
        match source {
            AudioSource::Microphone => host
                .default_input_device()
                .ok_or_else(|| "no default microphone is available".to_owned())?,
            AudioSource::System => host
                .default_output_device()
                .ok_or_else(|| "no default system audio output is available".to_owned())?,
        }
    };
    let supported = match source {
        AudioSource::Microphone => device
            .default_input_config()
            .map_err(|error| format!("could not read the default microphone format: {error}"))?,
        AudioSource::System => {
            // CPAL's WASAPI backend transparently enables LOOPBACK when an
            // output device is opened as an input stream. Its output mix
            // format is therefore the input format the loopback accepts.
            device.default_output_config().map_err(|error| {
                format!("could not read the default system audio format: {error}")
            })?
        }
    };
    let sample_format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let failure = Arc::new(Mutex::new(None));
    let (sender, writer) = start_pcm16_wav_writer(&output, config.channels, config.sample_rate)?;
    let stream = match sample_format {
        cpal::SampleFormat::F32 => input_stream_f32(&device, &config, &sender, &failure),
        cpal::SampleFormat::I16 => input_stream_i16(&device, &config, &sender, &failure),
        cpal::SampleFormat::U16 => input_stream_u16(&device, &config, &sender, &failure),
        other => Err(format!(
            "unsupported {} sample format {other:?}",
            source.label()
        )),
    };
    let stream = match stream {
        Ok(stream) => stream,
        Err(error) => {
            drop(sender);
            let _ = writer.join();
            let _ = std::fs::remove_file(&output);
            return Err(error);
        }
    };
    if let Err(error) = stream.play() {
        drop(stream);
        drop(sender);
        let _ = writer.join();
        let _ = std::fs::remove_file(&output);
        return Err(format!(
            "could not start {} capture: {error}",
            source.label()
        ));
    }
    Ok(AudioRecording {
        stream,
        sender,
        writer,
        failure,
        output,
        started: std::time::Instant::now(),
        source,
    })
}

fn input_stream_f32(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    sender: &SyncSender<Vec<i16>>,
    failure: &Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, String> {
    use cpal::traits::DeviceTrait;
    let sender = sender.clone();
    let failure = Arc::clone(failure);
    let callback_failure = Arc::clone(&failure);
    device
        .build_input_stream(
            config,
            move |input: &[f32], _| {
                send_audio_block(
                    &sender,
                    input
                        .iter()
                        .map(|sample| {
                            (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
                        })
                        .collect(),
                    &callback_failure,
                );
            },
            move |error| set_capture_failure(&failure, error.to_string()),
            None,
        )
        .map_err(|error| format!("could not open audio capture: {error}"))
}

fn input_stream_i16(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    sender: &SyncSender<Vec<i16>>,
    failure: &Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, String> {
    use cpal::traits::DeviceTrait;
    let sender = sender.clone();
    let failure = Arc::clone(failure);
    let callback_failure = Arc::clone(&failure);
    device
        .build_input_stream(
            config,
            move |input: &[i16], _| {
                send_audio_block(&sender, input.to_vec(), &callback_failure);
            },
            move |error| set_capture_failure(&failure, error.to_string()),
            None,
        )
        .map_err(|error| format!("could not open audio capture: {error}"))
}

fn input_stream_u16(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    sender: &SyncSender<Vec<i16>>,
    failure: &Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, String> {
    use cpal::traits::DeviceTrait;
    let sender = sender.clone();
    let failure = Arc::clone(failure);
    let callback_failure = Arc::clone(&failure);
    device
        .build_input_stream(
            config,
            move |input: &[u16], _| {
                send_audio_block(
                    &sender,
                    input
                        .iter()
                        .map(|sample| (i32::from(*sample) - 32_768) as i16)
                        .collect(),
                    &callback_failure,
                );
            },
            move |error| set_capture_failure(&failure, error.to_string()),
            None,
        )
        .map_err(|error| format!("could not open audio capture: {error}"))
}

fn send_audio_block(
    sender: &SyncSender<Vec<i16>>,
    samples: Vec<i16>,
    failure: &Arc<Mutex<Option<String>>>,
) {
    if samples.is_empty() {
        return;
    }
    match sender.try_send(samples) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => set_capture_failure(
            failure,
            "the audio writer could not keep up with the capture device".to_owned(),
        ),
        Err(TrySendError::Disconnected(_)) => {
            set_capture_failure(failure, "the audio writer stopped unexpectedly".to_owned())
        }
    }
}

fn set_capture_failure(failure: &Arc<Mutex<Option<String>>>, error: String) {
    let mut current = locked(failure);
    if current.is_none() {
        *current = Some(error);
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

const RECOVERY_VERSION: u32 = 1;
const RECOVERY_SUFFIX: &str = ".recovery.json";

#[derive(serde::Deserialize, serde::Serialize)]
struct RecoveryMarker {
    version: u32,
    kind: RecordingKind,
}

/// Finds recordings left behind by an interrupted process and turns every
/// usable capture into normal media files. A marker is removed only after its
/// files were recovered, so a missing encoder or a temporarily locked file is
/// retried on the next launch.
pub fn recover_interrupted(dirs: &AppDirs) -> RecoveryReport {
    let folder = dirs.data.join("recordings");
    let mut report = RecoveryReport::default();
    let Ok(entries) = std::fs::read_dir(&folder) else {
        return report;
    };
    let mut markers: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(RECOVERY_SUFFIX))
        })
        .collect();
    markers.sort();
    for marker in markers {
        match recover_marker(&marker) {
            Ok(files) if !files.is_empty() => {
                remove_recovery_marker(&marker);
                report.files.extend(files);
            }
            Ok(_) => report.errors.push(format!(
                "{} contains no usable recording data",
                marker.display()
            )),
            Err(error) => report
                .errors
                .push(format!("could not recover {}: {error}", marker.display())),
        }
    }
    report
}

fn write_recovery_marker(output: &Path, kind: RecordingKind) -> Result<PathBuf, String> {
    let marker = recovery_marker_path(output);
    let temporary = marker.with_file_name(format!(
        "{}.tmp",
        marker
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("recording.recovery.json")
    ));
    let bytes = serde_json::to_vec_pretty(&RecoveryMarker {
        version: RECOVERY_VERSION,
        kind,
    })
    .map_err(|error| format!("could not describe recording recovery: {error}"))?;
    let mut file = File::create(&temporary)
        .map_err(|error| format!("could not create {}: {error}", temporary.display()))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    std::fs::rename(&temporary, &marker).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("could not arm recording recovery: {error}")
    })?;
    Ok(marker)
}

fn recovery_marker_path(output: &Path) -> PathBuf {
    let name = output
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("recording");
    output.with_file_name(format!("{name}{RECOVERY_SUFFIX}"))
}

fn output_from_recovery_marker(marker: &Path) -> Result<PathBuf, String> {
    let name = marker
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "the recovery marker has no file name".to_owned())?;
    let output = name
        .strip_suffix(RECOVERY_SUFFIX)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "the recovery marker name is invalid".to_owned())?;
    Ok(marker.with_file_name(output))
}

fn remove_recovery_marker(marker: &Path) {
    let _ = std::fs::remove_file(marker);
}

fn recover_marker(marker: &Path) -> Result<Vec<PathBuf>, String> {
    let bytes = std::fs::read(marker)
        .map_err(|error| format!("could not read recovery marker: {error}"))?;
    let recovery: RecoveryMarker = serde_json::from_slice(&bytes)
        .map_err(|error| format!("the recovery marker is invalid: {error}"))?;
    if recovery.version != RECOVERY_VERSION {
        return Err(format!(
            "unsupported recording recovery version {}",
            recovery.version
        ));
    }
    let output = output_from_recovery_marker(marker)?;
    match recovery.kind {
        RecordingKind::Screen => recover_screen_file(&output).map(|path| vec![path]),
        RecordingKind::Microphone | RecordingKind::SystemAudio => {
            repair_pcm16_wav(&output).map(|path| vec![path])
        }
        RecordingKind::ScreenWithMicrophone
        | RecordingKind::ScreenWithSystemAudio
        | RecordingKind::ScreenWithMicrophoneAndSystemAudio => {
            recover_combined_recording(recovery.kind, &output)
        }
    }
}

fn recover_screen_file(output: &Path) -> Result<PathBuf, String> {
    let sections = screen_sections(output)?;
    if sections.is_empty() {
        return completed_file(output.to_path_buf(), "interrupted screen recording");
    }
    let _ = std::fs::remove_file(output);
    let result = if sections.len() == 1 {
        std::fs::rename(&sections[0], output)
            .map_err(|error| format!("could not recover screen recording: {error}"))
            .and_then(|_| completed_file(output.to_path_buf(), "interrupted screen recording"))
    } else {
        concat_screen_segments(&sections, output)
    };
    if result.is_ok() {
        for section in sections {
            let _ = std::fs::remove_file(section);
        }
    }
    result
}

fn screen_sections(output: &Path) -> Result<Vec<PathBuf>, String> {
    let folder = output
        .parent()
        .ok_or_else(|| "the recording output has no parent folder".to_owned())?;
    let stem = output
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("recording");
    let prefix = format!("{stem}.section-");
    let mut sections: Vec<PathBuf> = std::fs::read_dir(folder)
        .map_err(|error| format!("could not list recording sections: {error}"))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".part.mp4"))
        })
        .collect();
    sections.sort();
    Ok(sections)
}

fn repair_pcm16_wav(path: &Path) -> Result<PathBuf, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| format!("could not open interrupted audio: {error}"))?;
    let length = file
        .metadata()
        .map_err(|error| format!("could not inspect interrupted audio: {error}"))?
        .len();
    if length <= 44 {
        return Err("the interrupted audio contains no samples".to_owned());
    }
    let mut header = [0_u8; 44];
    file.read_exact(&mut header)
        .map_err(|error| format!("could not read interrupted WAV header: {error}"))?;
    if &header[0..4] != b"RIFF"
        || &header[8..12] != b"WAVE"
        || &header[12..16] != b"fmt "
        || &header[36..40] != b"data"
    {
        return Err("the interrupted audio is not a Concat PCM WAV file".to_owned());
    }
    let channels = u16::from_le_bytes([header[22], header[23]]);
    let sample_rate = u32::from_le_bytes([header[24], header[25], header[26], header[27]]);
    let block_align = u16::from_le_bytes([header[32], header[33]]);
    if channels == 0 || sample_rate == 0 || block_align == 0 {
        return Err("the interrupted WAV header is incomplete".to_owned());
    }
    let available = length - 44;
    let aligned = available - available % u64::from(block_align);
    if aligned == 0 || aligned > u64::from(u32::MAX) {
        return Err("the interrupted audio has an unsupported size".to_owned());
    }
    if aligned != available {
        file.set_len(44 + aligned)
            .map_err(|error| format!("could not align interrupted audio: {error}"))?;
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|error| format!("could not repair interrupted audio: {error}"))?;
    write_pcm16_wav_header(&mut file, channels, sample_rate, aligned as u32, path)?;
    file.sync_all()
        .map_err(|error| format!("could not finish interrupted audio: {error}"))?;
    Ok(path.to_path_buf())
}

fn recover_combined_recording(kind: RecordingKind, output: &Path) -> Result<Vec<PathBuf>, String> {
    let sources: &[AudioSource] = match kind {
        RecordingKind::ScreenWithMicrophone => &[AudioSource::Microphone],
        RecordingKind::ScreenWithSystemAudio => &[AudioSource::System],
        RecordingKind::ScreenWithMicrophoneAndSystemAudio => {
            &[AudioSource::Microphone, AudioSource::System]
        }
        _ => &[],
    };
    let video_path = output.with_extension("video.part.mp4");
    let audio_paths: Vec<(PathBuf, AudioSource)> = sources
        .iter()
        .map(|source| {
            (
                output.with_extension(format!("{}.part.wav", source.slug())),
                *source,
            )
        })
        .collect();
    let has_parts = video_path.is_file()
        || screen_sections(&video_path).is_ok_and(|sections| !sections.is_empty())
        || audio_paths.iter().any(|(path, _)| path.is_file());
    if !has_parts && output.is_file() {
        return completed_file(output.to_path_buf(), "recovered combined recording")
            .map(|path| vec![path]);
    }
    let video = recover_screen_file(&video_path).ok();
    let audio: Vec<(PathBuf, AudioSource)> = sources
        .iter()
        .zip(audio_paths)
        .filter_map(|(source, (path, _))| repair_pcm16_wav(&path).ok().map(|path| (path, *source)))
        .collect();

    if let Some(video) = video {
        if audio.is_empty() {
            let _ = std::fs::remove_file(output);
            std::fs::rename(&video, output)
                .map_err(|error| format!("could not keep recovered screen video: {error}"))?;
            return Ok(vec![output.to_path_buf()]);
        }
        let inputs: Vec<MuxInput<'_>> = audio
            .iter()
            .map(|(path, source)| MuxInput {
                path,
                delay: Duration::ZERO,
                source: *source,
            })
            .collect();
        if mux_recording(&video, &inputs, output).is_ok() {
            let _ = std::fs::remove_file(video);
            for (path, _) in audio {
                let _ = std::fs::remove_file(path);
            }
            return Ok(vec![output.to_path_buf()]);
        }
        let mut files = vec![keep_recovered_component(&video, output, "Screen", "mp4")?];
        for (path, source) in audio {
            files.push(keep_recovered_component(
                &path,
                output,
                source.title(),
                "wav",
            )?);
        }
        return Ok(files);
    }

    let mut files = Vec::new();
    for (path, source) in audio {
        files.push(keep_recovered_component(
            &path,
            output,
            source.title(),
            "wav",
        )?);
    }
    if files.is_empty() {
        Err("no usable screen or audio capture was found".to_owned())
    } else {
        Ok(files)
    }
}

fn keep_recovered_component(
    source: &Path,
    output: &Path,
    label: &str,
    extension: &str,
) -> Result<PathBuf, String> {
    let stem = output
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("Concat Recording");
    let target = output.with_file_name(format!("{stem} Recovered {label}.{extension}"));
    let _ = std::fs::remove_file(&target);
    std::fs::rename(source, &target)
        .map_err(|error| format!("could not keep recovered {label}: {error}"))?;
    completed_file(target, &format!("recovered {label}"))
}

fn output_path(dirs: &AppDirs, kind: RecordingKind) -> Result<PathBuf, String> {
    let folder = dirs.data.join("recordings");
    std::fs::create_dir_all(&folder)
        .map_err(|error| format!("could not create {}: {error}", folder.display()))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let (label, extension) = match kind {
        RecordingKind::Screen => ("Screen", "mp4"),
        RecordingKind::Microphone => ("Microphone", "wav"),
        RecordingKind::ScreenWithMicrophone => ("Screen and Microphone", "mp4"),
        RecordingKind::SystemAudio => ("System Audio", "wav"),
        RecordingKind::ScreenWithSystemAudio => ("Screen and System Audio", "mp4"),
        RecordingKind::ScreenWithMicrophoneAndSystemAudio => {
            ("Screen Microphone and System Audio", "mp4")
        }
    };
    Ok(folder.join(format!(
        "Concat {label} Recording {stamp}-{}.{}",
        std::process::id(),
        extension
    )))
}

fn screen_arguments(fps: f64, output: &Path) -> Vec<String> {
    let fps = if fps.is_finite() {
        fps.clamp(1.0, 240.0)
    } else {
        30.0
    };
    vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-f".into(),
        "gdigrab".into(),
        "-framerate".into(),
        format!("{fps:.3}"),
        "-draw_mouse".into(),
        "1".into(),
        "-i".into(),
        "desktop".into(),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "ultrafast".into(),
        "-crf".into(),
        "18".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-movflags".into(),
        "+faststart".into(),
        "-y".into(),
        output.to_string_lossy().into_owned(),
    ]
}

fn screen_concat_arguments(list: &Path, output: &Path) -> Vec<String> {
    vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list.to_string_lossy().into_owned(),
        "-c".into(),
        "copy".into(),
        "-movflags".into(),
        "+faststart".into(),
        "-y".into(),
        output.to_string_lossy().into_owned(),
    ]
}

fn concat_screen_segments(segments: &[PathBuf], output: &Path) -> Result<PathBuf, String> {
    let list = output.with_extension("sections.part.txt");
    let mut file = File::create(&list)
        .map_err(|error| format!("could not create screen section list: {error}"))?;
    for segment in segments {
        let path = segment.to_string_lossy().replace('\\', "/");
        let escaped = path.replace('\'', "'\\''");
        writeln!(file, "file '{escaped}'")
            .map_err(|error| format!("could not write screen section list: {error}"))?;
    }
    file.flush()
        .map_err(|error| format!("could not finish screen section list: {error}"))?;

    let ffmpeg = ffmpeg_program();
    let mut command = Command::new(&ffmpeg);
    command
        .args(screen_concat_arguments(&list, output))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_child_window(&mut command);
    let status = command.status().map_err(|error| {
        format!(
            "could not join paused screen recording sections with {}: {error}",
            ffmpeg.display()
        )
    });
    let _ = std::fs::remove_file(&list);
    let status = status?;
    if !status.success() {
        return Err(format!("screen section join exited with {status}"));
    }
    completed_file(output.to_path_buf(), "screen recording")
}

struct MuxInput<'a> {
    path: &'a Path,
    delay: Duration,
    source: AudioSource,
}

fn mux_arguments(video: &Path, audio: &[MuxInput<'_>], output: &Path) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-i".into(),
        video.to_string_lossy().into_owned(),
    ];
    for input in audio {
        args.extend([
            "-itsoffset".into(),
            format!("{:.6}", input.delay.as_secs_f64()),
            "-i".into(),
            input.path.to_string_lossy().into_owned(),
        ]);
    }
    args.extend(["-map".into(), "0:v:0".into()]);
    for (index, input) in audio.iter().enumerate() {
        args.extend([
            "-map".into(),
            format!("{}:a:0", index + 1),
            format!("-metadata:s:a:{index}"),
            format!("title={}", input.source.title()),
            format!("-metadata:s:a:{index}"),
            format!("handler_name={}", input.source.title()),
        ]);
    }
    args.extend([
        "-c:v".into(),
        "copy".into(),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        "192k".into(),
        "-movflags".into(),
        "+faststart".into(),
        "-y".into(),
        output.to_string_lossy().into_owned(),
    ]);
    args
}

fn mux_recording(video: &Path, audio: &[MuxInput<'_>], output: &Path) -> Result<PathBuf, String> {
    let ffmpeg = ffmpeg_program();
    let mut command = Command::new(&ffmpeg);
    command
        .args(mux_arguments(video, audio, output))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_child_window(&mut command);
    let status = command.status().map_err(|error| {
        format!(
            "could not combine screen and audio with {}: {error}",
            ffmpeg.display()
        )
    })?;
    if !status.success() {
        return Err(format!("screen and audio mux exited with {status}"));
    }
    completed_file(output.to_path_buf(), "screen and audio recording")
}

fn ffmpeg_program() -> PathBuf {
    if let Some(path) = std::env::var_os("CONCAT_FFMPEG").filter(|value| !value.is_empty()) {
        return path.into();
    }
    if let Some(root) = std::env::var_os("FFMPEG_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(root).join("bin").join(executable("ffmpeg"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(folder) = exe.parent()
    {
        let beside = folder.join(executable("ffmpeg"));
        if beside.is_file() {
            return beside;
        }
    }
    PathBuf::from(executable("ffmpeg"))
}

fn executable(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

#[cfg(windows)]
fn hide_child_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
fn hide_child_window(_command: &mut Command) {}

#[cfg(windows)]
fn attach_child_job(child: &Child) -> Result<ChildJob, String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    // SAFETY: null security/name pointers request an unnamed job with default
    // security. The returned handle is checked before use.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(format!(
            "could not create the screen-recorder job: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `limits` has the exact structure and size named by the
    // information class, and `job` is a live job handle owned here.
    let configured = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    };
    if configured == 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: this branch still owns the live job handle.
        unsafe { CloseHandle(job) };
        return Err(format!(
            "could not configure the screen-recorder job: {error}"
        ));
    }
    let process = child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    // SAFETY: both handles are live, and the process remains owned by Child.
    let assigned = unsafe { AssignProcessToJobObject(job, process) };
    if assigned == 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: this branch still owns the live job handle.
        unsafe { CloseHandle(job) };
        return Err(format!("could not protect the screen recorder: {error}"));
    }
    Ok(ChildJob(job))
}

#[cfg(not(windows))]
fn attach_child_job(_child: &Child) -> Result<ChildJob, String> {
    Ok(ChildJob)
}

const AUDIO_WRITER_QUEUE_BLOCKS: usize = 64;

fn start_pcm16_wav_writer(
    path: &Path,
    channels: u16,
    sample_rate: u32,
) -> Result<(SyncSender<Vec<i16>>, JoinHandle<Result<u64, String>>), String> {
    let mut file = File::create(path)
        .map_err(|error| format!("could not create {}: {error}", path.display()))?;
    write_pcm16_wav_header(&mut file, channels, sample_rate, 0, path)?;
    let (sender, receiver) = mpsc::sync_channel::<Vec<i16>>(AUDIO_WRITER_QUEUE_BLOCKS);
    let writer_path = path.to_path_buf();
    let writer = std::thread::Builder::new()
        .name("concat-audio-writer".to_owned())
        .spawn(move || {
            let mut written_bytes = 0_u64;
            while let Ok(samples) = receiver.recv() {
                let block_bytes = u64::try_from(samples.len())
                    .ok()
                    .and_then(|samples| samples.checked_mul(2))
                    .ok_or_else(|| "audio sample block is too large".to_owned())?;
                if written_bytes
                    .checked_add(block_bytes)
                    .is_none_or(|bytes| bytes > u64::from(u32::MAX))
                {
                    return Err("audio recording is too large for a WAV file".to_owned());
                }
                let bytes: Vec<u8> = samples
                    .into_iter()
                    .flat_map(|sample| sample.to_le_bytes())
                    .collect();
                file.write_all(&bytes).map_err(|error| {
                    format!("could not write {}: {error}", writer_path.display())
                })?;
                written_bytes += block_bytes;
            }
            file.seek(SeekFrom::Start(0))
                .map_err(|error| format!("could not finish {}: {error}", writer_path.display()))?;
            write_pcm16_wav_header(
                &mut file,
                channels,
                sample_rate,
                written_bytes as u32,
                &writer_path,
            )?;
            file.flush()
                .map_err(|error| format!("could not finish {}: {error}", writer_path.display()))?;
            Ok(written_bytes / 2)
        })
        .map_err(|error| {
            let _ = std::fs::remove_file(path);
            format!(
                "could not start audio writer for {}: {error}",
                path.display()
            )
        })?;
    Ok((sender, writer))
}

fn write_pcm16_wav_header(
    file: &mut File,
    channels: u16,
    sample_rate: u32,
    data_bytes: u32,
    path: &Path,
) -> Result<(), String> {
    let riff_bytes = 36_u32
        .checked_add(data_bytes)
        .ok_or_else(|| "audio recording is too large for a WAV file".to_owned())?;
    let block_align = channels
        .checked_mul(2)
        .ok_or_else(|| "audio channel count is too large for a WAV file".to_owned())?;
    let byte_rate = sample_rate
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| "audio sample rate is too large for a WAV file".to_owned())?;
    file.write_all(b"RIFF")
        .and_then(|_| file.write_all(&riff_bytes.to_le_bytes()))
        .and_then(|_| file.write_all(b"WAVEfmt "))
        .and_then(|_| file.write_all(&16_u32.to_le_bytes()))
        .and_then(|_| file.write_all(&1_u16.to_le_bytes()))
        .and_then(|_| file.write_all(&channels.to_le_bytes()))
        .and_then(|_| file.write_all(&sample_rate.to_le_bytes()))
        .and_then(|_| file.write_all(&byte_rate.to_le_bytes()))
        .and_then(|_| file.write_all(&block_align.to_le_bytes()))
        .and_then(|_| file.write_all(&16_u16.to_le_bytes()))
        .and_then(|_| file.write_all(b"data"))
        .and_then(|_| file.write_all(&data_bytes.to_le_bytes()))
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

fn completed_file(path: PathBuf, what: &str) -> Result<PathBuf, String> {
    let length = std::fs::metadata(&path)
        .map_err(|error| format!("could not read finished {what}: {error}"))?
        .len();
    if length == 0 {
        let _ = std::fs::remove_file(&path);
        Err(format!("the finished {what} is empty"))
    } else {
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "concat-recording-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn screen_recipe_captures_the_desktop_at_the_requested_rate() {
        let output = Path::new("take.mp4");
        let args = screen_arguments(29.97, output);
        assert!(args.windows(2).any(|pair| pair == ["-f", "gdigrab"]));
        assert!(args.windows(2).any(|pair| pair == ["-i", "desktop"]));
        assert!(args.windows(2).any(|pair| pair == ["-framerate", "29.970"]));
        assert_eq!(args.last().unwrap(), "take.mp4");
    }

    #[test]
    fn invalid_screen_rate_falls_back_to_thirty() {
        let args = screen_arguments(f64::NAN, Path::new("take.mp4"));
        assert!(args.windows(2).any(|pair| pair == ["-framerate", "30.000"]));
    }

    #[test]
    fn paused_screen_sections_have_distinct_paths_and_join_without_reencoding() {
        let output = Path::new("take.mp4");
        assert_eq!(
            screen_segment_path(output, 0),
            PathBuf::from("take.section-0000.part.mp4")
        );
        assert_eq!(
            screen_segment_path(output, 3),
            PathBuf::from("take.section-0003.part.mp4")
        );
        let args = screen_concat_arguments(Path::new("sections.txt"), output);
        assert!(args.windows(2).any(|pair| pair == ["-f", "concat"]));
        assert!(args.windows(2).any(|pair| pair == ["-safe", "0"]));
        assert!(args.windows(2).any(|pair| pair == ["-c", "copy"]));
        assert_eq!(args.last().unwrap(), "take.mp4");
    }

    #[test]
    fn idle_recorder_cannot_pause_or_resume() {
        let mut recorder = Recorder::default();
        assert!(!recorder.is_paused());
        assert_eq!(recorder.pause().unwrap_err(), "no recording is running");
        assert_eq!(
            recorder.resume().unwrap_err(),
            "the recording is not paused"
        );
    }

    #[test]
    fn combined_recipe_keeps_two_named_audio_tracks_and_start_alignment() {
        let audio = [
            MuxInput {
                path: Path::new("voice.wav"),
                delay: Duration::from_millis(125),
                source: AudioSource::Microphone,
            },
            MuxInput {
                path: Path::new("desktop.wav"),
                delay: Duration::from_millis(80),
                source: AudioSource::System,
            },
        ];
        let args = mux_arguments(Path::new("picture.mp4"), &audio, Path::new("take.mp4"));
        assert!(args.windows(2).any(|pair| pair == ["-i", "picture.mp4"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-itsoffset", "0.125000"])
        );
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|pair| pair == ["-c:a", "aac"]));
        assert!(args.windows(2).any(|pair| pair == ["-map", "0:v:0"]));
        assert!(args.windows(2).any(|pair| pair == ["-map", "1:a:0"]));
        assert!(args.windows(2).any(|pair| pair == ["-map", "2:a:0"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-metadata:s:a:0", "title=Microphone"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-metadata:s:a:1", "title=System Audio"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-metadata:s:a:0", "handler_name=Microphone"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-metadata:s:a:1", "handler_name=System Audio"])
        );
        assert_eq!(args.last().unwrap(), "take.mp4");
    }

    #[test]
    fn streaming_audio_writer_makes_a_standard_pcm_wav() {
        let root = temp("wav");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("take.wav");
        let (sender, writer) = start_pcm16_wav_writer(&path, 2, 48_000).unwrap();
        sender.send(vec![i16::MIN, 0]).unwrap();
        sender.send(vec![i16::MAX / 2, i16::MAX]).unwrap();
        drop(sender);
        assert_eq!(writer.join().unwrap().unwrap(), 4);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 2);
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            48_000
        );
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 8);
        assert_eq!(
            i16::from_le_bytes(bytes[44..46].try_into().unwrap()),
            i16::MIN
        );
        assert_eq!(
            i16::from_le_bytes(bytes[50..52].try_into().unwrap()),
            i16::MAX
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_audio_repairs_its_header_and_clears_the_marker() {
        let root = temp("recover-wav");
        let dirs = AppDirs::under(&root);
        let folder = root.join("recordings");
        std::fs::create_dir_all(&folder).unwrap();
        let output = folder.join("Interrupted Microphone.wav");
        let marker = write_recovery_marker(&output, RecordingKind::Microphone).unwrap();
        let (sender, writer) = start_pcm16_wav_writer(&output, 2, 48_000).unwrap();
        sender.send(vec![1, 2, 3, 4]).unwrap();
        drop(sender);
        writer.join().unwrap().unwrap();
        let mut file = OpenOptions::new().write(true).open(&output).unwrap();
        file.seek(SeekFrom::Start(4)).unwrap();
        file.write_all(&0_u32.to_le_bytes()).unwrap();
        file.seek(SeekFrom::Start(40)).unwrap();
        file.write_all(&0_u32.to_le_bytes()).unwrap();
        drop(file);

        let recovered = recover_interrupted(&dirs);
        assert!(recovered.errors.is_empty());
        assert_eq!(recovered.files, vec![output.clone()]);
        assert!(!marker.exists());
        let bytes = std::fs::read(&output).unwrap();
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 44);
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 8);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_screen_keeps_a_completed_section() {
        let root = temp("recover-screen");
        let dirs = AppDirs::under(&root);
        let folder = root.join("recordings");
        std::fs::create_dir_all(&folder).unwrap();
        let output = folder.join("Interrupted Screen.mp4");
        let marker = write_recovery_marker(&output, RecordingKind::Screen).unwrap();
        let section = screen_segment_path(&output, 0);
        std::fs::write(&section, b"completed mp4 section").unwrap();

        let recovered = recover_interrupted(&dirs);
        assert!(recovered.errors.is_empty());
        assert_eq!(recovered.files, vec![output.clone()]);
        assert_eq!(std::fs::read(&output).unwrap(), b"completed mp4 section");
        assert!(!section.exists());
        assert!(!marker.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unreadable_recovery_marker_is_kept_for_a_later_retry() {
        let root = temp("recover-marker");
        let dirs = AppDirs::under(&root);
        let folder = root.join("recordings");
        std::fs::create_dir_all(&folder).unwrap();
        let output = folder.join("Interrupted Screen.mp4");
        let marker = recovery_marker_path(&output);
        std::fs::write(&marker, b"not json").unwrap();

        let recovered = recover_interrupted(&dirs);
        assert!(recovered.files.is_empty());
        assert_eq!(recovered.errors.len(), 1);
        assert!(marker.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recording_paths_are_kept_under_the_app_data_folder() {
        let root = temp("path");
        let dirs = AppDirs::under(&root);
        let screen = output_path(&dirs, RecordingKind::Screen).unwrap();
        let microphone = output_path(&dirs, RecordingKind::Microphone).unwrap();
        let combined = output_path(&dirs, RecordingKind::ScreenWithMicrophone).unwrap();
        let system = output_path(&dirs, RecordingKind::SystemAudio).unwrap();
        let all = output_path(&dirs, RecordingKind::ScreenWithMicrophoneAndSystemAudio).unwrap();
        assert_eq!(screen.parent(), Some(root.join("recordings").as_path()));
        assert_eq!(
            screen.extension().and_then(|value| value.to_str()),
            Some("mp4")
        );
        assert_eq!(
            microphone.extension().and_then(|value| value.to_str()),
            Some("wav")
        );
        assert_eq!(
            combined.extension().and_then(|value| value.to_str()),
            Some("mp4")
        );
        assert_eq!(
            system.extension().and_then(|value| value.to_str()),
            Some("wav")
        );
        assert_eq!(
            all.extension().and_then(|value| value.to_str()),
            Some("mp4")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a Windows default output device"]
    fn windows_system_audio_loopback_stream_opens() {
        let root = temp("loopback");
        std::fs::create_dir_all(&root).unwrap();
        let devices = audio_devices(AudioDeviceKind::SystemOutput)
            .expect("Windows output devices can be enumerated");
        let selected = devices
            .iter()
            .find(|device| device.is_default)
            .or_else(|| devices.first())
            .expect("at least one Windows output device is available");
        let recording = start_system_audio_capture(root.join("system.wav"), Some(&selected.id))
            .expect("the default output opens in WASAPI loopback mode");
        std::thread::sleep(Duration::from_millis(100));
        recording.pause().expect("the loopback stream pauses");
        std::thread::sleep(Duration::from_millis(50));
        recording.resume().expect("the loopback stream resumes");
        std::thread::sleep(Duration::from_millis(100));
        recording.discard();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "captures the Windows desktop with FFmpeg"]
    fn windows_screen_pause_joins_two_sections() {
        let root = temp("screen-pause");
        std::fs::create_dir_all(&root).unwrap();
        let output = root.join("screen.mp4");
        let mut recording =
            start_screen_capture(output.clone(), 10.0).expect("the Windows desktop capture starts");
        std::thread::sleep(Duration::from_millis(300));
        recording.pause().expect("the first section finishes");
        std::thread::sleep(Duration::from_millis(100));
        recording.resume().expect("the second section starts");
        std::thread::sleep(Duration::from_millis(300));
        let finished = recording.finish().expect("the sections join");
        assert_eq!(finished, output);
        assert!(std::fs::metadata(&finished).unwrap().len() > 0);
        std::fs::remove_dir_all(root).unwrap();
    }
}
