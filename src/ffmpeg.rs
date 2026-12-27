//! Streaming raw-RGBA FFmpeg encoding for single-take export (MP4 / GIF, optional
//! annotations and closeup crop) and anchor-aligned side-by-side take comparisons.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use image::RgbaImage;

use crate::model::{ActionRecord, PixelRect, PointI32, ReelError, TakeManifest};
use crate::render::{self, AnnotateOptions, CompareRenderConfig};
use crate::review::Take;
use crate::win32;

/// Supported FFmpeg video/animation output formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Mp4,
    Gif,
}

impl OutputFormat {
    pub fn from_path(path: &Path) -> Result<Self, ReelError> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        match ext.as_deref() {
            Some("mp4") => Ok(OutputFormat::Mp4),
            Some("gif") => Ok(OutputFormat::Gif),
            Some(other) => Err(ReelError::InvalidInput(format!(
                "unsupported output format '.{other}' for '{}'; expected .mp4 or .gif",
                path.display()
            ))),
            None => Err(ReelError::InvalidInput(format!(
                "output path '{}' must have a .mp4 or .gif extension",
                path.display()
            ))),
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            OutputFormat::Mp4 => "mp4",
            OutputFormat::Gif => "gif",
        }
    }
}

/// Options for `export_take`.
#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub ffmpeg_bin: String,
    pub annotate: bool,
    pub closeup: bool,
    pub region: Option<String>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            ffmpeg_bin: "ffmpeg".to_string(),
            annotate: false,
            closeup: false,
            region: None,
        }
    }
}

/// Options for `compare_takes`.
#[derive(Debug, Clone)]
pub struct CompareOptions {
    pub ffmpeg_bin: String,
    pub anchor: Option<String>,
    pub before_label: String,
    pub after_label: String,
    pub annotate: bool,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            ffmpeg_bin: "ffmpeg".to_string(),
            anchor: None,
            before_label: "Before".to_string(),
            after_label: "After".to_string(),
            annotate: false,
        }
    }
}

/// Summary returned after a successful export or comparison encode.
#[derive(Debug, Clone)]
pub struct EncodeReport {
    pub out_path: std::path::PathBuf,
    pub format: OutputFormat,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frame_count: usize,
}

/// Resolves the closeup crop rectangle if `opts.closeup` is requested.
pub fn resolve_closeup_rect(
    manifest: &TakeManifest,
    opts: &ExportOptions,
) -> Result<Option<PixelRect>, ReelError> {
    if !opts.closeup {
        if opts.region.is_some() {
            return Err(ReelError::InvalidInput(
                "--region requires --closeup".to_string(),
            ));
        }
        return Ok(None);
    }
    if let Some(target) = &opts.region {
        let matches: Vec<_> = manifest
            .regions
            .iter()
            .filter(|r| r.name == *target || r.selector == *target)
            .collect();
        return match matches.as_slice() {
            [region] => Ok(Some(region.pixel_bounds)),
            [] => {
                let avail = manifest
                    .regions
                    .iter()
                    .map(|r| format!("{} ({})", r.name, r.selector))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(ReelError::InvalidInput(format!(
                    "closeup region '{target}' not found (available watched regions: [{avail}])"
                )))
            }
            _ => Err(ReelError::InvalidInput(format!(
                "closeup region '{target}' matched {} watched regions; specify an unambiguous region name",
                matches.len()
            ))),
        };
    }

    match manifest.regions.as_slice() {
        [region] => Ok(Some(region.pixel_bounds)),
        [] => Err(ReelError::InvalidInput(
            "cannot export --closeup: take has no watched regions".to_string(),
        )),
        many => {
            let names = many
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(ReelError::InvalidInput(format!(
                "cannot infer --closeup region: take has {} watched regions [{names}]; specify --region <name>",
                many.len()
            )))
        }
    }
}

