//! Comprehensive offline unit and integration tests for `nsh-reel` (M1–M4).

use std::path::{Path, PathBuf};
use std::process::Command;

use image::{Rgba, RgbaImage};
use serde_json::json;
use tempfile::TempDir;

use nsh_reel::ffmpeg::{
    CompareOptions, ExportOptions, compare_takes, export_take, render_export_frame,
};
use nsh_reel::model::{
    DistinctCheckpoint, LogicalBounds, MotionExpectations, PixelRect, PointF64, RectF64, ReelError,
    RegionInset, ReviewStatus, SampleKind, SegmentKind, SizeF64, WireEvent, WireEventPayload,
    WireSegmentPoint, extract_wire_events,
};
use nsh_reel::recorder::{
    StagingDirGuard, classify_actual_host_source, detect_cargo_checkout_root,
    publish_take_and_video_from_events, relative_import_path,
};
use nsh_reel::render;
use nsh_reel::review::{Take, sha256_file};
use nsh_reel::timeline::{
    self, EnvironmentSeed, build_manifest_from_events, encoded_duration_ms, frames_in_interval,
    grid_frame_offset_ms, total_frame_count,
};

#[path = "offline/evidence.rs"]
mod evidence;
#[path = "offline/input_validation.rs"]
mod input_validation;

// ---------------------------------------------------------------------------
// Synthetic shot builder helpers
// ---------------------------------------------------------------------------

struct SyntheticShotBuilder {
    seq: u64,
    events: Vec<WireEvent>,
    fps: u32,
    raw_app_ms: u64,
    warmup_ms: u64,
    reel_ms: u64,
    next_sample_id: usize,
    next_action_id: usize,
    last_action: Option<(usize, u64)>,
    sample_images: Vec<(String, RgbaImage)>,
}

impl SyntheticShotBuilder {
    fn new(
        name: &str,
        fps: u32,
        width_pt: f64,
        height_pt: f64,
        frame_w: u32,
        _frame_h: u32,
        reduced_motion: Option<bool>,
    ) -> Self {
        let mut b = Self {
            seq: 0,
            events: Vec::new(),
            fps,
            raw_app_ms: 0,
            warmup_ms: 0,
            reel_ms: 0,
            next_sample_id: 0,
            next_action_id: 0,
            last_action: None,
            sample_images: Vec::new(),
        };
        b.push(WireEventPayload::RunStart {
            shot_name: name.to_string(),
            entry: "./App.tsx".to_string(),
            fps,
            requested_viewport: SizeF64 {
                width: width_pt,
                height: height_pt,
            },
            reduced_motion,
            color_scheme: Some("light".to_string()),
            font_scale: Some(1.0),
            ui_scale: Some(1.0),
            locale: Some("en-US".to_string()),
        });
        b.push(WireEventPayload::Viewport {
            logical_width: width_pt,
            logical_height: height_pt,
            scale_factor: Some(f64::from(frame_w) / width_pt),
        });
        b
    }

    fn push(&mut self, payload: WireEventPayload) {
        let seq = self.seq;
        self.seq += 1;
        self.events.push(WireEvent { seq, payload });
    }

    fn app_ms(&self) -> u64 {
        self.raw_app_ms.saturating_sub(self.warmup_ms)
    }

    fn advance(&mut self, duration_ms: u64) {
        let is_warmup = self.reel_ms == 0 && self.next_action_id == 0 && self.next_sample_id == 0;
        let start = self.raw_app_ms;
        self.raw_app_ms += duration_ms;
        if is_warmup {
            self.warmup_ms += duration_ms;
        }
        let end = self.raw_app_ms;
        let reel_ms = self.reel_ms;
        self.push(WireEventPayload::Advance {
            duration_ms,
            raw_app_start_ms: start,
            raw_app_end_ms: end,
            reel_ms,
            is_warmup,
        });
    }

    fn watch(
        &mut self,
        name: &str,
        selector: &str,
        bounds: RectF64,
        inset: Option<RegionInset>,
        expectations: Option<MotionExpectations>,
    ) {
        let raw_app_ms = self.raw_app_ms;
        let app_ms = self.app_ms();
        let reel_ms = self.reel_ms;
        self.push(WireEventPayload::Watch {
            name: name.to_string(),
            selector: selector.to_string(),
            raw_app_ms,
            app_ms,
            reel_ms,
            logical_bounds: LogicalBounds {
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
                hidden: false,
                clipped: false,
            },
            inset,
            expectations,
        });
    }

    fn press(&mut self, selector: &str, bounds: RectF64) {
        let action_id = self.next_action_id;
        self.next_action_id += 1;
        let raw_app_ms = self.raw_app_ms;
        let app_ms = self.app_ms();
        let reel_ms = self.reel_ms;
        self.last_action = Some((action_id, app_ms));
        self.push(WireEventPayload::Action {
            action_id,
            kind: "press".to_string(),
            selector: selector.to_string(),
            raw_app_ms,
            app_ms,
            reel_ms,
            logical_bounds: bounds,
            click_logical: PointF64 {
                x: bounds.x + bounds.width * 0.5,
                y: bounds.y + bounds.height * 0.5,
            },
        });
    }

    fn mark(&mut self, name: &str) {
        let raw_app_ms = self.raw_app_ms;
        let app_ms = self.app_ms();
        let reel_ms = self.reel_ms;
        self.push(WireEventPayload::Mark {
            name: name.to_string(),
            raw_app_ms,
            app_ms,
            reel_ms,
        });
    }

    fn emit_sample(&mut self, kind: SampleKind, img: RgbaImage) -> usize {
        let sample_id = self.next_sample_id;
        self.next_sample_id += 1;
        let rel_path = format!("frames/sample-{sample_id:04}.png");
        let raw_app_ms = self.raw_app_ms;
        let app_ms = self.app_ms();
        let reel_ms = self.reel_ms;
        let (anchor_action_id, since_anchor_ms) = match self.last_action {
            Some((id, act_app_ms)) => (Some(id), Some(app_ms as i64 - act_app_ms as i64)),
            None => (None, None),
        };
        self.sample_images.push((rel_path.clone(), img));
        self.push(WireEventPayload::Sample {
            sample_id,
            rel_path,
            kind,
            raw_app_ms,
            app_ms,
            reel_ms,
            anchor_action_id,
            since_anchor_ms,
        });
        sample_id
    }

    fn hold_with<F>(&mut self, duration_ms: u64, mut make_img: F)
    where
        F: FnMut(u64, Option<i64>) -> RgbaImage,
    {
        let r_start = self.reel_ms;
        let r_end = r_start + duration_ms;
        let grid_frames = frames_in_interval(r_start, r_end, self.fps);
        let since = self
            .last_action
            .map(|(_, act_app)| self.app_ms() as i64 - act_app as i64);
        let img = make_img(self.app_ms(), since);
        let sample_id = self.emit_sample(SampleKind::Hold, img);
        self.reel_ms = r_end;
        let raw_app_ms = self.raw_app_ms;
        let app_ms = self.app_ms();
        self.push(WireEventPayload::Segment {
            kind: SegmentKind::Hold,
            duration_ms,
            extra_samples_ms: Vec::new(),
            reel_start_ms: r_start,
            reel_end_ms: r_end,
            raw_app_start_ms: raw_app_ms,
            raw_app_end_ms: raw_app_ms,
            app_start_ms: app_ms,
            app_end_ms: app_ms,
            points: vec![WireSegmentPoint {
                offset_ms: 0,
                sample_id,
                kind: SampleKind::Hold,
                frame_indices: grid_frames,
            }],
        });
    }

    fn capture_with<F>(&mut self, duration_ms: u64, extra_samples: &[u64], mut make_img: F)
    where
        F: FnMut(u64, Option<i64>) -> RgbaImage,
    {
        let r_start = self.reel_ms;
        let r_end = r_start + duration_ms;
        let raw_start = self.raw_app_ms;
        let app_start = self.app_ms();
        let grid_frames = frames_in_interval(r_start, r_end, self.fps);

        // Merge grid points and extra samples chronologically.
        let mut schedule: Vec<(u64, SampleKind, Option<usize>)> = grid_frames
            .iter()
            .map(|&fi| {
                (
                    grid_frame_offset_ms(fi, r_start, self.fps),
                    SampleKind::Grid,
                    Some(fi),
                )
            })
            .collect();
        for &extra in extra_samples {
            if !schedule
                .iter()
                .any(|(off, kind, _)| *off == extra && *kind == SampleKind::Grid)
            {
                schedule.push((extra, SampleKind::Extra, None));
            }
        }
        schedule.sort_by_key(|(off, kind, _)| (*off, matches!(kind, SampleKind::Extra)));

        let mut points = Vec::new();
        for (offset_ms, kind, frame_opt) in schedule {
            self.raw_app_ms = raw_start + offset_ms;
            self.reel_ms = r_start + offset_ms;
            let since = self
                .last_action
                .map(|(_, act_app)| self.app_ms() as i64 - act_app as i64);
            let img = make_img(self.app_ms(), since);
            let sample_id = self.emit_sample(kind, img);
            points.push(WireSegmentPoint {
                offset_ms,
                sample_id,
                kind,
                frame_indices: frame_opt.into_iter().collect(),
            });
        }

        self.raw_app_ms = raw_start + duration_ms;
        self.reel_ms = r_end;
        let raw_end = self.raw_app_ms;
        let app_end = self.app_ms();
        self.push(WireEventPayload::Segment {
            kind: SegmentKind::Capture,
            duration_ms,
            extra_samples_ms: extra_samples.to_vec(),
            reel_start_ms: r_start,
            reel_end_ms: r_end,
            raw_app_start_ms: raw_start,
            raw_app_end_ms: raw_end,
            app_start_ms: app_start,
            app_end_ms: app_end,
            points,
        });
    }

    fn finish(mut self) -> (Vec<WireEvent>, Vec<(String, RgbaImage)>) {
        let total_samples = self.next_sample_id;
        let reel_duration_ms = self.reel_ms;
        let raw_app_duration_ms = self.raw_app_ms;
        let warmup_ms = self.warmup_ms;
        let app_duration_ms = self.app_ms();
        self.push(WireEventPayload::RunComplete {
            total_samples,
            reel_duration_ms,
            raw_app_duration_ms,
            warmup_ms,
            app_duration_ms,
        });
        (self.events, self.sample_images)
    }

    fn publish_no_video(self, out_dir: &Path) -> Take {
        self.publish_with(out_dir, "ffmpeg", true, test_env_seed("synthetic-v1"))
            .expect("publish_no_video succeeds")
    }

    fn publish_with(
        self,
        out_dir: &Path,
        ffmpeg_bin: &str,
        no_video: bool,
        env_seed: EnvironmentSeed,
    ) -> Result<Take, ReelError> {
        let (events, images) = self.finish();
        let staging_dir = out_dir.with_file_name(format!(
            ".{}.staging",
            out_dir.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(staging_dir.join("frames")).unwrap();
        for (rel, img) in &images {
            img.save(staging_dir.join(rel)).unwrap();
        }
        let mut guard = StagingDirGuard::new(staging_dir.clone());
        let (take, _sheet, _vid) = publish_take_and_video_from_events(
            &staging_dir,
            out_dir,
            &mut guard,
            &events,
            "examples/test.reel.ts".to_string(),
            env_seed,
            ffmpeg_bin,
            no_video,
        )?;
        Ok(take)
    }
}

fn test_env_seed(tag: &str) -> EnvironmentSeed {
    EnvironmentSeed {
        target: "windows".to_string(),
        nsh_cli_path: format!("D:/fake/{tag}/nsh.exe"),
        nsh_version: format!("nsh 0.11.1 ({tag})"),
        nsh_host_path: Some(format!("D:/fake/{tag}/nsh-windows-host.exe")),
        nsh_host_sha256: Some(format!("{tag:0<64}")),
        nsh_host_source: format!("cargo-checkout:{tag}"),
        nsh_runtime_env: None,
    }
}

/// Generates a crisp synthetic RGBA image with a background and a colored watched-region box.
fn paint_scene(w: u32, h: u32, bg: [u8; 4], box_rect: PixelRect, box_color: [u8; 4]) -> RgbaImage {
    let mut img = RgbaImage::from_pixel(w, h, Rgba(bg));
    for y in box_rect.y..(box_rect.y + box_rect.height).min(h) {
        for x in box_rect.x..(box_rect.x + box_rect.width).min(w) {
            img.put_pixel(x, y, Rgba(box_color));
        }
    }
    img
}

/// Runs `ffprobe` to inspect stream width, height, codec, r_frame_rate, nb_frames, and audio count.
fn ffprobe_summary(path: &Path) -> serde_json::Value {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_frames",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .expect("ffprobe must be installed for integration tests");
    assert!(
        out.status.success(),
        "ffprobe failed for {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid ffprobe JSON")
}

// ---------------------------------------------------------------------------
// 1. Timeline & Schedule Tests (M1)
// ---------------------------------------------------------------------------

#[test]
fn evening_light_53_frame_schedule() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("evening-light");

    // 390x418 pt at 125% DPI -> 488x523 px
    let mut b = SyntheticShotBuilder::new("Evening light", 20, 390.0, 418.0, 488, 523, Some(false));
    let landscape_pt = RectF64 {
        x: 20.0,
        y: 60.0,
        width: 350.0,
        height: 220.0,
    };
    let toggle_pt = RectF64 {
        x: 120.0,
        y: 340.0,
        width: 150.0,
        height: 40.0,
    };
    let box_px = PixelRect {
        x: 25,
        y: 75,
        width: 438,
        height: 275,
    };

    let render_dusk = |_app_ms: u64, since: Option<i64>| -> RgbaImage {
        let progress = match since {
            None => 0.0,
            Some(ms) => (ms.max(0) as f64 / 1600.0).min(1.0),
        };
        let r = (220.0 - 150.0 * progress).round() as u8;
        let g = (230.0 - 160.0 * progress).round() as u8;
        let bl = (245.0 - 135.0 * progress).round() as u8;
        paint_scene(488, 523, [255, 255, 255, 255], box_px, [r, g, bl, 255])
    };

    b.advance(100);
    b.watch(
        "landscape",
        "id:landscape",
        landscape_pt,
        None,
        Some(MotionExpectations {
            checkpoints: vec![DistinctCheckpoint {
                at: "midpoint".to_string(),
                distinct_from: vec!["before:id:toggle".to_string(), "end".to_string()],
                min_mean_delta: Some(6.0),
                min_changed_ratio: Some(0.02),
            }],
            ..Default::default()
        }),
    );
    b.hold_with(500, render_dusk);
    b.press("id:toggle", toggle_pt);
    b.capture_with(800, &[16], render_dusk);
    b.mark("midpoint");
    b.capture_with(850, &[], render_dusk);
    b.hold_with(500, render_dusk);

    let take = b.publish_no_video(&out_dir);
    let m = &take.manifest;

    assert!(m.complete);
    assert_eq!(m.shot.fps, 20);
    assert_eq!(m.shot.warmup_ms, 100);
    assert_eq!(m.shot.scripted_duration_ms, 2650);
    assert_eq!(m.shot.encoded_duration_ms, 2650.0);
    assert_eq!(m.shot.frame_count, 53);
    assert_eq!(m.frames.len(), 53);
    assert!(m.frames.get(53).is_none());

    // Frames 0..=9: baseline hold 500 ms (0..=450 ms)
    assert!(!m.frames[0].reused_sample);
    assert_eq!(m.frames[0].start_ms, 0.0);
    assert_eq!(m.frames[0].since_last_action_ms, None);
    for (i, frame) in m.frames.iter().enumerate().take(10).skip(1) {
        assert!(frame.reused_sample, "frame {i} should reuse hold sample 0");
        assert_eq!(frame.sample_id, 0);
        assert_eq!(frame.start_ms, (i * 50) as f64);
        assert_eq!(frame.since_last_action_ms, None);
    }

    // Action anchor at frame 10 (500 ms)
    assert_eq!(m.actions.len(), 1);
    let act = &m.actions[0];
    assert_eq!(act.selector, "id:toggle");
    assert_eq!(act.frame_index, Some(10));
    assert_eq!(act.pre_sample_id, Some(0));
    assert_eq!(act.post_sample_id, Some(1));
    // 125% DPI check: click center = (195, 360) pt * (488/390, 523/418) = (244, 450) px
    assert_eq!(act.click_pixel.x, 244);
    assert_eq!(act.click_pixel.y, 450);

    // Frame 10: +0 ms post-click
    assert_eq!(m.frames[10].start_ms, 500.0);
    assert_eq!(m.frames[10].sample_id, 1);
    assert!(!m.frames[10].reused_sample);
    assert_eq!(m.frames[10].since_last_action_ms, Some(0));

    // Sample 2: +16 ms extra sample, traceable but NOT mapped to any output frame!
    assert_eq!(m.samples[2].kind, SampleKind::Extra);
    assert_eq!(m.samples[2].since_anchor_ms, Some(16));
    assert!(!m.frames.iter().any(|f| f.sample_id == 2));

    // Frame 11 (+50 ms), 18 (+400 ms), 26 (+800 ms midpoint), 34 (+1200 ms), 42 (+1600 ms)
    assert_eq!(m.frames[11].start_ms, 550.0);
    assert_eq!(m.frames[11].since_last_action_ms, Some(50));
    assert_eq!(m.frames[11].sample_id, 3);
    assert_eq!(m.frames[18].start_ms, 900.0);
    assert_eq!(m.frames[18].since_last_action_ms, Some(400));
    assert_eq!(m.frames[26].start_ms, 1300.0);
    assert_eq!(m.frames[26].since_last_action_ms, Some(800));
    assert_eq!(m.markers[0].name, "midpoint");
    assert_eq!(m.markers[0].sample_id, Some(18));
    assert_eq!(m.markers[0].frame_index, Some(26));
    assert_eq!(m.frames[34].start_ms, 1700.0);
    assert_eq!(m.frames[34].since_last_action_ms, Some(1200));
    assert_eq!(m.frames[42].start_ms, 2100.0);
    assert_eq!(m.frames[42].since_last_action_ms, Some(1600));

    // Frame 43 fresh capture at +1650 ms, frames 44..=52 reused
    assert_eq!(m.frames[43].start_ms, 2150.0);
    assert_eq!(m.frames[43].since_last_action_ms, Some(1650));
    assert!(!m.frames[43].reused_sample);
    let tail_sample_id = m.frames[43].sample_id;
    assert_eq!(m.samples[tail_sample_id].kind, SampleKind::Hold);
    for (i, frame) in m.frames.iter().enumerate().take(53).skip(44) {
        assert!(frame.reused_sample, "frame {i} must be reused");
        assert_eq!(frame.sample_id, tail_sample_id);
        assert_eq!(frame.since_last_action_ms, Some(1650));
    }

    assert_eq!(m.review.status, ReviewStatus::Passed);
}

#[test]
fn fade_300ms_12_frame_schedule() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("fade-300ms");

    // 360x240 pt -> 450x300 px (exact 1.25x DPI)
    let mut b = SyntheticShotBuilder::new("Fade in", 20, 360.0, 240.0, 450, 300, Some(false));
    let bar_pt = RectF64 {
        x: 20.0,
        y: 80.0,
        width: 120.0,
        height: 24.0,
    };
    let start_btn = RectF64 {
        x: 20.0,
        y: 20.0,
        width: 80.0,
        height: 32.0,
    };
    let bar_px = PixelRect {
        x: 25,
        y: 100,
        width: 150,
        height: 30,
    };

    let render_fade = |_app_ms: u64, since: Option<i64>| -> RgbaImage {
        let t = match since {
            None => 0.0,
            Some(ms) => (ms.max(0) as f64 / 300.0).min(1.0),
        };
        let r = (255.0 + (45.0 - 255.0) * t).round() as u8;
        let g = (255.0 + (127.0 - 255.0) * t).round() as u8;
        let bl = (255.0 + (249.0 - 255.0) * t).round() as u8;
        paint_scene(450, 300, [255, 255, 255, 255], bar_px, [r, g, bl, 255])
    };

    b.watch(
        "blue-bar",
        "id:bar",
        bar_pt,
        Some(RegionInset {
            top: 4.0,
            right: 4.0,
            bottom: 4.0,
            left: 4.0,
        }),
        Some(MotionExpectations {
            must_change: Some(true),
            min_changes: Some(3),
            ..Default::default()
        }),
    );
    b.hold_with(100, render_fade);
    b.press("id:start", start_btn);
    b.capture_with(300, &[], render_fade);
    b.hold_with(200, render_fade);

    let take = b.publish_no_video(&out_dir);
    let m = &take.manifest;
    assert_eq!(m.shot.frame_count, 12);
    assert_eq!(m.shot.scripted_duration_ms, 600);
    assert_eq!(m.shot.encoded_duration_ms, 600.0);
    assert_eq!(m.frames[2].since_last_action_ms, Some(0));
    assert_eq!(m.frames[5].since_last_action_ms, Some(150));
    assert_eq!(m.frames[8].since_last_action_ms, Some(300));
    assert!(!m.frames[8].reused_sample);
    assert!(m.frames[9].reused_sample);
    assert!(m.frames[10].reused_sample);
    assert!(m.frames[11].reused_sample);

    // 4pt inset at 1.25x = 5px inset -> x=30, y=105, w=140, h=20
    assert_eq!(
        m.regions[0].pixel_bounds,
        PixelRect {
            x: 30,
            y: 105,
            width: 140,
            height: 20
        }
    );
    assert_eq!(m.review.status, ReviewStatus::Passed);
}

#[test]
fn non_integer_frame_concatenation_zero_drift() {
    // 20 fps (50 ms/frame): capture(30) + capture(30) + capture(30) = 90 ms -> ceil(90*20/1000) = 2 frames!
    assert_eq!(frames_in_interval(0, 30, 20), vec![0]);
    assert_eq!(frames_in_interval(30, 60, 20), vec![1]);
    assert_eq!(frames_in_interval(60, 90, 20), Vec::<usize>::new());
    assert_eq!(total_frame_count(90, 20), 2);
    assert_eq!(encoded_duration_ms(2, 20), 100.0);

    // Build full manifest for capture(30) + capture(30) + capture(30) at 20 fps
    let tmp = TempDir::new().unwrap();
    let out_20 = tmp.path().join("concat-20fps");
    let mut b20 = SyntheticShotBuilder::new("Concat 20fps", 20, 100.0, 100.0, 100, 100, None);
    let solid = |v: u8| RgbaImage::from_pixel(100, 100, Rgba([v, v, v, 255]));
    b20.capture_with(30, &[], |_, _| solid(10));
    b20.capture_with(30, &[], |_, _| solid(20));
    b20.capture_with(30, &[], |_, _| solid(30));
    let take20 = b20.publish_no_video(&out_20);
    assert_eq!(take20.manifest.shot.scripted_duration_ms, 90);
    assert_eq!(take20.manifest.shot.encoded_duration_ms, 100.0);
    assert_eq!(take20.manifest.shot.frame_count, 2);
    assert_eq!(take20.manifest.frames[0].start_num_ms, 0);
    assert_eq!(take20.manifest.frames[1].start_num_ms, 1000);

    // 30 fps rational check: capture(30) + capture(30) + capture(30) = 90 ms -> 3 frames (0, 33.33, 66.67 ms)
    assert_eq!(frames_in_interval(0, 30, 30), vec![0]);
    assert_eq!(frames_in_interval(30, 60, 30), vec![1]);
    assert_eq!(frames_in_interval(60, 90, 30), vec![2]);
    assert_eq!(total_frame_count(90, 30), 3);
    assert_eq!(grid_frame_offset_ms(1, 30, 30), 3); // floor(1000/30) - 30 = 33 - 30 = 3
    assert_eq!(grid_frame_offset_ms(2, 60, 30), 6); // floor(2000/30) - 60 = 66 - 60 = 6 (never crosses [60, 67))

    let out_30 = tmp.path().join("concat-30fps");
    let mut b30 = SyntheticShotBuilder::new("Concat 30fps", 30, 100.0, 100.0, 100, 100, None);
    b30.capture_with(30, &[], |_, _| solid(10));
    b30.capture_with(30, &[], |_, _| solid(20));
    b30.capture_with(30, &[], |_, _| solid(30));
    let take30 = b30.publish_no_video(&out_30);
    assert_eq!(take30.manifest.shot.scripted_duration_ms, 90);
    assert_eq!(take30.manifest.shot.encoded_duration_ms, 100.0);
    assert_eq!(take30.manifest.shot.frame_count, 3);
    assert_eq!(take30.manifest.frames[1].start_num_ms, 1000);
    assert_eq!(take30.manifest.frames[2].start_num_ms, 2000);
}

// ---------------------------------------------------------------------------
// 2. Wire Protocol Extraction & Error Classification Tests
// ---------------------------------------------------------------------------

#[test]
fn stderr_wire_extraction_noisy_utf8_and_validation() {
    let run_id = "run42";
    let ev0 = json!({
        "seq": 0,
        "type": "run_start",
        "shotName": "中文镜头",
        "entry": "./App.tsx",
        "fps": 20,
        "requestedViewport": { "width": 360, "height": 240 }
    });
    let ev1 = json!({
        "seq": 1,
        "type": "mark",
        "name": "中文标记",
        "rawAppMs": 100,
        "appMs": 0,
        "reelMs": 500
    });
    let noisy_stderr = format!(
        "app noise 中文日志输出\n\
         [console] __NSH_REEL_EVT_other_run__{{\"seq\":99,\"type\":\"mark\",\"name\":\"ignore\",\"rawAppMs\":0,\"appMs\":0,\"reelMs\":0}}__END_NSH_REEL_EVT__\n\
         \x1b[32m[host]\x1b[0m __NSH_REEL_EVT_{run_id}__{ev0}__END_NSH_REEL_EVT__ trailing noise\n\
         more app output with {{braces}} and 日本語\n\
         __NSH_REEL_EVT_{run_id}__{ev1}__END_NSH_REEL_EVT__\n"
    );

    let parsed = extract_wire_events(&noisy_stderr, run_id).expect("extracts cleanly");
    assert_eq!(parsed.len(), 2);
    match &parsed[0].payload {
        WireEventPayload::RunStart { shot_name, .. } => assert_eq!(shot_name, "中文镜头"),
        other => panic!("unexpected event 0: {other:?}"),
    }
    match &parsed[1].payload {
        WireEventPayload::Mark { name, .. } => assert_eq!(name, "中文标记"),
        other => panic!("unexpected event 1: {other:?}"),
    }

    // Out-of-order sequence must fail
    let bad_seq = format!(
        "__NSH_REEL_EVT_{run_id}__{{\"seq\":1,\"type\":\"mark\",\"name\":\"x\",\"rawAppMs\":0,\"appMs\":0,\"reelMs\":0}}__END_NSH_REEL_EVT__"
    );
    let err = extract_wire_events(&bad_seq, run_id).unwrap_err();
    assert_eq!(err.category(), "recording_fault");

    // Unterminated frame must fail
    let truncated = format!("__NSH_REEL_EVT_{run_id}__{{\"seq\":0");
    let err = extract_wire_events(&truncated, run_id).unwrap_err();
    assert_eq!(err.category(), "recording_fault");

    // Missing run_complete rejected by timeline builder
    let err = build_manifest_from_events(
        &parsed,
        "test.reel.ts".to_string(),
        test_env_seed("v1"),
        nsh_reel::model::SizeU32 {
            width: 360,
            height: 240,
        },
    )
    .unwrap_err();
    assert_eq!(err.category(), "recording_fault");

    // Assertion error vs selector recording fault are distinct variants
    let assertion_ev = vec![WireEvent {
        seq: 0,
        payload: WireEventPayload::Error {
            category: "assertion".to_string(),
            code: Some("toContain".to_string()),
            operation: Some("expect".to_string()),
            selector: None,
            raw_app_ms: Some(100),
            app_ms: Some(0),
            reel_ms: Some(200),
            message: "expected texts to contain error".to_string(),
        },
    }];
    let err = build_manifest_from_events(
        &assertion_ev,
        "test.reel.ts".to_string(),
        test_env_seed("v1"),
        nsh_reel::model::SizeU32 {
            width: 360,
            height: 240,
        },
    )
    .unwrap_err();
    assert!(matches!(err, ReelError::AssertionFailure(_)));
    assert_eq!(err.category(), "assertion_failure");

    let selector_ev = vec![WireEvent {
        seq: 0,
        payload: WireEventPayload::Error {
            category: "selector".to_string(),
            code: Some("ERR_NSH_REEL_TARGET_MISSING".to_string()),
            operation: Some("press".to_string()),
            selector: Some("id:missing".to_string()),
            raw_app_ms: Some(100),
            app_ms: Some(0),
            reel_ms: Some(200),
            message: "selector id:missing not found".to_string(),
        },
    }];
    let err = build_manifest_from_events(
        &selector_ev,
        "test.reel.ts".to_string(),
        test_env_seed("v1"),
        nsh_reel::model::SizeU32 {
            width: 360,
            height: 240,
        },
    )
    .unwrap_err();
    assert!(matches!(err, ReelError::RecordingFault(_)));
    assert_eq!(err.category(), "recording_fault");
}

// ---------------------------------------------------------------------------
// 3. Review Engine Tests (M2)
// ---------------------------------------------------------------------------

#[test]
fn review_not_checked_and_utf8_contact_sheet_and_directory_move() {
    let tmp = TempDir::new().unwrap();
    let orig_dir = tmp.path().join("orig-take");
    let box_px = PixelRect {
        x: 20,
        y: 20,
        width: 80,
        height: 40,
    };
    let mut b = SyntheticShotBuilder::new("仅观察镜头", 20, 160.0, 120.0, 160, 120, None);
    b.watch(
        "box",
        "id:box",
        RectF64 {
            x: 20.0,
            y: 20.0,
            width: 80.0,
            height: 40.0,
        },
        None,
        None, // No motion requirements -> NotChecked!
    );
    b.hold_with(100, |_, _| {
        paint_scene(160, 120, [255, 255, 255, 255], box_px, [20, 80, 200, 255])
    });
    b.mark("中文标记");
    b.capture_with(150, &[], |app_ms, _| {
        let v = 20u8.saturating_add((app_ms / 2) as u8);
        paint_scene(160, 120, [255, 255, 255, 255], box_px, [v, 80, 200, 255])
    });

    let take = b.publish_no_video(&orig_dir);
    assert_eq!(take.manifest.review.status, ReviewStatus::NotChecked);
    assert!(orig_dir.join("review.png").is_file());

    // Move entire directory to a brand-new location and reopen offline
    let moved_dir = tmp.path().join("nested").join("moved-take-目录");
    std::fs::create_dir_all(moved_dir.parent().unwrap()).unwrap();
    std::fs::rename(&orig_dir, &moved_dir).unwrap();

    let reopened = Take::load(&moved_dir).expect("reopen after move succeeds");
    assert_eq!(reopened.manifest.review.status, ReviewStatus::NotChecked);
    assert_eq!(reopened.manifest.markers[0].name, "中文标记");

    let custom_sheet = tmp.path().join("custom-review.png");
    reopened
        .render_review_sheet(&custom_sheet)
        .expect("re-render contact sheet offline");
    assert!(custom_sheet.is_file());
    // Refuses to overwrite existing sheet
    assert!(matches!(
        reopened.render_review_sheet(&custom_sheet),
        Err(ReelError::OutputExists { .. })
    ));
}

#[test]
fn r4_stall_distinguishes_empty_watch_windows_from_zero_stall() {
    let tmp = TempDir::new().unwrap();
    let bounds = RectF64 {
        x: 0.0,
        y: 0.0,
        width: 80.0,
        height: 60.0,
    };
    let paint =
        |ms: u64, _: Option<i64>| RgbaImage::from_pixel(80, 60, Rgba([ms as u8, 0, 0, 255]));

    for (name, start_ms, duration_ms, status) in [
        ("at-end", 100, 0, ReviewStatus::NeedsReview),
        ("between-frames", 10, 20, ReviewStatus::NeedsReview),
        ("continuous", 10, 150, ReviewStatus::Passed),
    ] {
        let mut b = SyntheticShotBuilder::new(name, 20, 80.0, 60.0, 80, 60, None);
        b.capture_with(start_ms, &[], paint);
        b.watch(
            "bar",
            "id:bar",
            bounds,
            None,
            Some(MotionExpectations {
                max_stall_ms: Some(50),
                ..Default::default()
            }),
        );
        if duration_ms > 0 {
            b.capture_with(duration_ms, &[], paint);
        }

        let dir = tmp.path().join(name);
        let recorded = b.publish_no_video(&dir);
        assert_eq!(recorded.manifest.review.status, status);
        let review = Take::load(&dir).unwrap().manifest.review;
        assert_eq!(review.status, status);
        let check = &review.checks[0];
        assert_eq!(check.kind, "max_stall_ms");
        assert_eq!(check.expected["max_stall_ms"], 50);
        if status == ReviewStatus::Passed {
            assert!(check.passed);
            assert_eq!(check.observed["max_stall_ms"], 0);
            assert!(review.findings.is_empty());
        } else {
            assert!(!check.passed);
            assert_eq!(check.observed, json!({ "non_reused_frames": 0 }));
            let finding = &review.findings[0];
            assert_eq!(finding.kind, "missing_evidence");
            assert_eq!(finding.frame_index, None);
            assert_eq!(finding.sample_id, None);
        }
    }
}

#[test]
fn review_passed_smooth_fade_with_settled_real_tail() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("smooth-settled");
    let box_px = PixelRect {
        x: 20,
        y: 20,
        width: 80,
        height: 40,
    };

    let mut b = SyntheticShotBuilder::new("Smooth + Tail", 20, 160.0, 120.0, 160, 120, Some(false));
    b.watch(
        "panel",
        "id:panel",
        RectF64 {
            x: 20.0,
            y: 20.0,
            width: 80.0,
            height: 40.0,
        },
        None,
        Some(MotionExpectations {
            must_change: Some(true),
            min_changes: Some(4),
            max_stall_ms: Some(50),
            settle_tail_ms: Some(150),
            checkpoints: vec![DistinctCheckpoint {
                at: "midpoint".to_string(),
                distinct_from: vec!["before:id:go".to_string(), "end".to_string()],
                min_mean_delta: Some(6.0),
                min_changed_ratio: Some(0.02),
            }],
            ..Default::default()
        }),
    );

    let paint = |_app_ms: u64, since: Option<i64>| -> RgbaImage {
        let t = match since {
            None => 0.0,
            Some(ms) => (ms.max(0) as f64 / 300.0).min(1.0),
        };
        let c = (240.0 - 200.0 * t).round() as u8;
        paint_scene(160, 120, [255, 255, 255, 255], box_px, [c, c, 240, 255])
    };

    b.hold_with(100, paint);
    b.press(
        "id:go",
        RectF64 {
            x: 10.0,
            y: 80.0,
            width: 60.0,
            height: 24.0,
        },
    );
    b.capture_with(150, &[], paint);
    b.mark("midpoint");
    // Remaining 150ms of animation + 250ms of real unchanged tail captures!
    b.capture_with(400, &[], paint);

    let take = b.publish_no_video(&out_dir);
    let r = &take.manifest.regions[0];
    assert_eq!(take.manifest.review.status, ReviewStatus::Passed);
    assert!(r.metrics.changed_frames.len() >= 5);
    assert_eq!(r.metrics.max_stall_ms, 0);
    assert!(r.metrics.real_tail_unchanged_samples >= 4);
    assert!(r.metrics.real_tail_unchanged_ms >= 200);
    assert!(take.manifest.review.findings.is_empty());

    // Also verify fresh identical capture vs reused hold vs changed capture distinction:
    // Last two samples are fresh captures with identical pixels -> reused=false, same_pixels=true, pixels_changed=false!
    let last_frame = take.manifest.frames.last().unwrap();
    assert!(!last_frame.reused_sample);
    assert!(!last_frame.pixels_changed);
    assert!(take.manifest.samples[last_frame.sample_id].same_pixels_as_prev_sample);
}

#[test]
fn review_needs_review_static_jump_stall_truncated_hold_and_missing_evidence() {
    let tmp = TempDir::new().unwrap();
    let box_px = PixelRect {
        x: 20,
        y: 20,
        width: 80,
        height: 40,
    };
    let box_pt = RectF64 {
        x: 20.0,
        y: 20.0,
        width: 80.0,
        height: 40.0,
    };
    let btn_pt = RectF64 {
        x: 10.0,
        y: 80.0,
        width: 60.0,
        height: 24.0,
    };

    // (a) Static region -> NeedsReview (static_region)
    {
        let mut b = SyntheticShotBuilder::new("Static", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "panel",
            "id:panel",
            box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                ..Default::default()
            }),
        );
        let constant = |_: u64, _: Option<i64>| {
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [100, 100, 100, 255])
        };
        b.hold_with(100, constant);
        b.press("id:go", btn_pt);
        b.capture_with(200, &[], constant);
        let take = b.publish_no_video(&tmp.path().join("case-static"));
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);
        assert!(
            take.manifest
                .review
                .findings
                .iter()
                .any(|f| f.kind == "static_region")
        );
    }

    // (b) Instant jump at +0ms (simulating pre-#8244 NSH bug!) -> fails minChanges & midpoint!=end
    // while midpoint!=before:id:go MUST PASS (proving pre_sample_id is pre-click, NOT +0ms!).
    {
        let mut b = SyntheticShotBuilder::new("Instant jump", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "panel",
            "id:panel",
            box_pt,
            None,
            Some(MotionExpectations {
                min_changes: Some(3),
                checkpoints: vec![DistinctCheckpoint {
                    at: "midpoint".to_string(),
                    distinct_from: vec!["before:id:go".to_string(), "end".to_string()],
                    min_mean_delta: Some(6.0),
                    min_changed_ratio: Some(0.02),
                }],
                ..Default::default()
            }),
        );
        let jump = |_: u64, since: Option<i64>| {
            let color = if since.is_none() {
                [230, 230, 230, 255]
            } else {
                [40, 40, 40, 255] // Immediately dark at +0 ms!
            };
            paint_scene(160, 120, [255, 255, 255, 255], box_px, color)
        };
        b.hold_with(100, jump);
        b.press("id:go", btn_pt);
        b.capture_with(150, &[], jump);
        b.mark("midpoint");
        b.capture_with(150, &[], jump);
        b.hold_with(100, jump);

        let take = b.publish_no_video(&tmp.path().join("case-jump"));
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);
        assert!(
            take.manifest
                .review
                .findings
                .iter()
                .any(|f| f.kind == "insufficient_changes")
        );
        assert!(
            take.manifest
                .review
                .findings
                .iter()
                .any(|f| f.kind == "checkpoint_not_distinct")
        );
        // Check that midpoint vs before:id:go PASSED while midpoint vs end FAILED!
        let vs_before = take
            .manifest
            .review
            .checks
            .iter()
            .find(|c| c.kind == "checkpoint:midpoint!=before:id:go")
            .unwrap();
        let vs_end = take
            .manifest
            .review
            .checks
            .iter()
            .find(|c| c.kind == "checkpoint:midpoint!=end")
            .unwrap();
        assert!(
            vs_before.passed,
            "midpoint must be compared against pre-click sample 0"
        );
        assert!(
            !vs_end.passed,
            "instant-jump midpoint equals end and must fail"
        );
    }

    // (c) Mid-motion stall -> NeedsReview (motion_stall)
    {
        let mut b = SyntheticShotBuilder::new("Stall", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "panel",
            "id:panel",
            box_pt,
            None,
            Some(MotionExpectations {
                max_stall_ms: Some(100),
                ..Default::default()
            }),
        );
        let stall = |_: u64, since: Option<i64>| {
            let v = match since {
                None => 240,
                Some(ms) if ms < 250 => 150, // Changes at +0, then stalls at +50,+100,+150,+200 (200ms!)
                Some(_) => 40,               // Resumes changing at +250
            };
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [v, v, v, 255])
        };
        b.hold_with(100, stall);
        b.press("id:go", btn_pt);
        b.capture_with(350, &[], stall);
        let take = b.publish_no_video(&tmp.path().join("case-stall"));
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);
        assert_eq!(take.manifest.regions[0].metrics.max_stall_frames, 4);
        assert_eq!(take.manifest.regions[0].metrics.max_stall_ms, 200);
        assert!(
            take.manifest
                .review
                .findings
                .iter()
                .any(|f| f.kind == "motion_stall")
        );
    }

    // (d) Early truncation + hold(2000): 2 seconds of reused hold MUST NOT pass settleTailMs!
    {
        let mut b =
            SyntheticShotBuilder::new("Truncated + 2s Hold", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "panel",
            "id:panel",
            box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                settle_tail_ms: Some(200),
                ..Default::default()
            }),
        );
        // Animation changes continuously at every single app_ms right into the hold boundary!
        let ongoing = |_: u64, since: Option<i64>| {
            let v = match since {
                None => 250,
                Some(ms) => (250 - (ms / 2)).clamp(10, 250) as u8,
            };
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [v, v, 240, 255])
        };
        b.hold_with(100, ongoing);
        b.press("id:go", btn_pt);
        b.capture_with(200, &[], ongoing);
        b.hold_with(2000, ongoing); // 40 frames of reused hold!

        let take = b.publish_no_video(&tmp.path().join("case-truncated-hold"));
        let metrics = &take.manifest.regions[0].metrics;
        assert_eq!(metrics.real_tail_unchanged_samples, 0);
        assert_eq!(metrics.real_tail_unchanged_ms, 0);
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);
        assert!(
            take.manifest
                .review
                .findings
                .iter()
                .any(|f| f.kind == "insufficient_tail_samples" || f.kind == "unsettled_tail")
        );
    }

    // (e) Missing checkpoint evidence -> NeedsReview (missing_evidence), NEVER Passed!
    {
        let mut b = SyntheticShotBuilder::new("Missing evidence", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "panel",
            "id:panel",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "nonexistent_marker".to_string(),
                    distinct_from: vec!["before:id:missing".to_string()],
                    min_mean_delta: None,
                    min_changed_ratio: None,
                }],
                ..Default::default()
            }),
        );
        b.hold_with(100, |_, _| {
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [100, 150, 200, 255])
        });
        let take = b.publish_no_video(&tmp.path().join("case-missing-ev"));
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);
        assert!(
            take.manifest
                .review
                .findings
                .iter()
                .any(|f| f.kind == "missing_evidence")
        );
    }
}

// ---------------------------------------------------------------------------
// 4. Take Integrity Rejection & Output Refusal Tests
// ---------------------------------------------------------------------------

#[test]
fn r4_action_geometry_rejects_misplaced_clicks_and_inconsistent_scaling() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("geometry");
    let mut b = SyntheticShotBuilder::new("Geometry", 20, 100.0, 90.0, 125, 113, None);
    b.press(
        "id:button",
        RectF64 {
            x: -8.0,
            y: 64.0,
            width: 56.0,
            height: 12.0,
        },
    );
    // A partially visible button with an explicit, off-center PressOptions.position.
    let WireEventPayload::Action { click_logical, .. } = &mut b.events.last_mut().unwrap().payload
    else {
        unreachable!();
    };
    *click_logical = PointF64 { x: 12.0, y: 73.0 };
    b.hold_with(100, |_, _| RgbaImage::new(125, 113));
    let take = b.publish_no_video(&dir);
    let action = &take.manifest.actions[0];
    assert_eq!(action.pixel_bounds.x, 0);
    assert_eq!(action.pixel_bounds.width, 60);
    assert_eq!((action.click_pixel.x, action.click_pixel.y), (15, 92));

    let original = serde_json::to_value(&take.manifest).unwrap();
    for (path, value, field) in [
        ("/actions/0/click_pixel/y", json!(40), "click_pixel"),
        ("/actions/0/click_logical/y", json!(32.0), "click_logical"),
        ("/actions/0/pixel_bounds/x", json!(8), "pixel_bounds"),
        (
            "/actions/0/logical_bounds/width",
            json!(0.0),
            "logical_bounds",
        ),
        ("/environment/scale_y", json!(1.25), "scale_y"),
        ("/environment/viewport_pt/width", json!(90.0), "viewport_pt"),
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(path).unwrap() = value;
        std::fs::write(dir.join("take.json"), serde_json::to_vec(&changed).unwrap()).unwrap();
        let err = Take::load(&dir).unwrap_err();
        assert!(matches!(err, ReelError::InvalidTake(_)));
        assert!(err.to_string().contains(field), "{path}: {err}");
    }
}

#[test]
fn take_validation_rejects_corrupt_takes_and_existing_out() {
    let tmp = TempDir::new().unwrap();
    let valid_dir = tmp.path().join("valid");
    let box_px = PixelRect {
        x: 10,
        y: 10,
        width: 40,
        height: 40,
    };
    let mut b = SyntheticShotBuilder::new("Integrity", 20, 100.0, 100.0, 100, 100, None);
    b.hold_with(100, |_, _| {
        paint_scene(100, 100, [255, 255, 255, 255], box_px, [20, 40, 60, 255])
    });
    let _take = b.publish_no_video(&valid_dir);

    // Refuses to overwrite existing --out
    let mut b2 = SyntheticShotBuilder::new("Integrity2", 20, 100.0, 100.0, 100, 100, None);
    b2.hold_with(100, |_, _| {
        paint_scene(100, 100, [255, 255, 255, 255], box_px, [20, 40, 60, 255])
    });
    assert!(matches!(
        b2.publish_with(&valid_dir, "ffmpeg", true, test_env_seed("v1")),
        Err(ReelError::OutputExists { .. })
    ));

    // Helper to copy valid_dir into a mutation dir
    let copy_take = |name: &str| -> PathBuf {
        let dst = tmp.path().join(name);
        std::fs::create_dir_all(dst.join("frames")).unwrap();
        std::fs::copy(valid_dir.join("take.json"), dst.join("take.json")).unwrap();
        std::fs::copy(
            valid_dir.join("frames/sample-0000.png"),
            dst.join("frames/sample-0000.png"),
        )
        .unwrap();
        dst
    };

    // 1. Missing PNG rejected
    let d1 = copy_take("missing-png");
    std::fs::remove_file(d1.join("frames/sample-0000.png")).unwrap();
    assert!(matches!(Take::load(&d1), Err(ReelError::InvalidTake(_))));

    // 2. Mismatched PNG dimensions rejected
    let d2 = copy_take("wrong-size");
    RgbaImage::from_pixel(50, 50, Rgba([0, 0, 0, 255]))
        .save(d2.join("frames/sample-0000.png"))
        .unwrap();
    assert!(matches!(Take::load(&d2), Err(ReelError::InvalidTake(_))));

    // 3. Invalid sample_id rejected
    let d3 = copy_take("bad-sample-id");
    let mut m: nsh_reel::TakeManifest =
        serde_json::from_str(&std::fs::read_to_string(d3.join("take.json")).unwrap()).unwrap();
    m.frames[0].sample_id = 99;
    std::fs::write(d3.join("take.json"), serde_json::to_string(&m).unwrap()).unwrap();
    assert!(matches!(Take::load(&d3), Err(ReelError::InvalidTake(_))));

    // 4. complete: false rejected
    let d4 = copy_take("incomplete");
    let mut m: nsh_reel::TakeManifest =
        serde_json::from_str(&std::fs::read_to_string(d4.join("take.json")).unwrap()).unwrap();
    m.complete = false;
    std::fs::write(d4.join("take.json"), serde_json::to_string(&m).unwrap()).unwrap();
    assert!(matches!(Take::load(&d4), Err(ReelError::InvalidTake(_))));
}