/// Renders one export frame (applying optional closeup crop and annotations, without padding)
/// from a validated `Take` without mutating any source PNG on disk.
pub fn render_export_frame(
    take: &Take,
    frame_index: usize,
    opts: &ExportOptions,
) -> Result<RgbaImage, ReelError> {
    let frame = take.manifest.frames.get(frame_index).ok_or_else(|| {
        ReelError::InvalidInput(format!(
            "frame index {frame_index} out of bounds (frame_count={})",
            take.manifest.frames.len()
        ))
    })?;
    let crop_rect = resolve_closeup_rect(&take.manifest, opts)?;
    let raw_path = take.sample_path(frame.sample_id)?;
    let raw = image::open(&raw_path)
        .map_err(|err| {
            ReelError::InvalidTake(format!(
                "failed to decode sample PNG '{}': {err}",
                raw_path.display()
            ))
        })?
        .to_rgba8();

    let (mut working, crop_origin) = match crop_rect {
        Some(rect) => (
            render::crop_region(&raw, rect)?,
            PointI32 {
                x: rect.x as i32,
                y: rect.y as i32,
            },
        ),
        None => (raw, PointI32 { x: 0, y: 0 }),
    };

    if opts.annotate {
        render::annotate_frame(
            &mut working,
            &take.manifest,
            frame,
            &AnnotateOptions {
                enabled: true,
                crop_origin,
            },
        );
    }

    Ok(working)
}

/// Exports a validated `Take` directory to `.mp4` (silent H.264 `yuv420p`) or `.gif`
/// by streaming raw RGBA frames frame-by-frame to FFmpeg stdin in O(1) memory.
pub fn export_take(
    take_dir: impl AsRef<Path>,
    out_path: impl AsRef<Path>,
    opts: &ExportOptions,
) -> Result<EncodeReport, ReelError> {
    let out_path = out_path.as_ref();
    if out_path.exists() {
        return Err(ReelError::OutputExists {
            path: out_path.to_path_buf(),
        });
    }
    let format = OutputFormat::from_path(out_path)?;
    let take = Take::load(take_dir)?;
    export_loaded_take(&take, out_path, format, opts)
}

/// Internal helper used by both `export_take` and Stage 2 of `record_shot`.
pub(crate) fn export_loaded_take(
    take: &Take,
    out_path: &Path,
    format: OutputFormat,
    opts: &ExportOptions,
) -> Result<EncodeReport, ReelError> {
    if out_path.exists() {
        return Err(ReelError::OutputExists {
            path: out_path.to_path_buf(),
        });
    }
    let crop_rect = resolve_closeup_rect(&take.manifest, opts)?;
    let (base_w, base_h) = match crop_rect {
        Some(rect) => (rect.width, rect.height),
        None => (
            take.manifest.environment.frame_px.width,
            take.manifest.environment.frame_px.height,
        ),
    };
    let (enc_w, enc_h) = match format {
        OutputFormat::Mp4 => (even_dim(base_w), even_dim(base_h)),
        OutputFormat::Gif => (base_w, base_h),
    };
    let fps = take.manifest.shot.fps;

    let mut encoder = FfmpegPipe::spawn(&opts.ffmpeg_bin, out_path, format, enc_w, enc_h, fps)?;
    let mut cached_sample: Option<(usize, RgbaImage)> = None;

    for frame in &take.manifest.frames {
        let raw_img = load_cached_sample(take, frame.sample_id, &mut cached_sample)?;
        let (mut working, crop_origin) = match crop_rect {
            Some(rect) => (
                render::crop_region(raw_img, rect)?,
                PointI32 {
                    x: rect.x as i32,
                    y: rect.y as i32,
                },
            ),
            None => (raw_img.clone(), PointI32 { x: 0, y: 0 }),
        };
        if opts.annotate {
            render::annotate_frame(
                &mut working,
                &take.manifest,
                frame,
                &AnnotateOptions {
                    enabled: true,
                    crop_origin,
                },
            );
        }
        let final_frame = match format {
            OutputFormat::Mp4 => render::pad_even(&working),
            OutputFormat::Gif => working,
        };
        debug_assert_eq!(final_frame.width(), enc_w);
        debug_assert_eq!(final_frame.height(), enc_h);
        if let Err(err) = encoder.write_frame(&final_frame) {
            encoder.abort();
            return Err(err);
        }
    }

    encoder.finish()?;

    Ok(EncodeReport {
        out_path: out_path.to_path_buf(),
        format,
        width: enc_w,
        height: enc_h,
        fps,
        frame_count: take.manifest.frames.len(),
    })
}