// ---------------------------------------------------------------------------
// 5. Compare Alignment & Side-Specific Diagnostics Tests (M3)
// ---------------------------------------------------------------------------

#[test]
fn compare_alignment_valid_and_failure_diagnostics() {
    let tmp = TempDir::new().unwrap();
    let box_px = PixelRect {
        x: 20,
        y: 20,
        width: 100,
        height: 60,
    };
    let btn_pt = RectF64 {
        x: 30.0,
        y: 100.0,
        width: 80.0,
        height: 24.0,
    };

    let make_take = |dir: &Path,
                     fps: u32,
                     w: u32,
                     h: u32,
                     pre_hold: u64,
                     post_cap: u64,
                     action_sel: Option<&str>,
                     seed_tag: &str,
                     instant: bool| {
        let mut b = SyntheticShotBuilder::new(
            "Compare shot",
            fps,
            f64::from(w),
            f64::from(h),
            w,
            h,
            Some(false),
        );
        let paint = |_: u64, since: Option<i64>| {
            let v = match since {
                None => 230,
                Some(_) if instant => 40,
                Some(ms) => (230 - (ms / 2)).clamp(40, 230) as u8,
            };
            paint_scene(w, h, [255, 255, 255, 255], box_px, [v, v, 220, 255])
        };
        b.hold_with(pre_hold, paint);
        if let Some(sel) = action_sel {
            b.press(sel, btn_pt);
        }
        b.capture_with(post_cap, &[], paint);
        b.publish_with(dir, "ffmpeg", true, test_env_seed(seed_tag))
            .unwrap()
    };

    let before_ok = tmp.path().join("before-ok");
    let after_ok = tmp.path().join("after-ok");
    make_take(
        &before_ok,
        20,
        180,
        140,
        100,
        200,
        Some("id:toggle"),
        "before",
        true,
    );
    make_take(
        &after_ok,
        20,
        180,
        140,
        100,
        200,
        Some("id:toggle"),
        "after",
        false,
    );

    // Valid side-by-side comparison MP4 verified via ffprobe!
    let cmp_mp4 = tmp.path().join("comparison.mp4");
    let report = compare_takes(
        &before_ok,
        &after_ok,
        &cmp_mp4,
        &CompareOptions {
            annotate: true,
            ..Default::default()
        },
    )
    .expect("valid compare succeeds");
    assert_eq!(report.frame_count, 6);
    assert_eq!(report.fps, 20);
    let probe = ffprobe_summary(&cmp_mp4);
    let streams = probe["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 1, "silent video must have no audio stream");
    let v = &streams[0];
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(
        v["width"].as_u64().unwrap(),
        180 * 2 + u64::from(render::COMPARE_GUTTER_PX)
    );
    assert_eq!(
        v["height"].as_u64().unwrap(),
        u64::from(render::COMPARE_HEADER_PX + 140 + render::COMPARE_FOOTER_PX)
    );
    assert_eq!(v["nb_read_frames"].as_str().unwrap(), "6");

    // Missing anchor on BEFORE only -> error explicitly names 'before' and lists available actions!
    let before_other = tmp.path().join("before-other");
    make_take(
        &before_other,
        20,
        180,
        140,
        100,
        200,
        Some("id:other"),
        "before",
        true,
    );
    let err_before = compare_takes(
        &before_other,
        &after_ok,
        tmp.path().join("fail1.mp4"),
        &CompareOptions {
            anchor: Some("id:toggle".to_string()),
            ..Default::default()
        },
    )
    .unwrap_err();
    let msg_b = err_before.to_string();
    assert!(msg_b.contains("'before'"), "expected 'before' in: {msg_b}");
    assert!(
        msg_b.contains("id:other"),
        "expected available action in: {msg_b}"
    );

    // Missing anchor on AFTER only -> error explicitly names 'after' and lists available actions!
    let after_other = tmp.path().join("after-other");
    make_take(
        &after_other,
        20,
        180,
        140,
        100,
        200,
        Some("id:different"),
        "after",
        false,
    );
    let err_after = compare_takes(
        &before_ok,
        &after_other,
        tmp.path().join("fail2.mp4"),
        &CompareOptions {
            anchor: Some("id:toggle".to_string()),
            ..Default::default()
        },
    )
    .unwrap_err();
    let msg_a = err_after.to_string();
    assert!(msg_a.contains("'after'"), "expected 'after' in: {msg_a}");
    assert!(
        msg_a.contains("id:different"),
        "expected available action in: {msg_a}"
    );

    // Mismatched pre-anchor duration -> refused
    let after_shifted = tmp.path().join("after-shifted");
    make_take(
        &after_shifted,
        20,
        180,
        140,
        200,
        100,
        Some("id:toggle"),
        "after",
        false,
    );
    assert!(matches!(
        compare_takes(
            &before_ok,
            &after_shifted,
            tmp.path().join("fail3.mp4"),
            &CompareOptions::default()
        ),
        Err(ReelError::CompareError(_))
    ));

    // Mismatched post-anchor duration -> refused
    let after_longer = tmp.path().join("after-longer");
    make_take(
        &after_longer,
        20,
        180,
        140,
        100,
        300,
        Some("id:toggle"),
        "after",
        false,
    );
    assert!(matches!(
        compare_takes(
            &before_ok,
            &after_longer,
            tmp.path().join("fail4.mp4"),
            &CompareOptions::default()
        ),
        Err(ReelError::CompareError(_))
    ));

    // Mismatched dimensions -> refused
    let after_big = tmp.path().join("after-big");
    make_take(
        &after_big,
        20,
        200,
        140,
        100,
        200,
        Some("id:toggle"),
        "after",
        false,
    );
    assert!(matches!(
        compare_takes(
            &before_ok,
            &after_big,
            tmp.path().join("fail5.mp4"),
            &CompareOptions::default()
        ),
        Err(ReelError::CompareError(_))
    ));

    // Mismatched fps -> refused
    let after_30fps = tmp.path().join("after-30fps");
    make_take(
        &after_30fps,
        30,
        180,
        140,
        100,
        200,
        Some("id:toggle"),
        "after",
        false,
    );
    assert!(matches!(
        compare_takes(
            &before_ok,
            &after_30fps,
            tmp.path().join("fail6.mp4"),
            &CompareOptions::default()
        ),
        Err(ReelError::CompareError(_))
    ));
}

// ---------------------------------------------------------------------------
// 6. Export, Odd-Dimension Padding, Annotations, Closeup & Encoder Recovery (M4)
// ---------------------------------------------------------------------------

#[test]
fn r4_annotations_keep_corner_clicks_visible_in_full_frames_and_closeups() {
    let tmp = TempDir::new().unwrap();
    let mut b = SyntheticShotBuilder::new("Corner clicks", 20, 480.0, 320.0, 600, 400, None);
    b.watch(
        "panel",
        "id:panel",
        RectF64 {
            x: 80.0,
            y: 40.0,
            width: 320.0,
            height: 240.0,
        },
        None,
        None,
    );
    let white = Rgba([255; 4]);
    for (x, y) in [(24.0, 20.0), (104.0, 60.0), (376.0, 264.0)] {
        b.press(
            "id:start",
            RectF64 {
                x: x - 12.0,
                y: y - 12.0,
                width: 24.0,
                height: 24.0,
            },
        );
        b.mark("start");
        b.hold_with(500, |_, _| RgbaImage::from_pixel(600, 400, white));
    }
    let take = b.publish_no_video(&tmp.path().join("corners"));
    for (frame, closeup, x, y, label_x) in [
        (0, false, 30, 25, 540),
        (10, true, 30, 25, 340),
        (20, true, 370, 280, 50),
    ] {
        let opts = ExportOptions {
            annotate: true,
            closeup,
            ..Default::default()
        };
        let img = render_export_frame(&take, frame, &opts).unwrap();
        let dot = img.get_pixel(x, y);
        assert!(
            dot[2] > 190 && dot[0] < 60,
            "obscured center at #{frame}: {dot:?}"
        );
        // The displaced label still appears on the opposite side of the image.
        assert_ne!(img.get_pixel(label_x, y), &white);
        let end = render_export_frame(&take, frame + 7, &opts).unwrap();
        assert_eq!(
            end.get_pixel(x, y),
            &white,
            "badge jumped onto the button after the ripple faded"
        );
    }
}

#[test]
fn export_odd_dims_gif_annotate_closeup_and_encoder_recovery() {
    let tmp = TempDir::new().unwrap();
    let take_dir = tmp.path().join("odd-take");

    // Odd dimensions 487x523 px!
    let mut b = SyntheticShotBuilder::new("Odd dims", 20, 487.0, 523.0, 487, 523, Some(false));
    let watch_pt = RectF64 {
        x: 40.0,
        y: 50.0,
        width: 201.0,  // odd width too!
        height: 151.0, // odd height too!
    };
    let watch_px = PixelRect {
        x: 40,
        y: 50,
        width: 201,
        height: 151,
    };
    let btn_pt = RectF64 {
        x: 100.0,
        y: 300.0,
        width: 120.0,
        height: 40.0,
    };

    let paint = |_: u64, since: Option<i64>| {
        let v = match since {
            None => 220,
            Some(ms) => (220 - (ms / 2)).clamp(30, 220) as u8,
        };
        paint_scene(487, 523, [250, 250, 250, 255], watch_px, [v, 100, 200, 255])
    };

    b.watch("hero", "id:hero", watch_pt, None, None);
    b.hold_with(100, paint);
    b.press("id:btn", btn_pt);
    b.capture_with(400, &[], paint);
    b.mark("peak");
    b.hold_with(100, paint);

    // 1. Simulate Stage 2 encoder failure (`--ffmpeg nonexistent-ffmpeg-bin`)
    let enc_err = b
        .publish_with(
            &take_dir,
            "nonexistent-ffmpeg-bin-for-test",
            false,
            test_env_seed("v1"),
        )
        .unwrap_err();
    match &enc_err {
        ReelError::EncoderFault {
            preserved_take: Some(saved),
            ..
        } => assert_eq!(saved, &take_dir),
        other => panic!("expected EncoderFault with preserved_take, got: {other:?}"),
    }
    // Verify no leftover .tmp mp4 exists and Take itself is 100% valid & loadable!
    assert!(!take_dir.join("take.mp4").exists());
    for entry in std::fs::read_dir(&take_dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".tmp."),
            "stale temp file left behind: {name}"
        );
    }
    let take = Take::load(&take_dir).expect("preserved Take loads cleanly after encoder failure");
    assert!(take_dir.join("review.png").is_file());

    // Record SHA-256 of every raw sample PNG before all exports to prove immutability!
    let raw_hashes_before: Vec<String> = take
        .manifest
        .samples
        .iter()
        .map(|s| sha256_file(&take_dir.join(&s.rel_path)).unwrap())
        .collect();

    // 2. Recover offline: export odd-dimension MP4 -> padded to 488x524 yuv420p!
    let mp4_path = take_dir.join("take.mp4");
    let mp4_rep = export_take(&take_dir, &mp4_path, &ExportOptions::default())
        .expect("offline recovery MP4 export succeeds");
    assert_eq!((mp4_rep.width, mp4_rep.height), (488, 524));
    let mp4_probe = ffprobe_summary(&mp4_path);
    let vs = &mp4_probe["streams"][0];
    assert_eq!(mp4_probe["streams"].as_array().unwrap().len(), 1);
    assert_eq!(vs["codec_name"], "h264");
    assert_eq!(vs["pix_fmt"], "yuv420p");
    assert_eq!(vs["width"].as_u64().unwrap(), 488);
    assert_eq!(vs["height"].as_u64().unwrap(), 524);
    assert_eq!(vs["r_frame_rate"], "20/1");
    assert_eq!(vs["nb_read_frames"].as_str().unwrap(), "12");

    // Verify pad_even preserves (0, 0) and replicates right & bottom edge pixels
    let odd_img = RgbaImage::from_fn(5, 3, |x, y| Rgba([x as u8 * 10, y as u8 * 20, 99, 255]));
    let padded = render::pad_even(&odd_img);
    assert_eq!(padded.dimensions(), (6, 4));
    assert_eq!(padded.get_pixel(0, 0), odd_img.get_pixel(0, 0));
    assert_eq!(padded.get_pixel(5, 1), odd_img.get_pixel(4, 1));
    assert_eq!(padded.get_pixel(2, 3), odd_img.get_pixel(2, 2));
    assert_eq!(padded.get_pixel(5, 3), odd_img.get_pixel(4, 2));

    // 3. Export GIF (exact unpadded odd dimensions 487x523)
    let gif_path = tmp.path().join("odd.gif");
    let gif_rep =
        export_take(&take_dir, &gif_path, &ExportOptions::default()).expect("GIF export succeeds");
    assert_eq!((gif_rep.width, gif_rep.height), (487, 523));
    let gif_probe = ffprobe_summary(&gif_path);
    let gs = &gif_probe["streams"][0];
    assert_eq!(gs["codec_name"], "gif");
    assert_eq!(gs["width"].as_u64().unwrap(), 487);
    assert_eq!(gs["height"].as_u64().unwrap(), 523);
    assert_eq!(gs["nb_read_frames"].as_str().unwrap(), "12");

    // 4. Export `--annotate` & verify click halo appears ONLY during [reel_ms, reel_ms + 350)
    let ann_opts = ExportOptions {
        annotate: true,
        ..Default::default()
    };
    let click_px = take.manifest.actions[0].click_pixel; // (160, 320)
    // Pre-click frame 0 (0ms): click pixel equals clean background [250, 250, 250, 255]
    let f0_ann = render_export_frame(&take, 0, &ann_opts).unwrap();
    assert_eq!(
        *f0_ann.get_pixel(click_px.x as u32, click_px.y as u32),
        Rgba([250, 250, 250, 255])
    );
    // Action frame 2 (100ms, elapsed=0ms): click halo dot/ring visibly alters pixel at click_px!
    let f2_ann = render_export_frame(&take, 2, &ann_opts).unwrap();
    assert_ne!(
        *f2_ann.get_pixel(click_px.x as u32, click_px.y as u32),
        Rgba([250, 250, 250, 255])
    );
    // After 350ms (frame 9 = 450ms, elapsed=350ms): halo is gone!
    let f9_ann = render_export_frame(&take, 9, &ann_opts).unwrap();
    assert_eq!(
        *f9_ann.get_pixel(click_px.x as u32, click_px.y as u32),
        Rgba([250, 250, 250, 255])
    );

    let ann_mp4 = tmp.path().join("annotated.mp4");
    export_take(&take_dir, &ann_mp4, &ann_opts).expect("annotated MP4 succeeds");
    assert!(ann_mp4.is_file());

    // 5. Export `--closeup` (exact watched region 201x151 -> GIF 201x151, MP4 202x152)
    let closeup_opts = ExportOptions {
        closeup: true,
        ..Default::default()
    };
    let closeup_gif = tmp.path().join("closeup.gif");
    let closeup_mp4 = tmp.path().join("closeup.mp4");
    export_take(&take_dir, &closeup_gif, &closeup_opts).expect("closeup GIF succeeds");
    export_take(&take_dir, &closeup_mp4, &closeup_opts).expect("closeup MP4 succeeds");
    let cg_probe = ffprobe_summary(&closeup_gif);
    assert_eq!(cg_probe["streams"][0]["width"].as_u64().unwrap(), 201);
    assert_eq!(cg_probe["streams"][0]["height"].as_u64().unwrap(), 151);
    let cm_probe = ffprobe_summary(&closeup_mp4);
    assert_eq!(cm_probe["streams"][0]["width"].as_u64().unwrap(), 202);
    assert_eq!(cm_probe["streams"][0]["height"].as_u64().unwrap(), 152);

    // 6. Prove ALL raw source PNGs on disk were NEVER mutated by any export or annotation!
    let raw_hashes_after: Vec<String> = take
        .manifest
        .samples
        .iter()
        .map(|s| sha256_file(&take_dir.join(&s.rel_path)).unwrap())
        .collect();
    assert_eq!(raw_hashes_before, raw_hashes_after);
}

#[test]
fn path_and_cargo_checkout_detection_helpers() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("nsh-wt");
    let debug_dir = root.join("target").join("debug");
    std::fs::create_dir_all(&debug_dir).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    let fake_cli = debug_dir.join("nsh.exe");
    std::fs::write(&fake_cli, b"cli").unwrap();

    // Ordinary Cargo workspace without `.cargo-lock` and NSH workspace crate markers is NOT an NSH checkout.
    assert_eq!(detect_cargo_checkout_root(&fake_cli), None);

    // Adding `.cargo-lock` and `crates/nsh-ios-host/Cargo.toml` matches NSH's `checkout_build`.
    std::fs::write(debug_dir.join(".cargo-lock"), b"").unwrap();
    std::fs::create_dir_all(root.join("crates/nsh-ios-host")).unwrap();
    std::fs::write(root.join("crates/nsh-ios-host/Cargo.toml"), "[package]\n").unwrap();
    let detected = detect_cargo_checkout_root(&fake_cli);
    assert_eq!(detected.as_deref(), Some(root.as_path()));

    let rel = relative_import_path(
        &root.join("examples/filter/.nsh"),
        &root.join("examples/filter/dusk.reel.ts"),
    )
    .unwrap();
    assert_eq!(rel, "../dusk.reel.ts");

    // Verify timeline helper edge cases
    assert_eq!(total_frame_count(0, 20), 0);
    assert_eq!(timeline::first_frame_at_or_after(500, 20), 10);
    assert_eq!(timeline::first_frame_at_or_after(1300, 20), 26);
}

#[test]
fn unicode_and_spaces_in_take_and_export_paths() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path().join("path with spaces 中文测试");
    std::fs::create_dir_all(&base).unwrap();
    let take_dir = base.join("take 镜头 01");
    let box_px = PixelRect {
        x: 10,
        y: 10,
        width: 60,
        height: 40,
    };

    let mut b = SyntheticShotBuilder::new("中文 路径 镜头", 20, 120.0, 90.0, 120, 90, None);
    b.watch(
        "区域",
        "id:box",
        RectF64 {
            x: 10.0,
            y: 10.0,
            width: 60.0,
            height: 40.0,
        },
        None,
        None,
    );
    b.hold_with(100, |_, _| {
        paint_scene(120, 90, [255, 255, 255, 255], box_px, [45, 127, 249, 255])
    });
    b.mark("中文标记");
    b.capture_with(100, &[], |app_ms, _| {
        let r = 45u8.saturating_add(app_ms as u8);
        paint_scene(120, 90, [255, 255, 255, 255], box_px, [r, 127, 249, 255])
    });

    let take = b.publish_no_video(&take_dir);
    assert_eq!(take.manifest.shot.frame_count, 4);
    assert!(take_dir.join("review.png").is_file());

    let mp4_out = base.join("export 成片 01.mp4");
    let gif_out = base.join("export 动图 01.gif");
    export_take(&take_dir, &mp4_out, &ExportOptions::default()).expect("unicode MP4 export");
    export_take(&take_dir, &gif_out, &ExportOptions::default()).expect("unicode GIF export");
    assert!(mp4_out.is_file());
    assert!(gif_out.is_file());
    let probe = ffprobe_summary(&mp4_out);
    assert_eq!(probe["streams"][0]["nb_read_frames"].as_str().unwrap(), "4");
}

// ---------------------------------------------------------------------------
// 7. Round-1 Acceptance Regression Tests (P1-01..P1-06, P2-01..P2-04)
// ---------------------------------------------------------------------------

#[test]
fn r1_p1_01_marker_uses_exact_state_sample_and_rejects_neighbor_borrowing() {
    let tmp = TempDir::new().unwrap();
    let box_pt = RectF64 {
        x: 20.0,
        y: 20.0,
        width: 80.0,
        height: 40.0,
    };
    let box_px = PixelRect {
        x: 20,
        y: 20,
        width: 80,
        height: 40,
    };
    let btn_pt = RectF64 {
        x: 10.0,
        y: 80.0,
        width: 60.0,
        height: 24.0,
    };

    // Case A (`early`): extra sample at +16 ms has RGB delta 1.0 (< 2.0), while grid frame #3
    // at +50 ms has RGB delta 40.0 (>= 2.0). Must evaluate +16 ms sample #2 -> NeedsReview, 4 frames!
    {
        let mut b = SyntheticShotBuilder::new("审片 early", 20, 160.0, 120.0, 160, 120, None);
        b.advance(100);
        b.watch(
            "landscape",
            "id:landscape",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![
                    DistinctCheckpoint {
                        at: "早期".to_string(),
                        distinct_from: vec!["before:id:toggle".to_string()],
                        min_mean_delta: Some(2.0),
                        min_changed_ratio: Some(0.02),
                    },
                    DistinctCheckpoint {
                        at: "start".to_string(),
                        distinct_from: vec!["mark:早期".to_string()],
                        min_mean_delta: Some(2.0),
                        min_changed_ratio: Some(0.02),
                    },
                ],
                ..Default::default()
            }),
        );
        let paint_early = |_: u64, since: Option<i64>| -> RgbaImage {
            let v = match since {
                None | Some(0) => 200,
                Some(16) => 199, // mean RGB delta = 1.0 (< 2.0)
                Some(_) => 160,  // +50 ms grid frame has delta 40.0!
            };
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [v, v, v, 255])
        };
        b.hold_with(100, paint_early);
        b.press("id:toggle", btn_pt);
        b.capture_with(16, &[], paint_early);
        b.mark("早期");
        b.capture_with(84, &[0], paint_early);

        let take = b.publish_no_video(&tmp.path().join("early"));
        let m = &take.manifest;
        assert_eq!(m.shot.frame_count, 4, "must not add extra output frame");
        assert_eq!(m.markers[0].name, "早期");
        assert_eq!(m.markers[0].sample_id, Some(2));
        assert_eq!(m.markers[0].frame_index, None);
        assert_eq!(m.samples[2].kind, SampleKind::Extra);
        assert_eq!(m.samples[2].since_anchor_ms, Some(16));
        assert_eq!(m.review.status, ReviewStatus::NeedsReview);
        assert_eq!(m.review.checks[0].observed["at_sample_id"], json!(2));
        assert_eq!(m.review.checks[0].observed["mean_rgb_delta"], json!(1.0));
        assert!(!m.review.checks[0].passed);
        // Symmetric check for `distinctFrom: ["mark:早期"]`
        assert_eq!(m.review.checks[1].observed["target_sample_id"], json!(2));
        assert!(!m.review.checks[1].passed);
    }

    // Case B (`terminal`): 300 ms is exclusive end of 6-frame capture (frames 0..=5 at 0..=250 ms).
    // Must NOT borrow frame #5 (250 ms); must preserve 300 ms marker and report missing_evidence -> NeedsReview!
    {
        let mut b = SyntheticShotBuilder::new("审片 terminal", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "terminal".to_string(),
                    distinct_from: vec!["start".to_string()],
                    min_mean_delta: Some(6.0),
                    min_changed_ratio: Some(0.02),
                }],
                ..Default::default()
            }),
        );
        b.press("id:start", btn_pt);
        b.capture_with(300, &[], |app_ms, _| {
            let v = (240u64.saturating_sub(app_ms / 2)) as u8;
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [v, v, 240, 255])
        });
        b.mark("terminal");

        let take = b.publish_no_video(&tmp.path().join("terminal"));
        let m = &take.manifest;
        assert_eq!(m.shot.frame_count, 6);
        assert_eq!(m.frames[5].start_ms, 250.0);
        assert_eq!(m.frames[5].app_ms, 250);
        assert_eq!(m.markers[0].name, "terminal");
        assert_eq!(m.markers[0].reel_ms, 300);
        assert_eq!(m.markers[0].app_ms, 300);
        assert_eq!(m.markers[0].sample_id, None);
        assert_eq!(m.markers[0].frame_index, None);
        assert!(
            !m.review
                .key_frames
                .iter()
                .any(|kf| kf.caption.contains("terminal")),
            "frame #5 must not be labeled with terminal marker"
        );
        assert_eq!(m.review.status, ReviewStatus::NeedsReview);
        assert!(
            m.review
                .findings
                .iter()
                .any(|f| f.kind == "missing_evidence")
        );
    }

    // Case C: Marker immediately after `press` at same millisecond with no post-click sample
    // must NOT cross backward over the click to borrow the pre-click sample!
    {
        let mut b = SyntheticShotBuilder::new("Cross click", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "after-click".to_string(),
                    distinct_from: vec!["before:id:start".to_string()],
                    min_mean_delta: Some(1.0),
                    min_changed_ratio: Some(0.01),
                }],
                ..Default::default()
            }),
        );
        b.hold_with(100, |_, _| {
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [200, 200, 200, 255])
        });
        b.press("id:start", btn_pt);
        b.mark("after-click");

        let take = b.publish_no_video(&tmp.path().join("cross-click"));
        assert_eq!(take.manifest.markers[0].sample_id, None);
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);
        assert_eq!(take.manifest.review.findings[0].kind, "missing_evidence");
    }
}

#[test]
fn r1_p1_02_take_load_rejects_relinked_and_inconsistent_manifests() {
    let tmp = TempDir::new().unwrap();
    let box_pt = RectF64 {
        x: 20.0,
        y: 60.0,
        width: 140.0,
        height: 80.0,
    };
    let box_px = PixelRect {
        x: 20,
        y: 60,
        width: 140,
        height: 80,
    };
    let btn_pt = RectF64 {
        x: 30.0,
        y: 150.0,
        width: 100.0,
        height: 30.0,
    };

    let build_filter_take = |out: &Path, instant_jump: bool| -> Take {
        let mut b = SyntheticShotBuilder::new("Filter", 20, 200.0, 200.0, 200, 200, Some(false));
        b.advance(100);
        b.watch(
            "landscape",
            "id:landscape",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "midpoint".to_string(),
                    distinct_from: vec!["before:id:toggle".to_string(), "end".to_string()],
                    min_mean_delta: Some(6.0),
                    min_changed_ratio: Some(0.02),
                }],
                ..Default::default()
            }),
        );
        let paint = |_: u64, since: Option<i64>| -> RgbaImage {
            let p = match since {
                None => 0.0,
                Some(_) if instant_jump => 1.0,
                Some(ms) => (ms.max(0) as f64 / 1600.0).min(1.0),
            };
            let c = (230.0 - 180.0 * p).round() as u8;
            paint_scene(200, 200, [255, 255, 255, 255], box_px, [c, c, 240, 255])
        };
        b.hold_with(500, paint);
        b.press("id:toggle", btn_pt);
        b.capture_with(800, &[16], paint);
        b.mark("midpoint");
        b.capture_with(850, &[], paint);
        b.hold_with(500, paint);
        b.publish_no_video(out)
    };

    let before_dir = tmp.path().join("before");
    let after_dir = tmp.path().join("after");
    build_filter_take(&before_dir, true);
    build_filter_take(&after_dir, false);

    let copy_after = |name: &str| -> PathBuf {
        let dst = tmp.path().join(name);
        std::fs::create_dir_all(dst.join("frames")).unwrap();
        std::fs::copy(after_dir.join("take.json"), dst.join("take.json")).unwrap();
        std::fs::copy(after_dir.join("review.png"), dst.join("review.png")).unwrap();
        for entry in std::fs::read_dir(after_dir.join("frames")).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), dst.join("frames").join(entry.file_name())).unwrap();
        }
        dst
    };

    // Exact R1 repro: frames[26].sample_id = frames[0].sample_id (including UTF-8 BOM from PS 5.1!)
    let relinked = copy_after("relinked");
    {
        let mut m: nsh_reel::TakeManifest =
            serde_json::from_str(&std::fs::read_to_string(relinked.join("take.json")).unwrap())
                .unwrap();
        m.frames[26].sample_id = m.frames[0].sample_id;
        let with_bom = format!("\u{feff}{}", serde_json::to_string_pretty(&m).unwrap());
        std::fs::write(relinked.join("take.json"), with_bom).unwrap();
    }

    // 1. review (`Take::load`) rejects and names conflicting frame #26 & sample #0
    let load_err = Take::load(&relinked).unwrap_err();
    assert!(matches!(load_err, ReelError::InvalidTake(_)));
    let msg = load_err.to_string();
    assert!(
        msg.contains("frame #26") && msg.contains("sample #0"),
        "expected conflict diagnostic naming frame #26 and sample #0, got: {msg}"
    );

    // 2. export rejects without writing wrong.mp4
    let wrong_mp4 = tmp.path().join("wrong.mp4");
    let exp_err = export_take(&relinked, &wrong_mp4, &ExportOptions::default()).unwrap_err();
    assert!(matches!(exp_err, ReelError::InvalidTake(_)));
    assert!(!wrong_mp4.exists());

    // 3. compare rejects without writing wrong-pair.mp4
    let wrong_pair = tmp.path().join("wrong-pair.mp4");
    let cmp_err = compare_takes(
        &before_dir,
        &relinked,
        &wrong_pair,
        &CompareOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(cmp_err, ReelError::InvalidTake(_)));
    assert!(!wrong_pair.exists());

    // 4. Pointing a frame at an Extra sample (#2) is rejected
    let extra_hijack = copy_after("extra-hijack");
    {
        let mut m: nsh_reel::TakeManifest =
            serde_json::from_str(&std::fs::read_to_string(extra_hijack.join("take.json")).unwrap())
                .unwrap();
        m.frames[10].sample_id = 2;
        m.frames[10].app_ms = m.samples[2].app_ms;
        m.frames[10].since_last_action_ms = m.samples[2].since_anchor_ms;
        std::fs::write(
            extra_hijack.join("take.json"),
            serde_json::to_string_pretty(&m).unwrap(),
        )
        .unwrap();
    }
    assert!(matches!(
        Take::load(&extra_hijack),
        Err(ReelError::InvalidTake(_))
    ));

    // 5. Swapping PNG bytes on disk (same dimensions!) is caught via SHA-256 verification
    let swapped_png = copy_after("swapped-png");
    std::fs::copy(
        swapped_png.join("frames/sample-0000.png"),
        swapped_png.join("frames/sample-0018.png"),
    )
    .unwrap();
    assert!(matches!(
        Take::load(&swapped_png),
        Err(ReelError::InvalidTake(_))
    ));
}

#[test]
fn r1_p1_03_trailing_action_without_post_frame_rejected_as_compare_anchor() {
    let tmp = TempDir::new().unwrap();
    let box_px = PixelRect {
        x: 10,
        y: 10,
        width: 80,
        height: 40,
    };
    let btn_pt = RectF64 {
        x: 20.0,
        y: 70.0,
        width: 80.0,
        height: 30.0,
    };

    // edgeA: hold(100); press("id:toggle"); -> 2 frames, action at 100 ms has NO post-click frame
    let edge_a = tmp.path().join("edgeA");
    {
        let mut b = SyntheticShotBuilder::new("edgeA", 20, 120.0, 120.0, 120, 120, None);
        b.hold_with(100, |_, _| {
            paint_scene(120, 120, [250, 250, 250, 255], box_px, [100, 140, 220, 255])
        });
        b.press("id:toggle", btn_pt);
        let take_a = b.publish_no_video(&edge_a);
        assert_eq!(take_a.manifest.shot.frame_count, 2);
        assert_eq!(take_a.manifest.actions[0].reel_ms, 100);
        assert_eq!(take_a.manifest.actions[0].frame_index, None);
        assert_eq!(take_a.manifest.actions[0].post_sample_id, None);

        // Click halo must NOT appear retroactively on frame #1 (50 ms)!
        let click_px = take_a.manifest.actions[0].click_pixel;
        let f1 = render_export_frame(
            &take_a,
            1,
            &ExportOptions {
                annotate: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            *f1.get_pixel(click_px.x as u32, click_px.y as u32),
            Rgba([250, 250, 250, 255]),
            "trailing action at 100 ms must not paint halo onto 50 ms frame #1"
        );
    }

    // edgeB: hold(50); press("id:toggle"); hold(50); -> 2 frames, action at frame #1
    let edge_b = tmp.path().join("edgeB");
    {
        let mut b = SyntheticShotBuilder::new("edgeB", 20, 120.0, 120.0, 120, 120, None);
        b.hold_with(50, |_, _| {
            paint_scene(120, 120, [250, 250, 250, 255], box_px, [100, 140, 220, 255])
        });
        b.press("id:toggle", btn_pt);
        b.hold_with(50, |_, _| {
            paint_scene(120, 120, [250, 250, 250, 255], box_px, [40, 60, 100, 255])
        });
        let take_b = b.publish_no_video(&edge_b);
        assert_eq!(take_b.manifest.actions[0].frame_index, Some(1));
    }

    // Default anchor: rejected on 'before' side, no video written
    let out1 = tmp.path().join("edge-pair-default.mp4");
    let err1 = compare_takes(&edge_a, &edge_b, &out1, &CompareOptions::default()).unwrap_err();
    assert!(matches!(err1, ReelError::CompareError(_)));
    let msg1 = err1.to_string();
    assert!(
        msg1.contains("'before'")
            && msg1.contains("id:toggle")
            && msg1.contains("no post-action output frame"),
        "unexpected message: {msg1}"
    );
    assert!(!out1.exists());

    // Explicit --anchor id:toggle: rejected on 'before' side
    let out2 = tmp.path().join("edge-pair-explicit.mp4");
    let err2 = compare_takes(
        &edge_a,
        &edge_b,
        &out2,
        &CompareOptions {
            anchor: Some("id:toggle".to_string()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err2.to_string().contains("'before'"));
    assert!(!out2.exists());

    // Swapped sides: diagnostic switches to 'after' side!
    let out3 = tmp.path().join("edge-pair-swapped.mp4");
    let err3 = compare_takes(&edge_b, &edge_a, &out3, &CompareOptions::default()).unwrap_err();
    let msg3 = err3.to_string();
    assert!(
        msg3.contains("'after'")
            && msg3.contains("id:toggle")
            && msg3.contains("no post-action output frame"),
        "unexpected swapped message: {msg3}"
    );
    assert!(!out3.exists());
}

#[test]
fn r1_p1_04_host_provenance_classification_and_live_process_tree() {
    let tmp = TempDir::new().unwrap();

    // Standalone `hostcheck/target/debug` + `hostcheck/target/runtime/windows` WITHOUT Cargo.toml
    let hostcheck = tmp.path().join("hostcheck");
    let bin_dir = hostcheck.join("target").join("debug");
    let rt_win_dir = hostcheck.join("target").join("runtime").join("windows");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&rt_win_dir).unwrap();

    let host_name = if cfg!(windows) {
        "nsh-windows-host.exe"
    } else {
        "nsh-windows-host"
    };
    let cli_exe = bin_dir.join(if cfg!(windows) { "nsh.exe" } else { "nsh" });
    let sibling_host = bin_dir.join(host_name);
    let prebuilt_host = rt_win_dir.join(host_name);
    std::fs::write(&cli_exe, b"new-cli").unwrap();
    std::fs::write(&sibling_host, b"new-sibling-host").unwrap();
    std::fs::write(&prebuilt_host, b"old-prebuilt-host").unwrap();

    // Must NOT misclassify standalone `target/debug` without Cargo.toml as a Cargo checkout!
    assert_eq!(detect_cargo_checkout_root(&cli_exe), None);

    // When OS process inspection observes `target/runtime/windows/nsh-windows-host.exe`,
    // source is `prebuilt-runtime`, never `cargo-checkout` or `cli-sibling`!
    assert_eq!(
        classify_actual_host_source(&cli_exe, &prebuilt_host, None, None),
        "prebuilt-runtime"
    );
    assert_eq!(
        classify_actual_host_source(&cli_exe, &sibling_host, None, None),
        "cli-sibling"
    );

    // Plain `[workspace]` Cargo.toml (even with `.cargo-lock`) without NSH crate markers is
    // NOT an NSH checkout; sibling host classifies as `cli-sibling`, never `cargo-checkout`!
    std::fs::write(hostcheck.join("Cargo.toml"), "[workspace]\n").unwrap();
    assert_eq!(detect_cargo_checkout_root(&cli_exe), None);
    assert_eq!(
        classify_actual_host_source(&cli_exe, &sibling_host, None, None),
        "cli-sibling"
    );
    std::fs::write(bin_dir.join(".cargo-lock"), b"").unwrap();
    assert_eq!(detect_cargo_checkout_root(&cli_exe), None);
    assert_eq!(
        classify_actual_host_source(&cli_exe, &sibling_host, None, None),
        "cli-sibling"
    );

    // Only a real NSH checkout (with BOTH `.cargo-lock` AND `crates/nsh-ios-host/Cargo.toml`)
    // classifies sibling host as `cargo-checkout`, while `target/runtime/windows` still
    // truthfully reports `prebuilt-runtime`!
    std::fs::create_dir_all(hostcheck.join("crates/nsh-ios-host")).unwrap();
    std::fs::write(
        hostcheck.join("crates/nsh-ios-host/Cargo.toml"),
        "[package]\n",
    )
    .unwrap();
    assert!(detect_cargo_checkout_root(&cli_exe).is_some());
    assert_eq!(
        classify_actual_host_source(&cli_exe, &prebuilt_host, None, None),
        "prebuilt-runtime"
    );
    assert!(
        classify_actual_host_source(&cli_exe, &sibling_host, None, None)
            .starts_with("cargo-checkout")
    );

    // On Windows, verify live OS process-tree inspection observes a real child process & image path!
    #[cfg(windows)]
    {
        let mut sleeper = Command::new("ping")
            .args(["-n", "5", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn ping");
        let my_pid = std::process::id();
        let descendants = nsh_reel::win32::observe_descendant_processes(my_pid);
        let found = descendants.iter().find(|d| d.pid == sleeper.id());
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        let found = found.expect("live child process must be observed in descendant tree");
        let exe_path = found
            .exe_path
            .as_ref()
            .expect("child process image path resolved");
        assert!(
            exe_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .eq_ignore_ascii_case("ping.exe"),
            "unexpected exe_path: {}",
            exe_path.display()
        );
    }
}

#[test]
fn r1_p1_05_and_p1_06_clipped_watch_zero_tolerance_and_empty_checkpoint() {
    let tmp = TempDir::new().unwrap();
    let box_pt = RectF64 {
        x: 16.0,
        y: 60.0,
        width: 120.0,
        height: 24.0,
    };
    let box_px = PixelRect {
        x: 16,
        y: 60,
        width: 120,
        height: 24,
    };

    // P1-05: Clipped watch (`clipped: true`) is rejected instead of scanning unclipped neighbor pixels!
    {
        let mut b = SyntheticShotBuilder::new("Clip", 20, 200.0, 120.0, 200, 120, None);
        b.push(WireEventPayload::Watch {
            name: "id:fixed".to_string(),
            selector: "id:fixed".to_string(),
            raw_app_ms: 0,
            app_ms: 0,
            reel_ms: 0,
            logical_bounds: LogicalBounds {
                x: 16.0,
                y: 60.0,
                width: 120.0,
                height: 24.0,
                hidden: false,
                clipped: true,
            },
            inset: None,
            expectations: Some(MotionExpectations {
                must_change: Some(true),
                ..Default::default()
            }),
        });
        b.capture_with(100, &[], |_, _| {
            paint_scene(200, 120, [255, 255, 255, 255], box_px, [25, 56, 70, 255])
        });
        let err = b
            .publish_with(
                &tmp.path().join("clipped"),
                "ffmpeg",
                true,
                test_env_seed("v1"),
            )
            .unwrap_err();
        match err {
            ReelError::RecordingFault(info) => {
                assert_eq!(info.code.as_deref(), Some("ERR_NSH_REEL_WATCH_CLIPPED"));
                assert_eq!(info.selector.as_deref(), Some("id:fixed"));
            }
            other => panic!("expected RecordingFault for clipped watch, got: {other:?}"),
        }
    }

    // P1-06(a): `pixelTolerance: 0` on completely identical frames -> 0 changes, NeedsReview!
    {
        let mut b = SyntheticShotBuilder::new("Zero static", 20, 200.0, 120.0, 200, 120, None);
        b.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                pixel_tolerance: Some(0),
                ..Default::default()
            }),
        );
        b.capture_with(100, &[], |_, _| {
            paint_scene(200, 120, [255, 255, 255, 255], box_px, [45, 127, 249, 255])
        });
        let take = b.publish_no_video(&tmp.path().join("zero-static"));
        assert!(take.manifest.regions[0].metrics.changed_frames.is_empty());
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);
    }

    // P1-06(b): Positive tolerance threshold semantics preserved (`delta=1` ignored by tol=2, caught by tol=0)
    {
        let mut b_tol2 = SyntheticShotBuilder::new("Delta1 tol2", 20, 200.0, 120.0, 200, 120, None);
        b_tol2.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                pixel_tolerance: Some(2),
                ..Default::default()
            }),
        );
        b_tol2.capture_with(100, &[], |app_ms, _| {
            let r = if app_ms == 0 { 100 } else { 101 };
            paint_scene(200, 120, [255, 255, 255, 255], box_px, [r, 100, 100, 255])
        });
        let t2 = b_tol2.publish_no_video(&tmp.path().join("delta1-tol2"));
        assert!(t2.manifest.regions[0].metrics.changed_frames.is_empty());
        assert_eq!(t2.manifest.review.status, ReviewStatus::NeedsReview);

        let mut b_tol0 = SyntheticShotBuilder::new("Delta1 tol0", 20, 200.0, 120.0, 200, 120, None);
        b_tol0.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                pixel_tolerance: Some(0),
                ..Default::default()
            }),
        );
        b_tol0.capture_with(100, &[], |app_ms, _| {
            let r = if app_ms == 0 { 100 } else { 101 };
            paint_scene(200, 120, [255, 255, 255, 255], box_px, [r, 100, 100, 255])
        });
        let t0 = b_tol0.publish_no_video(&tmp.path().join("delta1-tol0"));
        assert_eq!(t0.manifest.regions[0].metrics.changed_frames, vec![1]);
        assert_eq!(t0.manifest.review.status, ReviewStatus::Passed);
    }

    // P1-06(c): Empty `distinctFrom: []` rejected with ERR_NSH_REEL_INVALID_CHECKPOINT (never vacuous Passed!)
    {
        let mut b = SyntheticShotBuilder::new("Empty cp", 20, 200.0, 120.0, 200, 120, None);
        b.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "test".to_string(),
                    distinct_from: Vec::new(),
                    min_mean_delta: None,
                    min_changed_ratio: None,
                }],
                ..Default::default()
            }),
        );
        b.mark("test");
        b.capture_with(100, &[], |_, _| {
            paint_scene(200, 120, [255, 255, 255, 255], box_px, [45, 127, 249, 255])
        });
        let err = b
            .publish_with(
                &tmp.path().join("empty-cp"),
                "ffmpeg",
                true,
                test_env_seed("v1"),
            )
            .unwrap_err();
        match err {
            ReelError::RecordingFault(info) => {
                assert_eq!(
                    info.code.as_deref(),
                    Some("ERR_NSH_REEL_INVALID_CHECKPOINT")
                );
            }
            other => panic!("expected RecordingFault for empty distinctFrom, got: {other:?}"),
        }
    }
}