/// Validates alignment between two takes and streams a synchronized side-by-side
/// comparison video (`.mp4` or `.gif`) directly to FFmpeg.
pub fn compare_takes(
    before_dir: impl AsRef<Path>,
    after_dir: impl AsRef<Path>,
    out_path: impl AsRef<Path>,
    opts: &CompareOptions,
) -> Result<EncodeReport, ReelError> {
    let out_path = out_path.as_ref();
    if out_path.exists() {
        return Err(ReelError::OutputExists {
            path: out_path.to_path_buf(),
        });
    }
    let format = OutputFormat::from_path(out_path)?;
    let before = Take::load(before_dir)?;
    let after = Take::load(after_dir)?;

    let (before_anchor, _after_anchor) =
        validate_compare_alignment(&before.manifest, &after.manifest, opts.anchor.as_deref())?;

    let (before_subtitle, after_subtitle) =
        build_compare_subtitles(&before.manifest, &after.manifest);
    let render_cfg = CompareRenderConfig {
        before_label: opts.before_label.clone(),
        after_label: opts.after_label.clone(),
        before_subtitle,
        after_subtitle,
        annotate: opts.annotate,
    };

    let src_w = before.manifest.environment.frame_px.width;
    let src_h = before.manifest.environment.frame_px.height;
    let raw_w = src_w * 2 + render::COMPARE_GUTTER_PX;
    let raw_h = render::COMPARE_HEADER_PX + src_h + render::COMPARE_FOOTER_PX;
    let (enc_w, enc_h) = match format {
        OutputFormat::Mp4 => (even_dim(raw_w), even_dim(raw_h)),
        OutputFormat::Gif => (raw_w, raw_h),
    };
    let fps = before.manifest.shot.fps;
    let total_frames = before.manifest.frames.len();

    let mut encoder = FfmpegPipe::spawn(&opts.ffmpeg_bin, out_path, format, enc_w, enc_h, fps)?;
    let mut before_cache: Option<(usize, RgbaImage)> = None;
    let mut after_cache: Option<(usize, RgbaImage)> = None;

    for i in 0..total_frames {
        let bf = &before.manifest.frames[i];
        let af = &after.manifest.frames[i];
        let b_img = load_cached_sample(&before, bf.sample_id, &mut before_cache)?;
        let a_img = load_cached_sample(&after, af.sample_id, &mut after_cache)?;

        let composed = render::compose_comparison_frame(
            b_img,
            a_img,
            &before.manifest,
            &after.manifest,
            bf,
            af,
            &before_anchor.selector,
            before_anchor.app_ms,
            i,
            total_frames,
            &render_cfg,
        );
        let final_frame = match format {
            OutputFormat::Mp4 => render::pad_even(&composed),
            OutputFormat::Gif => composed,
        };
        if let Err(err) = encoder.write_frame(&final_frame) {
            encoder.abort();
            return Err(err);
        }
    }

    encoder.finish()?;

    Ok(EncodeReport {
        out_path: out_path.to_path_buf(),
        format,
        width: enc_w,
        height: enc_h,
        fps,
        frame_count: total_frames,
    })
}