#[test]
fn r1_p2_01_p2_03_p2_04_fractional_ms_key_frame_neighbors_and_marker_event_time() {
    let tmp = TempDir::new().unwrap();

    // P2-01: Fractional ms rejected in wire protocol while integer 0 offset remains valid
    let run_id = "frac1";
    let bad_frac = format!(
        "__NSH_REEL_EVT_{run_id}__{{\"seq\":0,\"type\":\"advance\",\"durationMs\":50.1,\"rawAppStartMs\":0,\"rawAppEndMs\":50.1,\"reelMs\":0,\"isWarmup\":true}}__END_NSH_REEL_EVT__"
    );
    assert!(extract_wire_events(&bad_frac, run_id).is_err());

    let ok_zero_extra = format!(
        "__NSH_REEL_EVT_{run_id}__{{\"seq\":0,\"type\":\"segment\",\"kind\":\"capture\",\"durationMs\":84,\"extraSamplesMs\":[0],\"reelStartMs\":116,\"reelEndMs\":200,\"rawAppStartMs\":116,\"rawAppEndMs\":200,\"appStartMs\":16,\"appEndMs\":100,\"points\":[]}}__END_NSH_REEL_EVT__"
    );
    assert!(extract_wire_events(&ok_zero_extra, run_id).is_ok());

    // P2-03 & P2-04: Standard 53-frame Before Take (finding at frame 26)
    let box_pt = RectF64 {
        x: 40.0,
        y: 120.0,
        width: 300.0,
        height: 180.0,
    };
    let box_px = PixelRect {
        x: 40,
        y: 120,
        width: 300,
        height: 180,
    };
    let btn_pt = RectF64 {
        x: 120.0,
        y: 330.0,
        width: 150.0,
        height: 40.0,
    };

    let before_dir = tmp.path().join("before-53");
    let mut b = SyntheticShotBuilder::new("Before 53", 20, 390.0, 418.0, 390, 418, Some(false));
    b.advance(100);
    b.watch(
        "landscape",
        "id:landscape",
        box_pt,
        None,
        Some(MotionExpectations {
            checkpoints: vec![DistinctCheckpoint {
                at: "midpoint".to_string(),
                distinct_from: vec!["before:id:toggle".to_string(), "end".to_string()],
                min_mean_delta: Some(6.0),
                min_changed_ratio: Some(0.02),
            }],
            ..Default::default()
        }),
    );
    let paint_snap = |_: u64, since: Option<i64>| -> RgbaImage {
        let color = if since.is_none() {
            [220, 230, 245, 255]
        } else {
            [45, 50, 65, 255] // Instant jump at +0 ms -> identical from frame 10..=52!
        };
        paint_scene(390, 418, [248, 245, 237, 255], box_px, color)
    };
    b.hold_with(500, paint_snap);
    b.press("id:toggle", btn_pt);
    b.capture_with(800, &[16], paint_snap);
    b.mark("midpoint");
    b.capture_with(850, &[], paint_snap);
    b.hold_with(500, paint_snap);

    let take = b.publish_no_video(&before_dir);
    assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);

    // P2-03: Key frames MUST include 25, 26, 27 alongside 0, 9, 10, 52 in ascending order!
    let kf_indices: Vec<Option<usize>> = take
        .manifest
        .review
        .key_frames
        .iter()
        .map(|k| k.frame_index)
        .collect();
    assert_eq!(
        kf_indices,
        vec![
            Some(0),
            Some(9),
            Some(10),
            Some(25),
            Some(26),
            Some(27),
            Some(52)
        ]
    );
    let kf26 = take
        .manifest
        .review
        .key_frames
        .iter()
        .find(|k| k.frame_index == Some(26))
        .unwrap();
    assert!(kf26.caption.contains("Finding:") && kf26.caption.contains("Mark: midpoint"));

    // Offline reopen produces identical key frames and renders sheet cleanly
    let reopened = Take::load(&before_dir).unwrap();
    let reopened_indices: Vec<Option<usize>> = reopened
        .manifest
        .review
        .key_frames
        .iter()
        .map(|k| k.frame_index)
        .collect();
    assert_eq!(
        reopened_indices,
        vec![
            Some(0),
            Some(9),
            Some(10),
            Some(25),
            Some(26),
            Some(27),
            Some(52)
        ]
    );
    let extra_sheet = tmp.path().join("before-sheet.png");
    reopened.render_review_sheet(&extra_sheet).unwrap();
    assert!(extra_sheet.is_file());

    // P2-04: On frames 26 (+800 ms) and 33 (+1150 ms), top-left marker pill MUST remain
    // identical (`midpoint +800 ms`), while bottom-right playback chip updates (`#26 +800 ms` -> `#33 +1150 ms`)!
    let ann_opts = ExportOptions {
        annotate: true,
        ..Default::default()
    };
    let f26 = render_export_frame(&reopened, 26, &ann_opts).unwrap();
    let f33 = render_export_frame(&reopened, 33, &ann_opts).unwrap();
    let top_left = PixelRect {
        x: 0,
        y: 0,
        width: 220,
        height: 60,
    };
    let bottom_right = PixelRect {
        x: 390 - 170,
        y: 418 - 50,
        width: 170,
        height: 50,
    };
    let tl_26 = render::crop_region(&f26, top_left).unwrap();
    let tl_33 = render::crop_region(&f33, top_left).unwrap();
    assert_eq!(
        tl_26.as_raw(),
        tl_33.as_raw(),
        "marker badge at frame 33 must stay 'midpoint +800 ms' rather than advancing to +1150 ms"
    );

    let br_26 = render::crop_region(&f26, bottom_right).unwrap();
    let br_33 = render::crop_region(&f33, bottom_right).unwrap();
    assert_ne!(
        br_26.as_raw(),
        br_33.as_raw(),
        "independent playback time chip must advance between frame 26 (+800 ms) and frame 33 (+1150 ms)"
    );
}

#[cfg(windows)]
#[test]
fn r1_p2_02_ctrl_break_process_group_cleanup() {
    use std::os::windows::process::CommandExt;
    use std::time::{Duration, Instant};

    let tmp = TempDir::new().unwrap();
    let app_dir = tmp.path().join("break-app");
    let nsh_dir = app_dir.join(".nsh");
    std::fs::create_dir_all(&nsh_dir).unwrap();
    std::fs::write(app_dir.join("nsh.json"), "{\"entry\":\"./App.tsx\"}\n").unwrap();
    std::fs::write(app_dir.join("App.tsx"), "export {};\n").unwrap();
    let script_path = app_dir.join("break.reel.ts");
    std::fs::write(
        &script_path,
        "defineShot('Break', { entry: './App.tsx' }, async ({ shot }) => { await shot.hold(50); });\n",
    )
    .unwrap();

    // Sentinel files that MUST NOT be deleted when this recording is cancelled!
    let sentinel_nsh = nsh_dir.join("keep-existing.txt");
    std::fs::write(&sentinel_nsh, "preserve").unwrap();
    let out_parent = tmp.path().join("out");
    let sibling_published = out_parent.join("already-published");
    std::fs::create_dir_all(&sibling_published).unwrap();
    std::fs::write(sibling_published.join("take.json"), "{}").unwrap();

    // Create a seed PNG and a fake `nsh.cmd` that writes `sample-0000.png` into the staging
    // directory, creates `.nsh/test/<entry>.run.js`, and blocks in a child `ping` process.
    let seed_png = tmp.path().join("seed.png");
    RgbaImage::from_pixel(32, 32, Rgba([40, 120, 220, 255]))
        .save(&seed_png)
        .unwrap();

    let fake_nsh = tmp.path().join("fake-nsh.cmd");
    let ps_helper = tmp.path().join("fake-nsh.ps1");
    std::fs::write(
        &ps_helper,
        format!(
            "param([string]$arg0, [string]$testRel)\n\
             if ($arg0 -eq '--version') {{ Write-Output 'nsh 0.11.1 (fake)'; exit 0 }}\n\
             $content = Get-Content -LiteralPath $testRel -Raw\n\
             if ($content -match '\"stagingFramesDir\":\\s*\"([^\"]+)\"') {{\n\
               $framesDir = $Matches[1]\n\
               New-Item -ItemType Directory -Force -Path $framesDir | Out-Null\n\
               Copy-Item -LiteralPath '{}' -Destination (Join-Path $framesDir 'sample-0000.png')\n\
             }}\n\
             $leaf = Split-Path $testRel -Leaf\n\
             New-Item -ItemType Directory -Force -Path '.nsh/test' | Out-Null\n\
             Set-Content -LiteralPath (\".nsh/test/$leaf.run.js\") -Value '// bundled'\n\
             & ping.exe -n 30 127.0.0.1 | Out-Null\n",
            seed_png.display()
        ),
    )
    .unwrap();
    std::fs::write(
        &fake_nsh,
        format!(
            "@echo off\r\npowershell.exe -NoProfile -ExecutionPolicy Bypass -File \"{}\" %1 %2\r\n",
            ps_helper.display()
        ),
    )
    .unwrap();

    let reel_exe = env!("CARGO_BIN_EXE_nsh-reel");
    let cancel_out = out_parent.join("cancel");

    let child = Command::new(reel_exe)
        .args([
            "record",
            &script_path.to_string_lossy(),
            "--nsh",
            &fake_nsh.to_string_lossy(),
            "--out",
            &cancel_out.to_string_lossy(),
            "--no-video",
        ])
        .creation_flags(nsh_reel::win32::CREATE_NEW_PROCESS_GROUP_FLAG)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn nsh-reel in new process group");

    let group_id = child.id();

    // Wait until staging PNG and `.nsh/test/*.run.js` have materialized on disk.
    let wait_start = Instant::now();
    let mut saw_staging_png = false;
    while wait_start.elapsed() < Duration::from_secs(10) {
        if let Ok(entries) = std::fs::read_dir(&out_parent) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with(".cancel.staging-")
                    && e.path().join("frames/sample-0000.png").is_file()
                    && nsh_dir.join("test").is_dir()
                {
                    saw_staging_png = true;
                    break;
                }
            }
        }
        if saw_staging_png {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        saw_staging_png,
        "staging sample-0000.png did not appear before CTRL_BREAK_EVENT"
    );

    // Send CTRL_BREAK_EVENT ONLY to the newly created process group!
    nsh_reel::win32::send_ctrl_break_to_group(group_id).expect("send CTRL_BREAK_EVENT");

    let output = child
        .wait_with_output()
        .expect("wait for cancelled nsh-reel");
    assert!(
        !output.status.success(),
        "cancelled nsh-reel must exit non-zero"
    );

    // Verify zero descendant processes remain under `group_id`
    assert!(
        nsh_reel::win32::observe_descendant_processes(group_id).is_empty(),
        "all child/grandchild processes must be terminated"
    );

    // Verify temporary `.nsh/reel-*`, `.nsh/test`, staging dir, and `--out` were all cleaned up!
    assert!(!cancel_out.exists(), "partial --out must not be published");
    for entry in std::fs::read_dir(&out_parent).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".cancel.staging-"),
            "leftover staging directory was not cleaned up: {name}"
        );
    }
    for entry in std::fs::read_dir(&nsh_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with("reel-"),
            "leftover .nsh temp entry was not cleaned up: {name}"
        );
    }
    assert!(
        !nsh_dir.join("test").exists(),
        "empty .nsh/test directory should be pruned after removing .run.js"
    );

    // Verify pre-existing files and sibling Takes remain completely intact!
    assert_eq!(std::fs::read_to_string(&sentinel_nsh).unwrap(), "preserve");
    assert!(sibling_published.join("take.json").is_file());
}

// ---------------------------------------------------------------------------
// 8. Round-2 Acceptance Regression Tests (R2-P1-01..06, R2-P2-01..03, R2-WIN-01)
// ---------------------------------------------------------------------------

#[test]
fn r2_p1_01_high_fps_fractional_grid_starts_and_segment_invariance() {
    let tmp = TempDir::new().unwrap();
    let box_px = PixelRect {
        x: 10,
        y: 10,
        width: 60,
        height: 40,
    };

    // 1. 30 fps capture(67): exact grid starts 0, 33.333, 66.667 ms; clock reel_ms 0, 33, 66 (< 67).
    {
        let mut b = SyntheticShotBuilder::new("fps30", 30, 120.0, 90.0, 120, 90, None);
        b.capture_with(67, &[], |app_ms, _| {
            let v = (40 + app_ms * 2).min(255) as u8;
            paint_scene(120, 90, [255, 255, 255, 255], box_px, [v, 100, 220, 255])
        });
        let out_dir = tmp.path().join("fps30");
        let take = b.publish_no_video(&out_dir);
        let m = &take.manifest;
        assert_eq!(m.shot.fps, 30);
        assert_eq!(m.shot.scripted_duration_ms, 67);
        assert_eq!(m.shot.frame_count, 3);
        assert!((m.shot.encoded_duration_ms - 100.0).abs() < 1e-6);
        assert_eq!(
            m.samples.iter().map(|s| s.reel_ms).collect::<Vec<_>>(),
            vec![0, 33, 66]
        );
        assert_eq!(
            m.samples
                .iter()
                .map(|s| s.grid_start_num_ms)
                .collect::<Vec<_>>(),
            vec![Some(0), Some(1000), Some(2000)]
        );
        assert_eq!(
            m.frames.iter().map(|f| f.start_num_ms).collect::<Vec<_>>(),
            vec![0, 1000, 2000]
        );
        assert!(m.samples.iter().all(|s| s.reel_ms < 67));

        // Offline reopen & FFmpeg export succeed and FFprobe confirms 3 frames @ 30 fps.
        let reopened = Take::load(&out_dir).expect("reopen fps30");
        assert_eq!(reopened.manifest.shot.frame_count, 3);
        let mp4 = tmp.path().join("fps30.mp4");
        export_take(&out_dir, &mp4, &ExportOptions::default()).expect("export fps30 mp4");
        let probe = ffprobe_summary(&mp4);
        assert_eq!(probe["streams"][0]["nb_read_frames"].as_str().unwrap(), "3");
        assert_eq!(
            probe["streams"][0]["avg_frame_rate"].as_str().unwrap(),
            "30/1"
        );
    }

    // 2. Split invariance at 30 fps: capture(67) + capture(33) samples frame #2 at exact same 66 ms as capture(100).
    {
        let mut b_split = SyntheticShotBuilder::new("fps30-split", 30, 120.0, 90.0, 120, 90, None);
        b_split.capture_with(67, &[], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [app_ms as u8, 80, 180, 255],
            )
        });
        b_split.capture_with(33, &[], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [app_ms as u8, 80, 180, 255],
            )
        });
        let split_take = b_split.publish_no_video(&tmp.path().join("fps30-split"));

        let mut b_whole = SyntheticShotBuilder::new("fps30-whole", 30, 120.0, 90.0, 120, 90, None);
        b_whole.capture_with(100, &[], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [app_ms as u8, 80, 180, 255],
            )
        });
        let whole_take = b_whole.publish_no_video(&tmp.path().join("fps30-whole"));

        assert_eq!(
            split_take
                .manifest
                .samples
                .iter()
                .map(|s| s.reel_ms)
                .collect::<Vec<_>>(),
            whole_take
                .manifest
                .samples
                .iter()
                .map(|s| s.reel_ms)
                .collect::<Vec<_>>()
        );
    }

    // 3. 60 fps capture(17): 2 frames at 0 and 16.667 ms; clock reel_ms [0, 16].
    {
        let mut b = SyntheticShotBuilder::new("fps60", 60, 120.0, 90.0, 120, 90, None);
        b.capture_with(17, &[], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [app_ms as u8 * 8, 90, 200, 255],
            )
        });
        let out_dir = tmp.path().join("fps60");
        let take = b.publish_no_video(&out_dir);
        assert_eq!(take.manifest.shot.frame_count, 2);
        assert_eq!(
            take.manifest
                .samples
                .iter()
                .map(|s| s.reel_ms)
                .collect::<Vec<_>>(),
            vec![0, 16]
        );
        Take::load(&out_dir).expect("reopen fps60");
    }

    // 4. 20 fps nonaligned: hold(21) -> capture(83, { samples: [0] }) -> hold(17) -> capture(46) = 167 ms, 4 frames.
    {
        let mut b = SyntheticShotBuilder::new("nonaligned", 20, 120.0, 90.0, 120, 90, None);
        b.hold_with(21, |_, _| {
            paint_scene(120, 90, [255, 255, 255, 255], box_px, [40, 100, 200, 255])
        });
        b.capture_with(83, &[0], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [(40 + app_ms) as u8, 100, 200, 255],
            )
        });
        b.hold_with(17, |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [(40 + app_ms) as u8, 100, 200, 255],
            )
        });
        b.capture_with(46, &[], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [(40 + app_ms) as u8, 100, 200, 255],
            )
        });
        let out_dir = tmp.path().join("nonaligned");
        let take = b.publish_no_video(&out_dir);
        assert_eq!(take.manifest.shot.scripted_duration_ms, 167);
        assert_eq!(take.manifest.shot.frame_count, 4);
        Take::load(&out_dir).expect("reopen nonaligned");
    }
}

#[test]
fn r2_p1_02_pre_warmup_marker_and_pre_publish_validation_atomicity() {
    let tmp = TempDir::new().unwrap();
    let box_pt = RectF64 {
        x: 10.0,
        y: 10.0,
        width: 60.0,
        height: 40.0,
    };
    let box_px = PixelRect {
        x: 10,
        y: 10,
        width: 60,
        height: 40,
    };

    // Case A (`init`): mark("startup") before advance(100) warmup + hold(50) -> 1 frame, NotChecked, reopens cleanly.
    {
        let mut b = SyntheticShotBuilder::new("init", 20, 120.0, 90.0, 120, 90, None);
        b.mark("startup");
        b.advance(100);
        b.hold_with(50, |_, _| {
            paint_scene(120, 90, [255, 255, 255, 255], box_px, [50, 120, 240, 255])
        });
        let out_dir = tmp.path().join("init");
        let take = b.publish_no_video(&out_dir);
        assert_eq!(take.manifest.shot.frame_count, 1);
        assert_eq!(take.manifest.shot.warmup_ms, 100);
        assert_eq!(take.manifest.markers[0].name, "startup");
        assert_eq!(take.manifest.markers[0].raw_app_ms, 0);
        assert_eq!(take.manifest.markers[0].app_ms, 0);
        assert_eq!(take.manifest.markers[0].reel_ms, 0);
        assert_eq!(take.manifest.markers[0].sample_id, None);
        assert_eq!(take.manifest.markers[0].frame_index, None);
        assert_eq!(take.manifest.review.status, ReviewStatus::NotChecked);
        Take::load(&out_dir).expect("reopen init");
    }

    // Case B: Explicitly checking pre-warmup marker must NOT borrow post-warmup sample #0 -> missing_evidence / NeedsReview.
    {
        let mut b = SyntheticShotBuilder::new("init-checked", 20, 120.0, 90.0, 120, 90, None);
        b.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "startup".to_string(),
                    distinct_from: vec!["end".to_string()],
                    min_mean_delta: Some(1.0),
                    min_changed_ratio: Some(0.01),
                }],
                ..Default::default()
            }),
        );
        b.mark("startup");
        b.advance(100);
        b.hold_with(50, |_, _| {
            paint_scene(120, 90, [255, 255, 255, 255], box_px, [50, 120, 240, 255])
        });
        let out_dir = tmp.path().join("init-checked");
        let take = b.publish_no_video(&out_dir);
        assert_eq!(take.manifest.markers[0].sample_id, None);
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);
        assert_eq!(take.manifest.review.findings[0].kind, "missing_evidence");
        Take::load(&out_dir).expect("reopen init-checked");
    }

    // Case C: Pre-publish validation failure must NEVER publish `out_dir`, must clean staging, and preserve siblings!
    {
        let out_parent = tmp.path().join("publish-guard");
        std::fs::create_dir_all(&out_parent).unwrap();
        let sibling = out_parent.join("existing-note.txt");
        std::fs::write(&sibling, "untouched").unwrap();

        let out_dir = out_parent.join("bad-take");
        let staging_dir = out_parent.join(".bad-take.staging-test");
        std::fs::create_dir_all(staging_dir.join("frames")).unwrap();

        // Build valid events for 2 samples, but write mismatched dimensions for sample #1 PNG so validation fails.
        let mut b = SyntheticShotBuilder::new("bad-png", 20, 120.0, 90.0, 120, 90, None);
        b.capture_with(100, &[], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [app_ms as u8, 120, 240, 255],
            )
        });
        let (events, images) = b.finish();
        images[0].1.save(staging_dir.join(&images[0].0)).unwrap();
        // Sample #1 has wrong dimensions (60x45 instead of 120x90) -> fails before publish!
        RgbaImage::from_pixel(60, 45, Rgba([10, 20, 30, 255]))
            .save(staging_dir.join(&images[1].0))
            .unwrap();

        let err = {
            let mut guard = StagingDirGuard::new(staging_dir.clone());
            publish_take_and_video_from_events(
                &staging_dir,
                &out_dir,
                &mut guard,
                &events,
                "examples/bad.reel.ts".to_string(),
                test_env_seed("v2"),
                "ffmpeg",
                true,
            )
            .unwrap_err()
        };
        assert!(matches!(err, ReelError::InvalidTake(_)));
        assert!(!out_dir.exists(), "invalid take must not be published");
        assert!(!staging_dir.exists(), "staging dir must be cleaned up");
        assert_eq!(std::fs::read_to_string(&sibling).unwrap(), "untouched");
    }
}

#[test]
fn r2_p1_03_builtin_and_authored_marker_disambiguation() {
    let tmp = TempDir::new().unwrap();
    let box_pt = RectF64 {
        x: 20.0,
        y: 20.0,
        width: 80.0,
        height: 40.0,
    };
    let box_px = PixelRect {
        x: 20,
        y: 20,
        width: 80,
        height: 40,
    };
    let btn_pt = RectF64 {
        x: 10.0,
        y: 80.0,
        width: 60.0,
        height: 24.0,
    };

    let build_end_case = |at_ref: &str, out: &Path| -> Take {
        let mut b = SyntheticShotBuilder::new("end-case", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: at_ref.to_string(),
                    distinct_from: vec!["start".to_string()],
                    min_mean_delta: Some(6.0),
                    min_changed_ratio: Some(0.02),
                }],
                ..Default::default()
            }),
        );
        b.press("id:start", btn_pt);
        b.capture_with(300, &[], |app_ms, _| {
            let v = (240u64.saturating_sub(app_ms / 2)) as u8;
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [v, v, 240, 255])
        });
        b.mark("end");
        b.publish_no_video(out)
    };

    // 1. Bare "end" when marker "end" exists -> ambiguous_evidence / NeedsReview (never borrows frame #5!)
    let bare_end = build_end_case("end", &tmp.path().join("bare-end"));
    assert_eq!(bare_end.manifest.review.status, ReviewStatus::NeedsReview);
    assert_eq!(
        bare_end.manifest.review.findings[0].kind,
        "ambiguous_evidence"
    );
    assert!(
        bare_end.manifest.review.findings[0]
            .message
            .contains("mark:end")
    );
    assert!(
        bare_end.manifest.review.findings[0]
            .message
            .contains("frame:end")
    );

    // 2. Explicit "mark:end" resolves authored marker at 300 ms -> missing_evidence / NeedsReview.
    let mark_end = build_end_case("mark:end", &tmp.path().join("mark-end"));
    assert_eq!(mark_end.manifest.review.status, ReviewStatus::NeedsReview);
    assert_eq!(
        mark_end.manifest.review.findings[0].kind,
        "missing_evidence"
    );

    // 3. Explicit "frame:end" resolves final output frame #5 -> Passed.
    let frame_end = build_end_case("frame:end", &tmp.path().join("frame-end"));
    assert_eq!(frame_end.manifest.review.status, ReviewStatus::Passed);

    // 4. Symmetric test for `start` collision in `distinctFrom` and explicit `mark:start` / `frame:start`.
    let build_start_case = |target_ref: &str, out: &Path| -> Take {
        let mut b = SyntheticShotBuilder::new("start-case", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "mid".to_string(),
                    distinct_from: vec![target_ref.to_string()],
                    min_mean_delta: Some(6.0),
                    min_changed_ratio: Some(0.02),
                }],
                ..Default::default()
            }),
        );
        b.mark("start");
        b.advance(100);
        b.hold_with(50, |_, _| {
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [240, 240, 240, 255])
        });
        b.press("id:start", btn_pt);
        b.capture_with(50, &[], |_, _| {
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [60, 100, 220, 255])
        });
        b.mark("mid");
        b.hold_with(50, |_, _| {
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [60, 100, 220, 255])
        });
        b.publish_no_video(out)
    };

    let bare_start = build_start_case("start", &tmp.path().join("bare-start"));
    assert_eq!(bare_start.manifest.review.status, ReviewStatus::NeedsReview);
    assert_eq!(
        bare_start.manifest.review.findings[0].kind,
        "ambiguous_evidence"
    );
    assert!(
        bare_start.manifest.review.findings[0]
            .message
            .contains("mark:start")
    );

    let mark_start = build_start_case("mark:start", &tmp.path().join("mark-start"));
    assert_eq!(mark_start.manifest.review.status, ReviewStatus::NeedsReview);
    assert_eq!(
        mark_start.manifest.review.findings[0].kind,
        "missing_evidence"
    );

    let frame_start = build_start_case("frame:start", &tmp.path().join("frame-start"));
    assert_eq!(frame_start.manifest.review.status, ReviewStatus::Passed);
}

#[test]
fn r2_p1_04_and_p1_05_tamper_rejection_and_v1_backward_compatibility() {
    let tmp = TempDir::new().unwrap();
    let box_pt = RectF64 {
        x: 20.0,
        y: 60.0,
        width: 140.0,
        height: 80.0,
    };
    let box_px = PixelRect {
        x: 20,
        y: 60,
        width: 140,
        height: 80,
    };
    let btn_pt = RectF64 {
        x: 30.0,
        y: 150.0,
        width: 100.0,
        height: 30.0,
    };

    let build_filter = |out: &Path, instant_jump: bool| -> Take {
        let mut b = SyntheticShotBuilder::new("Filter", 20, 200.0, 200.0, 200, 200, Some(false));
        b.advance(100);
        b.watch(
            "landscape",
            "id:landscape",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "midpoint".to_string(),
                    distinct_from: vec!["before:id:toggle".to_string(), "end".to_string()],
                    min_mean_delta: Some(6.0),
                    min_changed_ratio: Some(0.02),
                }],
                ..Default::default()
            }),
        );
        let paint = |_: u64, since: Option<i64>| -> RgbaImage {
            let p = match since {
                None => 0.0,
                Some(_) if instant_jump => 1.0,
                Some(ms) => (ms.max(0) as f64 / 1600.0).min(1.0),
            };
            let c = (230.0 - 180.0 * p).round() as u8;
            paint_scene(200, 200, [255, 255, 255, 255], box_px, [c, c, 240, 255])
        };
        b.hold_with(500, paint);
        b.press("id:toggle", btn_pt);
        b.capture_with(800, &[16], paint);
        b.mark("midpoint");
        b.capture_with(850, &[], paint);
        b.hold_with(500, paint);
        b.publish_no_video(out)
    };

    let before_dir = tmp.path().join("before");
    let after_dir = tmp.path().join("after");
    build_filter(&before_dir, true);
    build_filter(&after_dir, false);

    let copy_take = |src: &Path, dst: &Path| {
        std::fs::create_dir_all(dst.join("frames")).unwrap();
        std::fs::copy(src.join("take.json"), dst.join("take.json")).unwrap();
        std::fs::copy(src.join("review.png"), dst.join("review.png")).unwrap();
        for entry in std::fs::read_dir(src.join("frames")).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), dst.join("frames").join(entry.file_name())).unwrap();
        }
    };

    // --- R2-P1-04: samecheck, wrongseq, extra-grid all rejected by review, export, and compare! ---
    for case in ["samecheck", "wrongseq", "extra-grid"] {
        let dir = tmp.path().join(case);
        copy_take(&after_dir, &dir);
        let file = dir.join("take.json");
        let mut val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        match case {
            "samecheck" => {
                let at_sid = val["review"]["checks"][0]["observed"]["at_sample_id"].clone();
                val["review"]["checks"][0]["observed"]["target_sample_id"] = at_sid;
            }
            "wrongseq" => {
                val["markers"][0]["seq"] = json!(1);
            }
            "extra-grid" => {
                val["samples"][2]["kind"] = json!("grid");
            }
            _ => unreachable!(),
        }
        std::fs::write(&file, serde_json::to_string_pretty(&val).unwrap()).unwrap();

        assert!(
            matches!(Take::load(&dir), Err(ReelError::InvalidTake(_))),
            "{case}: review must reject tampered take"
        );
        let exp_out = tmp.path().join(format!("{case}.mp4"));
        assert!(
            matches!(
                export_take(&dir, &exp_out, &ExportOptions::default()),
                Err(ReelError::InvalidTake(_))
            ),
            "{case}: export must reject tampered take"
        );
        assert!(!exp_out.exists());

        let cmp_out = tmp.path().join(format!("{case}-pair.mp4"));
        assert!(
            matches!(
                compare_takes(&before_dir, &dir, &cmp_out, &CompareOptions::default()),
                Err(ReelError::InvalidTake(_))
            ),
            "{case}: compare must reject tampered take"
        );
        assert!(!cmp_out.exists());
    }

    // --- R2-P1-05(a): Legacy R1 v1 Take (no seq, no marker anchor/sample_id) opens, exports, compares untouched ---
    let legacy_v1 = tmp.path().join("moved 中文/legacy-v1-after");
    copy_take(&after_dir, &legacy_v1);
    {
        let file = legacy_v1.join("take.json");
        let mut val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        val["format_version"] = json!(1);
        for s in val["samples"].as_array_mut().unwrap() {
            let obj = s.as_object_mut().unwrap();
            obj.remove("seq");
            obj.remove("grid_start_num_ms");
        }
        for a in val["actions"].as_array_mut().unwrap() {
            a.as_object_mut().unwrap().remove("seq");
        }
        for m in val["markers"].as_array_mut().unwrap() {
            let obj = m.as_object_mut().unwrap();
            obj.remove("seq");
            obj.remove("anchor_action_id");
            obj.remove("since_anchor_ms");
            obj.remove("sample_id");
        }
        std::fs::write(&file, serde_json::to_string_pretty(&val).unwrap()).unwrap();
    }
    let legacy_sha_before = sha256_file(&legacy_v1.join("take.json")).unwrap();
    let loaded_legacy = Take::load(&legacy_v1).expect("legacy R1 v1 must reopen cleanly");
    assert_eq!(loaded_legacy.manifest.markers[0].frame_index, Some(26));
    assert_eq!(loaded_legacy.manifest.review.status, ReviewStatus::Passed);
    let legacy_mp4 = tmp.path().join("legacy-v1.mp4");
    export_take(&legacy_v1, &legacy_mp4, &ExportOptions::default()).expect("export legacy v1");
    let legacy_pair = tmp.path().join("legacy-v1-pair.mp4");
    compare_takes(
        &before_dir,
        &legacy_v1,
        &legacy_pair,
        &CompareOptions::default(),
    )
    .expect("compare new before with legacy v1 after");
    assert_eq!(
        sha256_file(&legacy_v1.join("take.json")).unwrap(),
        legacy_sha_before,
        "opening/exporting legacy v1 must never rewrite take.json"
    );

    // --- R2-P1-05(b): Newer R2 v1 Take (format_version=1 WITH seq & marker fields) works AND rejects P1-04 tampering ---
    let newer_v1 = tmp.path().join("newer-v1-after");
    copy_take(&after_dir, &newer_v1);
    {
        let file = newer_v1.join("take.json");
        let mut val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        val["format_version"] = json!(1);
        for s in val["samples"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("grid_start_num_ms");
        }
        std::fs::write(&file, serde_json::to_string_pretty(&val).unwrap()).unwrap();
    }
    Take::load(&newer_v1).expect("newer R2 v1 must reopen cleanly");

    // Deleting ONLY marker seq in a newer R2 v1 must NOT fall back to legacy mode!
    let partial_seq_v1 = tmp.path().join("partial-seq-v1");
    copy_take(&newer_v1, &partial_seq_v1);
    {
        let file = partial_seq_v1.join("take.json");
        let mut val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        val["markers"][0].as_object_mut().unwrap().remove("seq");
        std::fs::write(&file, serde_json::to_string_pretty(&val).unwrap()).unwrap();
    }
    assert!(matches!(
        Take::load(&partial_seq_v1),
        Err(ReelError::InvalidTake(_))
    ));

    // --- R2-P1-05(c): Legacy R1 v1 that mislinked +16 ms marker to +50 ms frame MUST still be rejected! ---
    let broken_legacy = tmp.path().join("broken-legacy-v1");
    copy_take(&legacy_v1, &broken_legacy);
    {
        let file = broken_legacy.join("take.json");
        let mut val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        // Marker claims 516 ms (+16 ms) while pointing to frame #11 (550 ms, +50 ms)!
        val["markers"][0]["raw_app_ms"] = json!(116);
        val["markers"][0]["app_ms"] = json!(16);
        val["markers"][0]["reel_ms"] = json!(516);
        val["markers"][0]["frame_index"] = json!(11);
        std::fs::write(&file, serde_json::to_string_pretty(&val).unwrap()).unwrap();
    }
    assert!(matches!(
        Take::load(&broken_legacy),
        Err(ReelError::InvalidTake(_))
    ));

    // --- R2-P1-05(d): Unknown format_version rejected with explicit diagnostic ---
    let future_v = tmp.path().join("future-v99");
    copy_take(&after_dir, &future_v);
    {
        let file = future_v.join("take.json");
        let mut val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        val["format_version"] = json!(99);
        std::fs::write(&file, serde_json::to_string_pretty(&val).unwrap()).unwrap();
    }
    let err = Take::load(&future_v).unwrap_err();
    assert!(matches!(err, ReelError::InvalidTake(_)));
    assert!(err.to_string().contains("format_version 99"));
}

#[test]
fn r2_p2_01_observation_only_watch_preserves_pixel_tolerance_and_change_ratio() {
    let tmp = TempDir::new().unwrap();
    let box_pt = RectF64 {
        x: 20.0,
        y: 20.0,
        width: 80.0,
        height: 40.0,
    };
    let box_px = PixelRect {
        x: 20,
        y: 20,
        width: 80,
        height: 40,
    };
    let btn_pt = RectF64 {
        x: 10.0,
        y: 80.0,
        width: 60.0,
        height: 24.0,
    };

    // Combined observe (pixelTolerance: 255) + require (pixelTolerance: 255, mustChange: true)
    {
        let mut b = SyntheticShotBuilder::new("tol", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "observe",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                pixel_tolerance: Some(255),
                ..Default::default()
            }),
        );
        b.watch(
            "require",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                pixel_tolerance: Some(255),
                ..Default::default()
            }),
        );
        let paint = |_: u64, since: Option<i64>| -> RgbaImage {
            let p = since
                .map(|ms| (ms as f64 / 300.0).clamp(0.0, 1.0))
                .unwrap_or(0.0);
            let r = (255.0 - 210.0 * p).round() as u8;
            let g = (255.0 - 128.0 * p).round() as u8;
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [r, g, 250, 255])
        };
        b.hold_with(100, paint);
        b.press("id:start", btn_pt);
        b.capture_with(300, &[], paint);
        b.hold_with(200, paint);

        let take = b.publish_no_video(&tmp.path().join("tol-both"));
        assert!(take.manifest.regions[0].metrics.changed_frames.is_empty());
        assert!(take.manifest.regions[1].metrics.changed_frames.is_empty());
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);
    }

    // Observation-only watch with pixelTolerance: 255 and high regionChangeRatio -> 0 changes, NotChecked!
    {
        let mut b = SyntheticShotBuilder::new("tol-obs", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "observe-tol",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                pixel_tolerance: Some(255),
                ..Default::default()
            }),
        );
        b.watch(
            "observe-ratio",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                region_change_ratio: Some(0.95),
                ..Default::default()
            }),
        );
        b.capture_with(100, &[], |app_ms, _| {
            let mut img = paint_scene(160, 120, [255, 255, 255, 255], box_px, [200, 200, 200, 255]);
            if app_ms > 0 {
                // Change only 10% of pixels in box_px (delta = 100 < 255, ratio = 0.10 < 0.95)
                for y in 20..24 {
                    for x in 20..100 {
                        img.put_pixel(x, y, Rgba([100, 100, 100, 255]));
                    }
                }
            }
            img
        });
        let take = b.publish_no_video(&tmp.path().join("tol-obs"));
        assert!(take.manifest.regions[0].metrics.changed_frames.is_empty());
        assert!(take.manifest.regions[1].metrics.changed_frames.is_empty());
        assert_eq!(take.manifest.review.status, ReviewStatus::NotChecked);
    }
}

#[test]
fn r2_p2_02_and_p2_03_all_finding_neighbors_and_interframe_sample_cards() {
    let tmp = TempDir::new().unwrap();
    let box_pt = RectF64 {
        x: 20.0,
        y: 20.0,
        width: 80.0,
        height: 40.0,
    };
    let box_px = PixelRect {
        x: 20,
        y: 20,
        width: 80,
        height: 40,
    };
    let btn_pt = RectF64 {
        x: 10.0,
        y: 80.0,
        width: 60.0,
        height: 24.0,
    };

    // R2-P2-02 (`many`): 4 findings at frames #1, #4, #7, #10 -> union of neighbors + Final = ALL 13 frames #0..=12!
    {
        let names = ["m1", "m4", "m7", "m10"];
        let mut b = SyntheticShotBuilder::new("many", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: names
                    .iter()
                    .map(|at| DistinctCheckpoint {
                        at: (*at).to_string(),
                        distinct_from: vec!["start".to_string()],
                        min_mean_delta: Some(6.0),
                        min_changed_ratio: Some(0.02),
                    })
                    .collect(),
                ..Default::default()
            }),
        );
        let static_paint = |_: u64, _: Option<i64>| -> RgbaImage {
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [45, 127, 249, 255])
        };
        b.capture_with(50, &[], static_paint);
        for name in names {
            b.mark(name);
            b.capture_with(150, &[], static_paint);
        }

        let dir = tmp.path().join("many");
        let take = b.publish_no_video(&dir);
        assert_eq!(take.manifest.shot.frame_count, 13);
        let expected: Vec<Option<usize>> = (0..=12).map(Some).collect();
        let actual: Vec<Option<usize>> = take
            .manifest
            .review
            .key_frames
            .iter()
            .map(|kf| kf.frame_index)
            .collect();
        assert_eq!(
            actual, expected,
            "all 13 frames (#0..=12) including #11 must be retained"
        );
        let reopened = Take::load(&dir).expect("reopen many");
        assert_eq!(reopened.manifest.review.key_frames.len(), 13);
    }

    // R2-P2-03 (`early`): inter-frame sample #2 (+16 ms, 116 ms reel) gets its own card with frame_index=None!
    {
        let mut b = SyntheticShotBuilder::new("审片 early", 20, 160.0, 120.0, 160, 120, None);
        b.advance(100);
        b.watch(
            "landscape",
            "id:landscape",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "早期".to_string(),
                    distinct_from: vec!["before:id:toggle".to_string()],
                    min_mean_delta: Some(2.0),
                    min_changed_ratio: Some(0.02),
                }],
                ..Default::default()
            }),
        );
        // Use distinctive colors: baseline/0ms=(200,200,200), +16ms sample #2=(199,200,200) (mean delta 0.33 < 2),
        // +50ms sample #3=(20,220,40) (bright green!).
        let paint_early = |_: u64, since: Option<i64>| -> RgbaImage {
            let col = match since {
                None | Some(0) => [200, 200, 200, 255],
                Some(16) => [199, 200, 200, 255],
                Some(_) => [20, 220, 40, 255],
            };
            paint_scene(160, 120, [255, 255, 255, 255], box_px, col)
        };
        b.hold_with(100, paint_early);
        b.press("id:toggle", btn_pt);
        b.capture_with(16, &[], paint_early);
        b.mark("早期");
        b.capture_with(84, &[0], paint_early);

        let dir = tmp.path().join("early-sheet");
        let take = b.publish_no_video(&dir);
        assert_eq!(
            take.manifest.shot.frame_count, 4,
            "must NOT add an output frame"
        );
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);

        let kfs = &take.manifest.review.key_frames;
        assert_eq!(
            kfs.len(),
            5,
            "frames 0, 1, 2, inter-frame sample #2, and frame 3"
        );
        let extra_kf = &kfs[3];
        assert_eq!(extra_kf.frame_index, None);
        assert_eq!(extra_kf.sample_id, 2);
        assert_eq!(extra_kf.reel_ms, 116.0);
        assert_eq!(extra_kf.app_ms, 16);
        assert_eq!(extra_kf.since_last_action_ms, Some(16));
        assert!(extra_kf.caption.contains("早期"));
        assert!(extra_kf.caption.contains("Finding:"));

        // Reopen offline and re-render sheet cleanly.
        let reopened = Take::load(&dir).expect("reopen early");
        assert_eq!(reopened.manifest.review.key_frames.len(), 5);
        assert_eq!(reopened.manifest.review.key_frames[3].frame_index, None);
        assert_eq!(reopened.manifest.review.key_frames[3].sample_id, 2);
        let sheet2 = tmp.path().join("early-reopened.png");
        reopened
            .render_review_sheet(&sheet2)
            .expect("re-render early sheet");
        assert!(sheet2.is_file());
    }
}

#[test]
fn r2_win_01_process_identity_verification_refuses_mismatched_pid() {
    use nsh_reel::win32::{ProcessIdentity, should_terminate_by_identity};

    let expected = ProcessIdentity {
        pid: 4242,
        creation_time_100ns: 133_800_000_000_000_000,
        image_path: Some(PathBuf::from(r"D:\nsh\target\debug\nsh-windows-host.exe")),
    };

    // 1. Reused PID with different creation time -> MUST NOT terminate!
    let reused_pid = ProcessIdentity {
        pid: 4242,
        creation_time_100ns: 133_800_000_050_000_000,
        image_path: Some(PathBuf::from(r"C:\Windows\System32\notepad.exe")),
    };
    assert!(!should_terminate_by_identity(
        &expected,
        Some(&reused_pid),
        false,
        None
    ));

    // 2. Same PID and creation time, but different image path -> MUST NOT terminate!
    let wrong_image = ProcessIdentity {
        pid: 4242,
        creation_time_100ns: expected.creation_time_100ns,
        image_path: Some(PathBuf::from(r"C:\Other\other.exe")),
    };
    assert!(!should_terminate_by_identity(
        &expected,
        Some(&wrong_image),
        false,
        None
    ));

    // 3. Unverifiable live identity (`None`) -> MUST NOT terminate!
    assert!(!should_terminate_by_identity(&expected, None, false, None));

    // 4. When Job Object is active, process NOT in Job -> MUST NOT terminate even if identity matches!
    assert!(!should_terminate_by_identity(
        &expected,
        Some(&expected),
        true,
        Some(false)
    ));
    assert!(!should_terminate_by_identity(
        &expected,
        Some(&expected),
        true,
        None
    ));
    assert!(should_terminate_by_identity(
        &expected,
        Some(&expected),
        true,
        Some(true)
    ));

    // 5. Fallback without Job: exact PID + creation_time + image_path match -> allowed!
    assert!(should_terminate_by_identity(
        &expected,
        Some(&expected),
        false,
        None
    ));

    // 6. On Windows, verify live Win32 guard against our own benign spawned child:
    // passing the child's exact PID with a DIFFERENT creation time or image path MUST NOT kill it!
    #[cfg(windows)]
    {
        let mut child = Command::new("ping")
            .args(["-n", "20", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn benign child");
        let real_id = nsh_reel::win32::query_child_identity(&child)
            .expect("query real child ProcessIdentity");

        let stale_ctime = ProcessIdentity {
            pid: real_id.pid,
            creation_time_100ns: real_id.creation_time_100ns.saturating_sub(10_000_000),
            image_path: real_id.image_path.clone(),
        };
        assert!(
            !nsh_reel::win32::terminate_pid_if_identity_matches(&stale_ctime, None),
            "must refuse to terminate process when creation_time differs"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "child must remain alive after mismatched creation_time check"
        );

        let wrong_path = ProcessIdentity {
            pid: real_id.pid,
            creation_time_100ns: real_id.creation_time_100ns,
            image_path: Some(PathBuf::from(r"C:\nonexistent\different.exe")),
        };
        assert!(
            !nsh_reel::win32::terminate_pid_if_identity_matches(&wrong_path, None),
            "must refuse to terminate process when image_path differs"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "child must remain alive after mismatched image_path check"
        );

        let _ = child.kill();
        let _ = child.wait();
    }
}

// ---------------------------------------------------------------------------
// 9. Round-3 Acceptance Regression Tests (R3-P1-01..02, R3-P2-01..03, R3-WIN-01, Staging Gate)
// ---------------------------------------------------------------------------

#[test]
fn r4_checkpoint_verdict_uses_raw_pixels_and_validates_persisted_precision() {
    let tmp = TempDir::new().unwrap();
    let bounds = RectF64 {
        x: 0.0,
        y: 0.0,
        width: 80.0,
        height: 60.0,
    };
    // 344 / 3 = 114.666... is below 114.6668, even though it is recorded as 114.667.
    for (name, threshold, passes) in [("pass", 114.666, true), ("fail", 114.6668, false)] {
        let dir = tmp.path().join(name);
        let mut b = SyntheticShotBuilder::new(name, 20, 80.0, 60.0, 80, 60, None);
        b.watch(
            "bar",
            "id:bar",
            bounds,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "frame:end".into(),
                    distinct_from: vec!["frame:start".into()],
                    min_mean_delta: Some(threshold),
                    min_changed_ratio: Some(1.0),
                }],
                ..Default::default()
            }),
        );
        b.capture_with(100, &[], |time, _| {
            let rgb = if time == 0 {
                [0, 0, 0, 255]
            } else {
                [255, 89, 0, 255]
            };
            RgbaImage::from_pixel(80, 60, Rgba(rgb))
        });
        let take = b.publish_no_video(&dir);
        let check = &take.manifest.review.checks[0];
        assert_eq!(check.passed, passes);
        assert_eq!(check.observed["mean_rgb_delta"], 114.667);
        assert_eq!(check.observed["changed_pixel_ratio"], 1.0);

        for (field, value) in [
            ("mean_rgb_delta", 114.665),
            ("changed_pixel_ratio", 0.9999),
            ("changed_pixel_ratio", 1.0001),
        ] {
            let mut m = take.manifest.clone();
            let observed = if passes {
                &mut m.review.checks[0].observed
            } else {
                &mut m.review.findings[0].observed
            };
            observed[field] = json!(value);
            std::fs::write(dir.join("take.json"), serde_json::to_vec(&m).unwrap()).unwrap();
            let err = Take::load(&dir).unwrap_err();
            assert!(matches!(err, ReelError::InvalidTake(_)));
            assert!(err.to_string().contains(field), "{err}");
        }
    }
}