/// Validates that two takes have compatible fps, dimensions, interaction anchor,
/// pre/post-anchor frame counts, and per-frame relative app times.
pub fn validate_compare_alignment<'a>(
    before: &'a TakeManifest,
    after: &'a TakeManifest,
    anchor: Option<&str>,
) -> Result<(&'a ActionRecord, &'a ActionRecord), ReelError> {
    if before.shot.fps != after.shot.fps {
        return Err(ReelError::CompareError(format!(
            "incompatible fps: before is {} fps, after is {} fps (refusing to resample)",
            before.shot.fps, after.shot.fps
        )));
    }
    if before.environment.frame_px != after.environment.frame_px {
        return Err(ReelError::CompareError(format!(
            "incompatible frame dimensions: before is {}x{} px, after is {}x{} px (refusing to scale)",
            before.environment.frame_px.width,
            before.environment.frame_px.height,
            after.environment.frame_px.width,
            after.environment.frame_px.height
        )));
    }

    let before_res = resolve_anchor_on_side(&before.actions, anchor);
    let after_res = resolve_anchor_on_side(&after.actions, anchor);

    let (before_act, after_act) = match (before_res, after_res) {
        (Ok(b), Ok(a)) => (b, a),
        (Err(b_err), Err(a_err)) => {
            return Err(ReelError::CompareError(format!(
                "anchor alignment failed on BOTH 'before' and 'after' sides: before: {b_err} (available actions on before: [{}]); after: {a_err} (available actions on after: [{}])",
                format_actions(&before.actions),
                format_actions(&after.actions)
            )));
        }
        (Err(b_err), Ok(a)) => {
            return Err(ReelError::CompareError(format!(
                "anchor alignment failed on 'before' side: {b_err} (available actions on before: [{}]; 'after' matched '{}' at frame #{})",
                format_actions(&before.actions),
                a.selector,
                a.frame_index.unwrap_or(0)
            )));
        }
        (Ok(b), Err(a_err)) => {
            return Err(ReelError::CompareError(format!(
                "anchor alignment failed on 'after' side: {a_err} ('before' matched '{}' at frame #{}; available actions on after: [{}])",
                b.selector,
                b.frame_index.unwrap_or(0),
                format_actions(&after.actions)
            )));
        }
    };

    if anchor.is_none() && before_act.selector != after_act.selector {
        return Err(ReelError::CompareError(format!(
            "default press anchors have different selectors: 'before' pressed '{}', 'after' pressed '{}'",
            before_act.selector, after_act.selector
        )));
    }

    let before_pre = before_act
        .frame_index
        .expect("resolve_anchor_on_side verified post-action frame");
    let after_pre = after_act
        .frame_index
        .expect("resolve_anchor_on_side verified post-action frame");
    if before_pre != after_pre {
        return Err(ReelError::CompareError(format!(
            "mismatched pre-anchor frame count for '{}': before has {} frames before anchor (at {} ms), after has {} frames before anchor (at {} ms); refusing to shift or truncate",
            before_act.selector, before_pre, before_act.reel_ms, after_pre, after_act.reel_ms
        )));
    }

    let before_post = before.frames.len() - before_pre;
    let after_post = after.frames.len() - after_pre;
    if before_post != after_post {
        return Err(ReelError::CompareError(format!(
            "mismatched post-anchor frame count for '{}': before has {} frames from anchor to end (total {}), after has {} frames from anchor to end (total {}); refusing to stretch or truncate",
            before_act.selector,
            before_post,
            before.frames.len(),
            after_post,
            after.frames.len()
        )));
    }

    for i in 0..before.frames.len() {
        let b_rel = before.frames[i].app_ms as i64 - before_act.app_ms as i64;
        let a_rel = after.frames[i].app_ms as i64 - after_act.app_ms as i64;
        if b_rel != a_rel {
            return Err(ReelError::CompareError(format!(
                "relative app-time mismatch at aligned frame #{i} (anchor '{}'): before is {:+} ms, after is {:+} ms; refusing to misalign timelines",
                before_act.selector, b_rel, a_rel
            )));
        }
    }

    Ok((before_act, after_act))
}

fn resolve_anchor_on_side<'a>(
    actions: &'a [ActionRecord],
    anchor: Option<&str>,
) -> Result<&'a ActionRecord, String> {
    let matched = match anchor {
        Some(sel) => {
            let matches: Vec<_> = actions.iter().filter(|a| a.selector == sel).collect();
            match matches.as_slice() {
                [] => return Err(format!("no action matches selector '{sel}'")),
                [act] => *act,
                many => {
                    return Err(format!(
                        "selector '{sel}' is ambiguous ({} matching actions)",
                        many.len()
                    ));
                }
            }
        }
        None => {
            let matches: Vec<_> = actions.iter().filter(|a| a.kind == "press").collect();
            match matches.as_slice() {
                [] => return Err("no 'press' action recorded".to_string()),
                [act] => *act,
                many => {
                    return Err(format!(
                        "{} 'press' actions recorded; pass --anchor <selector> to disambiguate",
                        many.len()
                    ));
                }
            }
        }
    };

    if matched.frame_index.is_none() || matched.post_sample_id.is_none() {
        return Err(format!(
            "action '{}' at {} ms has no post-action output frame",
            matched.selector, matched.reel_ms
        ));
    }

    Ok(matched)
}