#[test]
fn r4_highlights_must_match_the_finding_even_with_another_valid_region() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("highlight");
    let mut b = SyntheticShotBuilder::new("highlight", 20, 80.0, 60.0, 80, 60, None);
    let bounds = RectF64 {
        x: 0.0,
        y: 0.0,
        width: 40.0,
        height: 60.0,
    };
    b.watch(
        "left",
        "id:left",
        bounds,
        None,
        Some(MotionExpectations {
            checkpoints: vec![DistinctCheckpoint {
                at: "frame:end".into(),
                distinct_from: vec!["frame:start".into()],
                min_mean_delta: None,
                min_changed_ratio: None,
            }],
            ..Default::default()
        }),
    );
    b.watch(
        "right",
        "id:right",
        RectF64 { x: 40.0, ..bounds },
        None,
        None,
    );
    b.capture_with(150, &[], |_, _| RgbaImage::new(80, 60));
    let take = b.publish_no_video(&dir);
    let mut m = take.manifest;
    assert_eq!(m.review.findings[0].frame_index, Some(2));
    assert_eq!(
        m.review.key_frames.last().unwrap().region.as_deref(),
        Some("left")
    );

    for (field, value) in [("mean_rgb_delta", -0.001), ("changed_pixel_ratio", -0.0001)] {
        let mut bad = m.clone();
        bad.review.checks[0].observed[field] = json!(value);
        assert!(matches!(
            nsh_reel::review::validate_take_integrity(&dir, &bad),
            Err(ReelError::InvalidTake(_))
        ));
    }

    // The first v1 writer did not include finding neighbors. Both v1 layouts
    // still link the finding itself to the watched region, independently of its caption.
    for layout in ["v2", "v1-r2", "v1-r1"] {
        if layout == "v1-r2" {
            m.format_version = 1;
            for s in &mut m.samples {
                s.grid_start_num_ms = None;
            }
        } else if layout == "v1-r1" {
            for s in &mut m.samples {
                s.seq = 0;
            }
            m.review.key_frames.retain(|k| k.frame_index != Some(1));
        }
        nsh_reel::review::validate_take_integrity(&dir, &m).unwrap();
        for region in [Some("missing"), Some("right"), None] {
            let mut bad = m.clone();
            bad.review.key_frames.last_mut().unwrap().region = region.map(str::to_owned);
            let err = nsh_reel::review::validate_take_integrity(&dir, &bad).unwrap_err();
            assert!(matches!(err, ReelError::InvalidTake(_)));
            assert!(err.to_string().contains("region"), "{layout}: {err}");
        }
    }
}

#[test]
fn r3_p1_01_tampered_tolerance_threshold_finding_id_missing_card_and_obs_metrics() {
    let tmp = TempDir::new().unwrap();
    let box_pt = RectF64 {
        x: 20.0,
        y: 20.0,
        width: 80.0,
        height: 40.0,
    };
    let box_px = PixelRect {
        x: 20,
        y: 20,
        width: 80,
        height: 40,
    };
    let btn_pt = RectF64 {
        x: 10.0,
        y: 80.0,
        width: 60.0,
        height: 24.0,
    };

    let copy_take = |src: &Path, dst: &Path| {
        std::fs::create_dir_all(dst.join("frames")).unwrap();
        std::fs::copy(src.join("take.json"), dst.join("take.json")).unwrap();
        std::fs::copy(src.join("review.png"), dst.join("review.png")).unwrap();
        for entry in std::fs::read_dir(src.join("frames")).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), dst.join("frames").join(entry.file_name())).unwrap();
        }
    };

    // 1. Build valid `fade` take (Passed) and verify real `pixelTolerance: 255` records 0 changes / NeedsReview.
    let fade_dir = tmp.path().join("fade");
    let paint_fade = |_: u64, since: Option<i64>| -> RgbaImage {
        let p = since
            .map(|ms| (ms as f64 / 300.0).clamp(0.0, 1.0))
            .unwrap_or(0.0);
        let r = (255.0 - 210.0 * p).round() as u8;
        let g = (255.0 - 128.0 * p).round() as u8;
        paint_scene(160, 120, [255, 255, 255, 255], box_px, [r, g, 249, 255])
    };
    {
        let mut b = SyntheticShotBuilder::new("Fade", 20, 160.0, 120.0, 160, 120, Some(false));
        b.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                min_changes: Some(3),
                ..Default::default()
            }),
        );
        b.hold_with(100, paint_fade);
        b.press("id:start", btn_pt);
        b.capture_with(300, &[], paint_fade);
        b.hold_with(200, paint_fade);
        let take = b.publish_no_video(&fade_dir);
        assert_eq!(take.manifest.review.status, ReviewStatus::Passed);
        assert!(take.manifest.regions[0].metrics.changed_frames.len() >= 3);
    }
    // Fresh recording with pixelTolerance: 255 -> 0 changes, NeedsReview, loads cleanly.
    {
        let mut b = SyntheticShotBuilder::new("Fade255", 20, 160.0, 120.0, 160, 120, Some(false));
        b.watch(
            "bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                min_changes: Some(3),
                pixel_tolerance: Some(255),
                ..Default::default()
            }),
        );
        b.hold_with(100, paint_fade);
        b.press("id:start", btn_pt);
        b.capture_with(300, &[], paint_fade);
        b.hold_with(200, paint_fade);
        let dir255 = tmp.path().join("fade-tol255-fresh");
        let take = b.publish_no_video(&dir255);
        assert!(take.manifest.regions[0].metrics.changed_frames.is_empty());
        assert_eq!(take.manifest.review.status, ReviewStatus::NeedsReview);
        Take::load(&dir255).expect("fresh tol255 take loads cleanly");
    }

    // 2. Build valid `before` and `after` takes for threshold tampering & compare checks.
    let build_pair = |dir: &Path, instant: bool| {
        let mut b = SyntheticShotBuilder::new("Filter", 20, 160.0, 120.0, 160, 120, Some(false));
        b.advance(100);
        b.watch(
            "landscape",
            "id:landscape",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "midpoint".to_string(),
                    distinct_from: vec!["before:id:toggle".to_string(), "end".to_string()],
                    min_mean_delta: Some(6.0),
                    min_changed_ratio: Some(0.02),
                }],
                ..Default::default()
            }),
        );
        let paint = |_: u64, since: Option<i64>| -> RgbaImage {
            let p = match since {
                None => 0.0,
                Some(_) if instant => 1.0,
                Some(ms) => (ms.max(0) as f64 / 400.0).min(1.0),
            };
            let c = (230.0 - 160.0 * p).round() as u8;
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [c, c, 240, 255])
        };
        b.hold_with(100, paint);
        b.press("id:toggle", btn_pt);
        b.capture_with(200, &[], paint);
        b.mark("midpoint");
        b.capture_with(250, &[], paint);
        b.hold_with(100, paint);
        b.publish_no_video(dir)
    };
    let before_dir = tmp.path().join("before");
    let after_dir = tmp.path().join("after");
    build_pair(&before_dir, true);
    let after_take = build_pair(&after_dir, false);
    assert_eq!(after_take.manifest.review.status, ReviewStatus::Passed);

    // 3. Build valid `early` take (inter-frame finding on sample #2).
    let early_dir = tmp.path().join("early");
    {
        let mut b = SyntheticShotBuilder::new("early", 20, 160.0, 120.0, 160, 120, None);
        b.advance(100);
        b.watch(
            "landscape",
            "id:landscape",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "早期".to_string(),
                    distinct_from: vec!["before:id:toggle".to_string()],
                    min_mean_delta: Some(2.0),
                    min_changed_ratio: Some(0.02),
                }],
                ..Default::default()
            }),
        );
        let paint_early = |_: u64, since: Option<i64>| -> RgbaImage {
            let v = match since {
                None | Some(0) => 200,
                Some(16) => 199,
                Some(_) => 80,
            };
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [v, v, v, 255])
        };
        b.hold_with(100, paint_early);
        b.press("id:toggle", btn_pt);
        b.capture_with(16, &[], paint_early);
        b.mark("早期");
        b.capture_with(84, &[0], paint_early);
        let t = b.publish_no_video(&early_dir);
        assert_eq!(t.manifest.review.status, ReviewStatus::NeedsReview);
        assert_eq!(t.manifest.review.findings[0].sample_id, Some(2));
    }

    // 4. Build observation-only take (NotChecked, non-empty changed_frames).
    let obs_dir = tmp.path().join("obs-only");
    {
        let mut b = SyntheticShotBuilder::new("obs", 20, 160.0, 120.0, 160, 120, None);
        b.watch("bar", "id:bar", box_pt, None, None);
        b.capture_with(150, &[], |app_ms, _| {
            let v = (240u64.saturating_sub(app_ms)) as u8;
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [v, v, 240, 255])
        });
        let t = b.publish_no_video(&obs_dir);
        assert_eq!(t.manifest.review.status, ReviewStatus::NotChecked);
        assert!(!t.manifest.regions[0].metrics.changed_frames.is_empty());
    }

    let assert_all_commands_reject = |tampered: &Path, pair_ref: Option<&Path>, label: &str| {
        let sha_before = sha256_file(&tampered.join("take.json")).unwrap();
        assert!(
            matches!(Take::load(tampered), Err(ReelError::InvalidTake(_))),
            "{label}: Take::load must reject tampered take"
        );
        let exp_mp4 = tmp.path().join(format!("{label}.mp4"));
        assert!(
            matches!(
                export_take(tampered, &exp_mp4, &ExportOptions::default()),
                Err(ReelError::InvalidTake(_))
            ),
            "{label}: export must reject tampered take"
        );
        assert!(!exp_mp4.exists(), "{label}: export must not write output");

        if let Some(ref_dir) = pair_ref {
            let cmp_mp4 = tmp.path().join(format!("{label}-pair.mp4"));
            assert!(
                matches!(
                    compare_takes(ref_dir, tampered, &cmp_mp4, &CompareOptions::default()),
                    Err(ReelError::InvalidTake(_))
                ),
                "{label}: compare must reject tampered take"
            );
            assert!(!cmp_mp4.exists(), "{label}: compare must not write output");
        }
        assert_eq!(
            sha256_file(&tampered.join("take.json")).unwrap(),
            sha_before,
            "{label}: validation must never modify input take.json"
        );
    };

    // Case 1: `tolerance` — pixelTolerance changed to 255 while keeping old changed_frames & Passed.
    let tamper_tol = tmp.path().join("tamper-tolerance");
    copy_take(&fade_dir, &tamper_tol);
    {
        let f = tamper_tol.join("take.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        v["regions"][0]["expectations"]["pixelTolerance"] = json!(255);
        std::fs::write(&f, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }
    assert_all_commands_reject(&tamper_tol, Some(&fade_dir), "tolerance");

    // Case 2a: `threshold` — review.checks[0].expected.min_mean_delta changed to 100.0 while keeping passed=true.
    let tamper_thresh = tmp.path().join("tamper-threshold");
    copy_take(&after_dir, &tamper_thresh);
    {
        let f = tamper_thresh.join("take.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        v["review"]["checks"][0]["expected"]["min_mean_delta"] = json!(100.0);
        std::fs::write(&f, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }
    assert_all_commands_reject(&tamper_thresh, Some(&before_dir), "threshold");

    // Case 2b: `threshold-both` — BOTH expectation minMeanDelta and check expected set to 100.0, keeping passed=true.
    let tamper_thresh2 = tmp.path().join("tamper-threshold-both");
    copy_take(&after_dir, &tamper_thresh2);
    {
        let f = tamper_thresh2.join("take.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        v["regions"][0]["expectations"]["checkpoints"][0]["minMeanDelta"] = json!(100.0);
        v["review"]["checks"][0]["expected"]["min_mean_delta"] = json!(100.0);
        std::fs::write(&f, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }
    assert_all_commands_reject(&tamper_thresh2, Some(&before_dir), "threshold-both");

    // Case 3: `finding-id` — review.findings[0].sample_id changed from 2 to 3.
    let tamper_fid = tmp.path().join("tamper-finding-id");
    copy_take(&early_dir, &tamper_fid);
    {
        let f = tamper_fid.join("take.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        v["review"]["findings"][0]["sample_id"] = json!(3);
        std::fs::write(&f, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }
    assert_all_commands_reject(&tamper_fid, Some(&early_dir), "finding-id");

    // Case 4: `missing-card` — inter-frame sample #2 card deleted from review.key_frames.
    let tamper_card = tmp.path().join("tamper-missing-card");
    copy_take(&early_dir, &tamper_card);
    {
        let f = tamper_card.join("take.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        v["review"]["key_frames"]
            .as_array_mut()
            .unwrap()
            .retain(|k| k["frame_index"].is_u64());
        std::fs::write(&f, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }
    assert_all_commands_reject(&tamper_card, Some(&early_dir), "missing-card");

    // Case 5: Observation-only region metrics tampered (`changed_frames` wiped to empty).
    let tamper_obs = tmp.path().join("tamper-obs-metrics");
    copy_take(&obs_dir, &tamper_obs);
    {
        let f = tamper_obs.join("take.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        v["regions"][0]["metrics"]["changed_frames"] = json!([]);
        v["regions"][0]["metrics"]["first_change_frame"] = json!(null);
        v["regions"][0]["metrics"]["last_change_frame"] = json!(null);
        std::fs::write(&f, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    }
    assert_all_commands_reject(&tamper_obs, None, "obs-metrics");
}

#[test]
fn r3_p1_02_v1_30fps_rounded_grid_compat_and_v2_strictness() {
    let tmp = TempDir::new().unwrap();
    let box_px = PixelRect {
        x: 10,
        y: 10,
        width: 60,
        height: 40,
    };
    let btn_pt = RectF64 {
        x: 10.0,
        y: 60.0,
        width: 60.0,
        height: 24.0,
    };

    // Helper: downgrade a valid 30 fps v2 take to authentic v1 format using `Math.round`
    // (`grid_frame_clock_reel_ms_v1_rounded`, no `grid_start_num_ms`).
    let convert_to_v1_rounded = |dir: &Path| {
        let f = dir.join("take.json");
        let mut m: nsh_reel::TakeManifest =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        m.format_version = 1;
        let fps = m.shot.fps;
        for frame in &mut m.frames {
            let s = &mut m.samples[frame.sample_id];
            if s.kind == SampleKind::Grid {
                let v1_reel = timeline::grid_frame_clock_reel_ms_v1_rounded(frame.index, fps);
                let delta = v1_reel as i64 - s.reel_ms as i64;
                s.reel_ms = v1_reel;
                s.app_ms = (s.app_ms as i64 + delta) as u64;
                s.raw_app_ms = (s.raw_app_ms as i64 + delta) as u64;
                if let Some(since) = s.since_anchor_ms {
                    s.since_anchor_ms = Some(since + delta);
                }
                s.grid_start_num_ms = None;
                frame.app_ms = s.app_ms;
                frame.since_last_action_ms = s.since_anchor_ms;
            }
        }
        for kf in &mut m.review.key_frames {
            if let Some(fi) = kf.frame_index {
                kf.app_ms = m.frames[fi].app_ms;
                kf.since_last_action_ms = m.frames[fi].since_last_action_ms;
            }
        }
        std::fs::write(&f, serde_json::to_string_pretty(&m).unwrap()).unwrap();
    };

    // 1. Valid v1 30 fps `capture(100)` (`reel_ms: [0, 33, 67]`) -> review & export succeed untouched!
    let v1_fps30 = tmp.path().join("native-v1-fps30");
    {
        let mut b = SyntheticShotBuilder::new("native v1 fps30", 30, 120.0, 90.0, 120, 90, None);
        b.capture_with(100, &[], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [(40 + app_ms * 2).min(255) as u8, 100, 220, 255],
            )
        });
        b.publish_no_video(&v1_fps30);
        convert_to_v1_rounded(&v1_fps30);
    }
    let sha_fps30 = sha256_file(&v1_fps30.join("take.json")).unwrap();
    let loaded_fps30 = Take::load(&v1_fps30).expect("valid v1 30fps capture(100) must load");
    assert_eq!(loaded_fps30.manifest.format_version, 1);
    assert_eq!(loaded_fps30.manifest.samples[2].reel_ms, 67);
    let mp4_fps30 = tmp.path().join("native-v1-fps30.mp4");
    export_take(&v1_fps30, &mp4_fps30, &ExportOptions::default()).expect("export v1 fps30");
    let p30 = ffprobe_summary(&mp4_fps30);
    assert_eq!(p30["streams"][0]["nb_read_frames"].as_str().unwrap(), "3");
    assert_eq!(
        sha256_file(&v1_fps30.join("take.json")).unwrap(),
        sha_fps30,
        "opening/exporting v1 take must not modify take.json"
    );

    // 2. Valid v1 30 fps `v1-anchored` (`hold(100)+press+capture(100)`, `reel_ms: [0, 100, 133, 167]`) ->
    // review, export, and compare v1-anchored vs v1-anchored all succeed untouched!
    let v1_anchored = tmp.path().join("v1-anchored");
    {
        let mut b = SyntheticShotBuilder::new("v1 anchored", 30, 120.0, 90.0, 120, 90, None);
        let paint = |_: u64, since: Option<i64>| -> RgbaImage {
            let c = since.map(|ms| (60 + ms * 2).min(240) as u8).unwrap_or(40);
            paint_scene(120, 90, [255, 255, 255, 255], box_px, [c, 120, 220, 255])
        };
        b.hold_with(100, paint);
        b.press("id:start", btn_pt);
        b.capture_with(100, &[], paint);
        b.publish_no_video(&v1_anchored);
        convert_to_v1_rounded(&v1_anchored);
    }
    let sha_anch = sha256_file(&v1_anchored.join("take.json")).unwrap();
    let loaded_anch = Take::load(&v1_anchored).expect("valid v1 30fps anchored take must load");
    assert_eq!(loaded_anch.manifest.samples[3].reel_ms, 167);
    let mp4_anch = tmp.path().join("v1-anchored.mp4");
    export_take(&v1_anchored, &mp4_anch, &ExportOptions::default()).expect("export v1 anchored");
    let cmp_anch = tmp.path().join("v1-anchored-pair.mp4");
    compare_takes(
        &v1_anchored,
        &v1_anchored,
        &cmp_anch,
        &CompareOptions::default(),
    )
    .expect("compare v1-anchored with itself");
    let p_cmp = ffprobe_summary(&cmp_anch);
    assert_eq!(p_cmp["streams"][0]["nb_read_frames"].as_str().unwrap(), "6");
    assert_eq!(
        sha256_file(&v1_anchored.join("take.json")).unwrap(),
        sha_anch
    );

    // 3. Invalid v1 `capture(67)` @ 30 fps with `reel_ms = 67` (>= scripted_duration_ms) MUST still be rejected!
    let v1_oob = tmp.path().join("v1-fps30-67-oob");
    {
        let mut b = SyntheticShotBuilder::new("v1 67 oob", 30, 120.0, 90.0, 120, 90, None);
        b.capture_with(67, &[], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [(40 + app_ms * 2).min(255) as u8, 100, 220, 255],
            )
        });
        b.publish_no_video(&v1_oob);
        convert_to_v1_rounded(&v1_oob);
    }
    assert!(matches!(
        Take::load(&v1_oob),
        Err(ReelError::InvalidTake(_))
    ));

    // 4. v2 `capture(100)` @ 30 fps with forged `reel_ms = 67` MUST be rejected (v2 requires floor `66`)!
    let v2_forged_67 = tmp.path().join("v2-fps30-forged-67");
    {
        let mut b = SyntheticShotBuilder::new("v2 fps30", 30, 120.0, 90.0, 120, 90, None);
        b.capture_with(100, &[], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [(40 + app_ms * 2).min(255) as u8, 100, 220, 255],
            )
        });
        b.publish_no_video(&v2_forged_67);
        let f = v2_forged_67.join("take.json");
        let mut m: nsh_reel::TakeManifest =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        m.samples[2].reel_ms = 67;
        m.samples[2].app_ms = 67;
        m.samples[2].raw_app_ms = 67;
        m.frames[2].app_ms = 67;
        std::fs::write(&f, serde_json::to_string_pretty(&m).unwrap()).unwrap();
    }
    assert!(matches!(
        Take::load(&v2_forged_67),
        Err(ReelError::InvalidTake(_))
    ));

    // 5. v2 grid sample missing required `grid_start_num_ms` MUST be rejected!
    let v2_no_grid_num = tmp.path().join("v2-missing-grid-num");
    {
        let mut b = SyntheticShotBuilder::new("v2 no grid num", 30, 120.0, 90.0, 120, 90, None);
        b.capture_with(100, &[], |app_ms, _| {
            paint_scene(
                120,
                90,
                [255, 255, 255, 255],
                box_px,
                [(40 + app_ms * 2).min(255) as u8, 100, 220, 255],
            )
        });
        b.publish_no_video(&v2_no_grid_num);
        let f = v2_no_grid_num.join("take.json");
        let mut m: nsh_reel::TakeManifest =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        m.samples[2].grid_start_num_ms = None;
        std::fs::write(&f, serde_json::to_string_pretty(&m).unwrap()).unwrap();
    }
    assert!(matches!(
        Take::load(&v2_no_grid_num),
        Err(ReelError::InvalidTake(_))
    ));
}

#[test]
fn r3_p2_01_r3_p2_02_r3_p2_03_target_late_and_shorthold_evidence() {
    let tmp = TempDir::new().unwrap();
    let box_pt = RectF64 {
        x: 20.0,
        y: 20.0,
        width: 80.0,
        height: 40.0,
    };
    let box_px = PixelRect {
        x: 20,
        y: 20,
        width: 80,
        height: 40,
    };
    let btn_pt = RectF64 {
        x: 10.0,
        y: 80.0,
        width: 60.0,
        height: 24.0,
    };

    // --- R3-P2-01 (`target`): failed checkpoint target is inter-frame extra sample #1 ---
    {
        let mut b = SyntheticShotBuilder::new("target", 20, 160.0, 120.0, 160, 120, None);
        b.watch(
            "id:bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                checkpoints: vec![DistinctCheckpoint {
                    at: "frame:end".to_string(),
                    distinct_from: vec!["after:id:start".to_string()],
                    min_mean_delta: Some(6.0),
                    min_changed_ratio: Some(0.02),
                }],
                ..Default::default()
            }),
        );
        let static_paint = |_: u64, _: Option<i64>| {
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [45, 127, 249, 255])
        };
        b.hold_with(10, static_paint);
        b.press("id:start", btn_pt);
        b.capture_with(150, &[0], static_paint);

        let dir = tmp.path().join("target");
        let take = b.publish_no_video(&dir);
        let m = &take.manifest;
        assert_eq!(m.shot.frame_count, 4);
        assert_eq!(m.shot.scripted_duration_ms, 160);
        assert_eq!(m.review.status, ReviewStatus::NeedsReview);
        assert_eq!(m.review.checks[0].observed["target_sample_id"], json!(1));
        assert_eq!(m.review.checks[0].observed["at_sample_id"], json!(4));

        // Inter-frame target sample #1 (10 ms, +0 ms) MUST appear in review.key_frames
        // alongside output action frame #1 (sample #2, 50 ms, +40 ms)!
        let target_card = m
            .review
            .key_frames
            .iter()
            .find(|k| k.frame_index.is_none() && k.sample_id == 1)
            .expect("inter-frame target sample #1 must be included in review.key_frames");
        assert_eq!(target_card.reel_ms, 10.0);
        assert_eq!(target_card.since_last_action_ms, Some(0));
        assert!(target_card.caption.contains("after:id:start"));

        let action_card = m
            .review
            .key_frames
            .iter()
            .find(|k| k.frame_index == Some(1) && k.sample_id == 2)
            .expect("action output frame #1 (sample #2) must remain intact");
        assert_eq!(action_card.since_last_action_ms, Some(40));

        // Reopen & re-render sheet cleanly.
        let reopened = Take::load(&dir).expect("reopen target take");
        let sheet2 = tmp.path().join("target-sheet2.png");
        reopened.render_review_sheet(&sheet2).unwrap();
        assert!(sheet2.is_file());

        // Deleting sample-0001.png causes Take::load to reject!
        std::fs::remove_file(dir.join("frames/sample-0001.png")).unwrap();
        assert!(matches!(Take::load(&dir), Err(ReelError::InvalidTake(_))));
    }

    // --- R3-P2-02 (`late`): late-declared watch locates static_region inside its own watch window ---
    {
        let mut b = SyntheticShotBuilder::new("late", 20, 160.0, 120.0, 160, 120, None);
        let static_box_pt = RectF64 {
            x: 110.0,
            y: 20.0,
            width: 30.0,
            height: 30.0,
        };
        let static_box_px = PixelRect {
            x: 110,
            y: 20,
            width: 30,
            height: 30,
        };
        // Region 1 declared at 0 ms (always static) -> should locate at frame #0.
        b.watch(
            "early-static",
            "id:early",
            static_box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                ..Default::default()
            }),
        );
        let paint_late = |_: u64, since: Option<i64>| {
            let v = match since {
                None => 240,
                Some(ms) if ms < 350 => (240 - ms / 2).max(50) as u8,
                Some(_) => 50, // Completely settled by +350 ms (reel 450 ms)!
            };
            let mut img = paint_scene(160, 120, [255, 255, 255, 255], box_px, [v, v, 240, 255]);
            for y in static_box_px.y..(static_box_px.y + static_box_px.height) {
                for x in static_box_px.x..(static_box_px.x + static_box_px.width) {
                    img.put_pixel(x, y, Rgba([120, 120, 120, 255]));
                }
            }
            img
        };
        b.hold_with(100, paint_late);
        b.press("id:start", btn_pt);
        b.capture_with(400, &[], paint_late);
        // Region 2 declared at reel_ms = 500 ms (frame #10) after animation finished!
        b.watch(
            "late-bar",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                ..Default::default()
            }),
        );
        b.capture_with(200, &[], paint_late);

        let dir = tmp.path().join("late");
        let take = b.publish_no_video(&dir);
        let m = &take.manifest;
        assert_eq!(m.shot.frame_count, 14);
        assert_eq!(m.review.status, ReviewStatus::NeedsReview);

        let early_finding = m
            .review
            .findings
            .iter()
            .find(|f| f.region == "early-static" && f.kind == "static_region")
            .expect("early-static finding");
        assert_eq!(early_finding.frame_index, Some(0));
        assert_eq!(early_finding.sample_id, Some(0));

        let late_finding = m
            .review
            .findings
            .iter()
            .find(|f| f.region == "late-bar" && f.kind == "static_region")
            .expect("late-bar finding");
        assert_eq!(
            late_finding.frame_index,
            Some(10),
            "late watch must locate at its own first observed non-reused frame #10, not click #2"
        );
        assert_eq!(late_finding.sample_id, Some(9));

        // Neighbors #9, #10, #11 for late finding AND independent click cards #1, #2 all exist.
        let kf_frames: Vec<Option<usize>> =
            m.review.key_frames.iter().map(|k| k.frame_index).collect();
        for expected_fi in [0, 1, 2, 9, 10, 11, 13] {
            assert!(
                kf_frames.contains(&Some(expected_fi)),
                "expected frame #{expected_fi} in late key_frames: {kf_frames:?}"
            );
        }
        Take::load(&dir).expect("reopen late take");
    }

    // --- R3-P2-02 edge case: watch window with 0 non-reused frames locates at None (not click / #0) ---
    {
        let mut b = SyntheticShotBuilder::new("late-empty-win", 20, 160.0, 120.0, 160, 120, None);
        let paint = |_: u64, _: Option<i64>| {
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [100, 140, 220, 255])
        };
        b.hold_with(100, paint);
        b.press("id:start", btn_pt);
        b.capture_with(100, &[], paint);
        // Watch declared at 200 ms right at the end with zero subsequent segments -> 0 non-reused frames!
        b.watch(
            "tail-empty",
            "id:bar",
            box_pt,
            None,
            Some(MotionExpectations {
                must_change: Some(true),
                ..Default::default()
            }),
        );
        let dir = tmp.path().join("late-empty-win");
        let take = b.publish_no_video(&dir);
        let f = &take.manifest.review.findings[0];
        assert_eq!(f.kind, "static_region");
        assert_eq!(f.frame_index, None);
        assert_eq!(f.sample_id, None);
        Take::load(&dir).expect("reopen late-empty-win");
    }

    // --- R3-P2-03 (`shorthold`): sub-grid hold sample labeled `(hold)`, never `(extra)` ---
    {
        let mut b = SyntheticShotBuilder::new("shorthold", 20, 160.0, 120.0, 160, 120, None);
        let paint = |_: u64, _: Option<i64>| {
            paint_scene(160, 120, [255, 255, 255, 255], box_px, [45, 127, 249, 255])
        };
        b.capture_with(10, &[], paint);
        b.mark("短停");
        b.hold_with(10, paint);
        b.capture_with(50, &[], paint);

        let dir = tmp.path().join("shorthold");
        let take = b.publish_no_video(&dir);
        let m = &take.manifest;
        assert_eq!(m.shot.frame_count, 2);
        assert_eq!(m.samples.len(), 3);
        assert_eq!(m.samples[1].kind, SampleKind::Hold);
        assert_eq!(m.samples[1].kind.label(), "hold");
        assert_eq!(m.review.status, ReviewStatus::NotChecked);
        assert_eq!(m.review.key_frames.len(), 3);
        assert_eq!(m.review.key_frames[1].frame_index, None);
        assert_eq!(m.review.key_frames[1].sample_id, 1);
        assert_eq!(m.review.key_frames[1].caption, "Mark: 短停");

        // Verify CLI `nsh-reel review` prints `sample #01 (hold)` rather than `(extra)`!
        let reel_exe = env!("CARGO_BIN_EXE_nsh-reel");
        let out = Command::new(reel_exe)
            .args(["review", &dir.to_string_lossy()])
            .output()
            .expect("run nsh-reel review");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("sample #01 (hold)"),
            "expected 'sample #01 (hold)' in CLI output, got:\n{stdout}"
        );
        assert!(
            !stdout.contains("sample #01 (extra)"),
            "must not mislabel hold sample as (extra):\n{stdout}"
        );
    }
}