fn format_actions(actions: &[ActionRecord]) -> String {
    if actions.is_empty() {
        return "none".to_string();
    }
    actions
        .iter()
        .map(|a| match a.frame_index {
            Some(fi) => format!("{} {} @ {}ms (frame #{fi})", a.kind, a.selector, a.reel_ms),
            None => format!(
                "{} {} @ {}ms (no post-action frame)",
                a.kind, a.selector, a.reel_ms
            ),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn build_compare_subtitles(before: &TakeManifest, after: &TakeManifest) -> (String, String) {
    if before.environment.reduced_motion != after.environment.reduced_motion {
        let fmt_rm = |m: &TakeManifest| {
            let rm = match m.environment.reduced_motion {
                Some(true) => "reducedMotion: true",
                Some(false) => "reducedMotion: false",
                None => "reducedMotion: default",
            };
            format!("{rm}  |  {}", m.environment.nsh_version)
        };
        return (fmt_rm(before), fmt_rm(after));
    }

    let fmt_host = |m: &TakeManifest| {
        let hash_part = m
            .environment
            .nsh_host_sha256
            .as_deref()
            .map(|h| format!(" ({})", &h[..h.len().min(8)]))
            .unwrap_or_default();
        format!(
            "{}  |  {}{}",
            m.environment.nsh_version, m.environment.nsh_host_source, hash_part
        )
    };
    (fmt_host(before), fmt_host(after))
}

fn load_cached_sample<'a>(
    take: &Take,
    sample_id: usize,
    cache: &'a mut Option<(usize, RgbaImage)>,
) -> Result<&'a RgbaImage, ReelError> {
    let needs_load = !matches!(cache, Some((id, _)) if *id == sample_id);
    if needs_load {
        let path = take.sample_path(sample_id)?;
        let img = image::open(&path)
            .map_err(|err| {
                ReelError::InvalidTake(format!(
                    "failed to decode sample PNG '{}': {err}",
                    path.display()
                ))
            })?
            .to_rgba8();
        *cache = Some((sample_id, img));
    }
    Ok(&cache.as_ref().expect("cache populated").1)
}

fn even_dim(v: u32) -> u32 {
    if v % 2 == 1 { v + 1 } else { v }
}

/// Manages a single streaming FFmpeg child process with sibling temp output
/// and atomic rename on clean exit.
struct FfmpegPipe {
    child: std::process::Child,
    job: Option<win32::ChildJob>,
    stdin: Option<std::process::ChildStdin>,
    stderr_handle: Option<std::thread::JoinHandle<String>>,
    tmp_path: std::path::PathBuf,
    out_path: std::path::PathBuf,
    ffmpeg_bin: String,
    finished: bool,
}

impl FfmpegPipe {
    fn spawn(
        ffmpeg_bin: &str,
        out_path: &Path,
        format: OutputFormat,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self, ReelError> {
        // GIF delays are in centiseconds. Shorter frames would silently slow playback.
        if format == OutputFormat::Gif && fps > 100 {
            return Err(ReelError::InvalidInput(format!(
                "GIF supports at most 100 fps; use MP4 to preserve {fps} fps"
            )));
        }
        win32::install_ctrl_handler();
        if win32::is_interrupted() {
            return Err(ReelError::EncoderFault {
                message: format!("encoding interrupted by {}", win32::interrupt_signal_name()),
                preserved_take: None,
            });
        }
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let tmp_path = render::sibling_temp_path(out_path, format.ext());
        win32::remove_file_resilient(&tmp_path);

        let mut cmd = Command::new(ffmpeg_bin);
        cmd.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &format!("{width}x{height}"),
            "-r",
            &fps.to_string(),
            "-i",
            "pipe:0",
        ]);

        match format {
            OutputFormat::Mp4 => {
                cmd.args([
                    "-an",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                    "-crf",
                    "18",
                    "-preset",
                    "medium",
                    "-movflags",
                    "+faststart",
                ]);
            }
            OutputFormat::Gif => {
                cmd.args([
                    "-an",
                    "-vf",
                    "split[s0][s1];[s0]palettegen=stats_mode=full[p];[s1][p]paletteuse=dither=sierra2_4a",
                ]);
            }
        }
        cmd.arg(&tmp_path);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|err| ReelError::EncoderFault {
            message: format!(
                "failed to launch FFmpeg executable '{ffmpeg_bin}': {err}. Ensure ffmpeg is installed and on PATH (or pass --ffmpeg <path>)."
            ),
            preserved_take: None,
        })?;

        let job = win32::ChildJob::attach(&child);
        let stdin = child.stdin.take();
        let mut stderr = child.stderr.take();
        let stderr_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut s) = stderr {
                let _ = s.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        });

        Ok(Self {
            child,
            job,
            stdin,
            stderr_handle: Some(stderr_handle),
            tmp_path,
            out_path: out_path.to_path_buf(),
            ffmpeg_bin: ffmpeg_bin.to_string(),
            finished: false,
        })
    }

    fn write_frame(&mut self, img: &RgbaImage) -> Result<(), ReelError> {
        if win32::is_interrupted() {
            return Err(ReelError::EncoderFault {
                message: format!("encoding interrupted by {}", win32::interrupt_signal_name()),
                preserved_take: None,
            });
        }
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(ReelError::EncoderFault {
                message: "FFmpeg stdin pipe already closed".to_string(),
                preserved_take: None,
            });
        };
        if let Err(err) = stdin.write_all(img.as_raw()) {
            let stderr_msg = self.collect_failure_stderr();
            let detail = if stderr_msg.is_empty() {
                err.to_string()
            } else {
                format!("{err}; ffmpeg stderr: {stderr_msg}")
            };
            return Err(ReelError::EncoderFault {
                message: format!("failed writing frame to '{}': {detail}", self.ffmpeg_bin),
                preserved_take: None,
            });
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), ReelError> {
        // Drop stdin first to signal EOF to FFmpeg.
        drop(self.stdin.take());
        let status = self.child.wait().map_err(|err| ReelError::EncoderFault {
            message: format!("failed waiting for '{}': {err}", self.ffmpeg_bin),
            preserved_take: None,
        })?;
        let stderr_text = self
            .stderr_handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        if win32::is_interrupted() {
            win32::remove_file_resilient(&self.tmp_path);
            return Err(ReelError::EncoderFault {
                message: format!("encoding interrupted by {}", win32::interrupt_signal_name()),
                preserved_take: None,
            });
        }

        if !status.success() {
            win32::remove_file_resilient(&self.tmp_path);
            let msg = stderr_text.trim();
            return Err(ReelError::EncoderFault {
                message: if msg.is_empty() {
                    format!(
                        "'{}' exited with status {status} while encoding '{}'",
                        self.ffmpeg_bin,
                        self.out_path.display()
                    )
                } else {
                    format!(
                        "'{}' exited with status {status} while encoding '{}': {msg}",
                        self.ffmpeg_bin,
                        self.out_path.display()
                    )
                },
                preserved_take: None,
            });
        }

        if let Err(err) = std::fs::rename(&self.tmp_path, &self.out_path) {
            win32::remove_file_resilient(&self.tmp_path);
            return Err(ReelError::EncoderFault {
                message: format!(
                    "FFmpeg succeeded, but moving '{}' to '{}' failed: {err}",
                    self.tmp_path.display(),
                    self.out_path.display()
                ),
                preserved_take: None,
            });
        }
        self.finished = true;
        Ok(())
    }

    fn abort(mut self) {
        drop(self.stdin.take());
        if let Some(ref j) = self.job {
            j.terminate();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(h) = self.stderr_handle.take() {
            let _ = h.join();
        }
        win32::remove_file_resilient(&self.tmp_path);
        self.finished = true;
    }

    fn collect_failure_stderr(&mut self) -> String {
        drop(self.stdin.take());
        let _ = self.child.wait();
        self.stderr_handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
            .trim()
            .to_string()
    }
}

impl Drop for FfmpegPipe {
    fn drop(&mut self) {
        if !self.finished {
            drop(self.stdin.take());
            if let Some(ref j) = self.job {
                j.terminate();
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
            if let Some(h) = self.stderr_handle.take() {
                let _ = h.join();
            }
            win32::remove_file_resilient(&self.tmp_path);
        }
    }
}