#[test]
fn r3_win_01_no_job_post_open_ownership_verification() {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::time::Duration;

    use nsh_reel::win32::{
        ProcessIdentity, ProcessOps, TrackedDescendant, sample_verified_descendants_with_ops,
        should_terminate_by_identity, terminate_tracked_fallback_with_ops,
    };

    #[derive(Clone)]
    struct FakeProc {
        instance_id: u64,
        pid: u32,
        ppid: u32,
        exe_name: String,
        identity: Option<ProcessIdentity>,
        exit_time_100ns: Option<u64>,
        in_job: Option<bool>,
        hide_from_live_parent: bool,
    }

    #[derive(Clone)]
    struct FakeHandle {
        instance_id: u64,
        can_terminate: bool,
    }

    struct FakeProcessOps {
        initial_snapshot: Vec<(u32, u32, String)>,
        live_by_pid: RefCell<HashMap<u32, FakeProc>>,
        pinned_by_instance: RefCell<HashMap<u64, FakeProc>>,
        on_open_swap: RefCell<HashMap<u32, FakeProc>>,
        terminated_instances: RefCell<Vec<u64>>,
    }

    impl FakeProcessOps {
        fn new(
            initial_snapshot: Vec<(u32, u32, String)>,
            live: Vec<FakeProc>,
            swaps: Vec<(u32, FakeProc)>,
        ) -> Self {
            let mut live_by_pid = HashMap::new();
            let mut pinned_by_instance = HashMap::new();
            for p in live {
                pinned_by_instance.insert(p.instance_id, p.clone());
                live_by_pid.insert(p.pid, p);
            }
            let on_open_swap: HashMap<u32, FakeProc> = swaps.into_iter().collect();
            Self {
                initial_snapshot,
                live_by_pid: RefCell::new(live_by_pid),
                pinned_by_instance: RefCell::new(pinned_by_instance),
                on_open_swap: RefCell::new(on_open_swap),
                terminated_instances: RefCell::new(Vec::new()),
            }
        }
    }

    impl ProcessOps for FakeProcessOps {
        type Handle = FakeHandle;

        fn snapshot_processes(&self) -> Vec<(u32, u32, String)> {
            self.initial_snapshot.clone()
        }

        fn open_process(&self, pid: u32, request_terminate: bool) -> Option<Self::Handle> {
            // Simulate PID replacement occurring in the TOCTOU window between snapshot and first open!
            if let Some(replacement) = self.on_open_swap.borrow_mut().remove(&pid) {
                self.pinned_by_instance
                    .borrow_mut()
                    .insert(replacement.instance_id, replacement.clone());
                self.live_by_pid.borrow_mut().insert(pid, replacement);
            }
            let live = self.live_by_pid.borrow();
            let proc = live.get(&pid)?;
            Some(FakeHandle {
                instance_id: proc.instance_id,
                can_terminate: request_terminate,
            })
        }

        fn can_terminate(&self, handle: &Self::Handle) -> bool {
            handle.can_terminate
        }

        fn query_identity(&self, handle: &Self::Handle, pid: u32) -> Option<ProcessIdentity> {
            let pinned = self.pinned_by_instance.borrow();
            let proc = pinned.get(&handle.instance_id)?;
            if proc.pid != pid {
                return None;
            }
            proc.identity.clone()
        }

        fn query_exit_time_if_exited(&self, handle: &Self::Handle) -> Option<u64> {
            self.pinned_by_instance
                .borrow()
                .get(&handle.instance_id)
                .and_then(|p| p.exit_time_100ns)
        }

        fn query_in_job(&self, handle: &Self::Handle) -> Option<bool> {
            self.pinned_by_instance
                .borrow()
                .get(&handle.instance_id)
                .and_then(|p| p.in_job)
        }

        fn query_live_parent(&self, pid: u32) -> Option<(u32, String)> {
            let live = self.live_by_pid.borrow();
            let proc = live.get(&pid)?;
            if proc.hide_from_live_parent {
                return None;
            }
            Some((proc.ppid, proc.exe_name.clone()))
        }

        fn terminate_handle(&self, handle: &Self::Handle) -> bool {
            self.terminated_instances
                .borrow_mut()
                .push(handle.instance_id);
            true
        }

        fn terminate_pid_verified(&self, expected: &ProcessIdentity, job_active: bool) -> bool {
            let live = self.live_by_pid.borrow();
            let Some(proc) = live.get(&expected.pid) else {
                return false;
            };
            if should_terminate_by_identity(
                expected,
                proc.identity.as_ref(),
                job_active,
                proc.in_job,
            ) {
                self.terminated_instances
                    .borrow_mut()
                    .push(proc.instance_id);
                true
            } else {
                false
            }
        }

        fn wait_handle(&self, _handle: &Self::Handle, _timeout: Duration) -> bool {
            true
        }
    }

    let root_id = ProcessIdentity {
        pid: 100,
        creation_time_100ns: 1_000,
        image_path: Some(PathBuf::from(r"C:\nsh\nsh.exe")),
    };
    let root_proc = FakeProc {
        instance_id: 1,
        pid: 100,
        ppid: 1,
        exe_name: "nsh.exe".to_string(),
        identity: Some(root_id.clone()),
        exit_time_100ns: None,
        in_job: Some(true),
        hide_from_live_parent: false,
    };
    let root_handle = FakeHandle {
        instance_id: 1,
        can_terminate: false,
    };

    // 1. TOCTOU race: child A (PID 500) exits before first open and unrelated B (ppid=999,
    // ctime=2000 > root_ctime) reuses PID 500! Neither B nor B's child (PID 600) may be admitted or killed.
    {
        let proc_b = FakeProc {
            instance_id: 5002,
            pid: 500,
            ppid: 999,
            exe_name: "notepad.exe".to_string(),
            identity: Some(ProcessIdentity {
                pid: 500,
                creation_time_100ns: 2_000,
                image_path: Some(PathBuf::from(r"C:\Windows\System32\notepad.exe")),
            }),
            exit_time_100ns: None,
            in_job: Some(false),
            hide_from_live_parent: false,
        };
        let proc_b_kid = FakeProc {
            instance_id: 6001,
            pid: 600,
            ppid: 500,
            exe_name: "helper.exe".to_string(),
            identity: Some(ProcessIdentity {
                pid: 600,
                creation_time_100ns: 2_100,
                image_path: Some(PathBuf::from(r"C:\Windows\System32\helper.exe")),
            }),
            exit_time_100ns: None,
            in_job: Some(false),
            hide_from_live_parent: false,
        };
        let ops = FakeProcessOps::new(
            vec![
                (100, 1, "nsh.exe".to_string()),
                (500, 100, "nsh-windows-host.exe".to_string()),
                (600, 500, "helper.exe".to_string()),
            ],
            vec![root_proc.clone(), proc_b_kid],
            vec![(500, proc_b)],
        );
        let mut tracked: HashMap<u32, TrackedDescendant<FakeHandle>> = HashMap::new();
        sample_verified_descendants_with_ops(
            &ops,
            100,
            Some(&root_handle),
            Some(&root_id),
            false,
            &mut tracked,
        );
        assert!(
            tracked.is_empty(),
            "unrelated PID-reuse process B and its child must never be admitted"
        );
        terminate_tracked_fallback_with_ops(&ops, &tracked, false);
        assert!(
            ops.terminated_instances.borrow().is_empty(),
            "unrelated process B must never be terminated"
        );
    }

    // 2. Ownership verification failures (missing live parent, missing identity, or created after parent exited)
    // -> none admitted and none terminated!
    {
        let exited_root = FakeProc {
            exit_time_100ns: Some(1_500),
            ..root_proc.clone()
        };
        let hidden_parent_kid = FakeProc {
            instance_id: 5010,
            pid: 501,
            ppid: 100,
            exe_name: "child1.exe".to_string(),
            identity: Some(ProcessIdentity {
                pid: 501,
                creation_time_100ns: 1_200,
                image_path: Some(PathBuf::from(r"C:\nsh\child1.exe")),
            }),
            exit_time_100ns: None,
            in_job: None,
            hide_from_live_parent: true,
        };
        let unidentifiable_kid = FakeProc {
            instance_id: 5020,
            pid: 502,
            ppid: 100,
            exe_name: "child2.exe".to_string(),
            identity: None,
            exit_time_100ns: None,
            in_job: None,
            hide_from_live_parent: false,
        };
        let post_exit_kid = FakeProc {
            instance_id: 5030,
            pid: 503,
            ppid: 100,
            exe_name: "child3.exe".to_string(),
            identity: Some(ProcessIdentity {
                pid: 503,
                creation_time_100ns: 1_600, // Created AFTER root exited at 1_500!
                image_path: Some(PathBuf::from(r"C:\nsh\child3.exe")),
            }),
            exit_time_100ns: None,
            in_job: None,
            hide_from_live_parent: false,
        };
        let ops = FakeProcessOps::new(
            vec![
                (100, 1, "nsh.exe".to_string()),
                (501, 100, "child1.exe".to_string()),
                (502, 100, "child2.exe".to_string()),
                (503, 100, "child3.exe".to_string()),
            ],
            vec![
                exited_root,
                hidden_parent_kid,
                unidentifiable_kid,
                post_exit_kid,
            ],
            vec![],
        );
        let mut tracked: HashMap<u32, TrackedDescendant<FakeHandle>> = HashMap::new();
        sample_verified_descendants_with_ops(
            &ops,
            100,
            Some(&root_handle),
            Some(&root_id),
            false,
            &mut tracked,
        );
        assert!(tracked.is_empty());
        terminate_tracked_fallback_with_ops(&ops, &tracked, false);
        assert!(ops.terminated_instances.borrow().is_empty());
    }

    // 3. Genuine child + grandchild match post-open -> both admitted with pinned handles & terminated!
    {
        let child = FakeProc {
            instance_id: 5100,
            pid: 510,
            ppid: 100,
            exe_name: "cargo.exe".to_string(),
            identity: Some(ProcessIdentity {
                pid: 510,
                creation_time_100ns: 1_100,
                image_path: Some(PathBuf::from(r"C:\tools\cargo.exe")),
            }),
            exit_time_100ns: None,
            in_job: Some(true),
            hide_from_live_parent: false,
        };
        let grandchild = FakeProc {
            instance_id: 5200,
            pid: 520,
            ppid: 510,
            exe_name: "nsh-windows-host.exe".to_string(),
            identity: Some(ProcessIdentity {
                pid: 520,
                creation_time_100ns: 1_200,
                image_path: Some(PathBuf::from(r"D:\nsh\nsh-windows-host.exe")),
            }),
            exit_time_100ns: None,
            in_job: Some(true),
            hide_from_live_parent: false,
        };
        let ops = FakeProcessOps::new(
            vec![
                (100, 1, "nsh.exe".to_string()),
                (510, 100, "cargo.exe".to_string()),
                (520, 510, "nsh-windows-host.exe".to_string()),
            ],
            vec![root_proc.clone(), child, grandchild],
            vec![],
        );
        let mut tracked: HashMap<u32, TrackedDescendant<FakeHandle>> = HashMap::new();
        sample_verified_descendants_with_ops(
            &ops,
            100,
            Some(&root_handle),
            Some(&root_id),
            false,
            &mut tracked,
        );
        assert_eq!(tracked.len(), 2);
        assert!(tracked[&510].has_handle());
        assert!(tracked[&520].has_handle());
        terminate_tracked_fallback_with_ops(&ops, &tracked, false);
        let mut killed = ops.terminated_instances.borrow().clone();
        killed.sort_unstable();
        assert_eq!(killed, vec![5100, 5200]);
    }

    // 4. Post-registration identity mismatch on unpinned fallback entry -> NEVER terminated!
    {
        let unrelated_live = FakeProc {
            instance_id: 7777,
            pid: 700,
            ppid: 999,
            exe_name: "calc.exe".to_string(),
            identity: Some(ProcessIdentity {
                pid: 700,
                creation_time_100ns: 9_999,
                image_path: Some(PathBuf::from(r"C:\Windows\System32\calc.exe")),
            }),
            exit_time_100ns: None,
            in_job: Some(false),
            hide_from_live_parent: false,
        };
        let ops = FakeProcessOps::new(vec![], vec![root_proc.clone(), unrelated_live], vec![]);
        let mut tracked: HashMap<u32, TrackedDescendant<FakeHandle>> = HashMap::new();
        tracked.insert(
            700,
            TrackedDescendant::without_handle(
                ProcessIdentity {
                    pid: 700,
                    creation_time_100ns: 1_300,
                    image_path: Some(PathBuf::from(r"D:\nsh\nsh-windows-host.exe")),
                },
                100,
                "nsh-windows-host.exe".to_string(),
            ),
        );
        terminate_tracked_fallback_with_ops(&ops, &tracked, false);
        assert!(
            ops.terminated_instances.borrow().is_empty(),
            "fallback PID termination must refuse mismatched live identity"
        );
    }

    // 5. With Job Object active, candidate whose `query_in_job` is `None` or `Some(false)` is rejected!
    {
        let unknown_job_kid = FakeProc {
            instance_id: 8001,
            pid: 801,
            ppid: 100,
            exe_name: "unknown.exe".to_string(),
            identity: Some(ProcessIdentity {
                pid: 801,
                creation_time_100ns: 1_100,
                image_path: Some(PathBuf::from(r"C:\nsh\unknown.exe")),
            }),
            exit_time_100ns: None,
            in_job: None,
            hide_from_live_parent: false,
        };
        let ops = FakeProcessOps::new(
            vec![
                (100, 1, "nsh.exe".to_string()),
                (801, 100, "unknown.exe".to_string()),
            ],
            vec![root_proc, unknown_job_kid],
            vec![],
        );
        let mut tracked: HashMap<u32, TrackedDescendant<FakeHandle>> = HashMap::new();
        sample_verified_descendants_with_ops(
            &ops,
            100,
            Some(&root_handle),
            Some(&root_id),
            true,
            &mut tracked,
        );
        assert!(
            tracked.is_empty(),
            "job-active mode must reject candidates whose Job membership cannot be confirmed"
        );
    }
}

#[test]
fn r3_staging_gate_take_load_rejects_after_evaluate_take_without_publishing() {
    let tmp = TempDir::new().unwrap();
    let out_parent = tmp.path().join("staging-gate-parent");
    std::fs::create_dir_all(&out_parent).unwrap();
    let sibling = out_parent.join("keep-sibling.txt");
    std::fs::write(&sibling, "preserve-me").unwrap();

    let out_dir = out_parent.join("rejected-take");
    let staging_dir = out_parent.join(".rejected-take.staging-gate");
    std::fs::create_dir_all(staging_dir.join("frames")).unwrap();

    let box_px = PixelRect {
        x: 10,
        y: 10,
        width: 60,
        height: 40,
    };
    let mut b = SyntheticShotBuilder::new("staging-gate", 20, 120.0, 90.0, 120, 90, None);
    b.capture_with(100, &[], |app_ms, _| {
        paint_scene(
            120,
            90,
            [255, 255, 255, 255],
            box_px,
            [(40 + app_ms).min(255) as u8, 120, 240, 255],
        )
    });
    let (mut events, images) = b.finish();
    assert_eq!(images.len(), 2);
    for (rel, img) in &images {
        img.save(staging_dir.join(rel)).unwrap();
    }

    // Inject an invariant violation that passes `build_manifest_from_events` AND `evaluate_take`
    // (both PNGs exist with matching 120x90 dimensions), so rejection proves execution actually
    // reached the pre-publish `Take::load(staging_dir)` gate!
    let mut mutated = false;
    for ev in &mut events {
        if let WireEventPayload::Sample {
            sample_id: 1,
            raw_app_ms,
            ..
        } = &mut ev.payload
        {
            assert_eq!(*raw_app_ms, 50);
            *raw_app_ms = 51;
            mutated = true;
        }
    }
    assert!(mutated, "expected sample #1 event");

    let err = {
        let mut guard = StagingDirGuard::new(staging_dir.clone());
        publish_take_and_video_from_events(
            &staging_dir,
            &out_dir,
            &mut guard,
            &events,
            "examples/staging-gate.reel.ts".to_string(),
            test_env_seed("v2"),
            "ffmpeg",
            true,
        )
        .unwrap_err()
    };

    assert!(
        matches!(err, ReelError::InvalidTake(_)),
        "expected InvalidTake from staging Take::load gate, got: {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("sample #1 app_ms (50) + warmup_ms (0) != raw_app_ms (51)"),
        "expected exact Take::load clock-invariant rejection, got: {msg}"
    );
    assert!(!out_dir.exists(), "invalid take must never be published");
    assert!(
        !staging_dir.exists(),
        "staging directory must be cleaned up on pre-publish gate failure"
    );
    assert_eq!(std::fs::read_to_string(&sibling).unwrap(), "preserve-me");
}
