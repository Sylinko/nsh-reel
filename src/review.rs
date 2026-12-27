//! Offline `Take` loading, integrity validation, streaming raw-pixel motion review,
//! checkpoint distinctness evaluation, and review contact sheet generation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use image::RgbaImage;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::model::{
    ActionRecord, DEFAULT_MIN_CHANGED_RATIO, DEFAULT_MIN_MEAN_DELTA, DEFAULT_PIXEL_TOLERANCE,
    DEFAULT_REGION_CHANGE_RATIO, EnvironmentInfo, MIN_SUPPORTED_TAKE_FORMAT_VERSION, MarkerRecord,
    PixelRect, ReelError, RegionMetrics, ReviewCheck, ReviewFinding, ReviewKeyFrame, ReviewStatus,
    SampleKind, TAKE_FORMAT_VERSION, TakeManifest, TakeReview,
};
use crate::render;
use crate::timeline::{
    action_links, encoded_duration_ms, first_frame_at_or_after, frame_start_ms, frame_start_num_ms,
    grid_frame_clock_reel_ms, grid_frame_clock_reel_ms_v1_rounded, map_logical_point_to_pixels,
    map_logical_rect_to_pixels, resolve_exact_marker_sample, total_frame_count,
};

/// A validated, self-contained recorded Take loaded from disk.
#[derive(Debug, Clone)]
pub struct Take {
    pub dir: PathBuf,
    pub manifest: TakeManifest,
}

impl Take {
    /// Loads and strictly validates a persisted Take directory from `<dir>/take.json`.
    /// Works after moving the Take directory anywhere on disk because all sample references
    /// are resolved relative to `dir`. For v1/v2 the format version describes the source;
    /// action links and review results are refreshed in memory without rewriting the Take.
    pub fn load(dir: impl AsRef<Path>) -> Result<Self, ReelError> {
        let dir = dir.as_ref().to_path_buf();
        let manifest_path = dir.join("take.json");
        if !manifest_path.is_file() {
            return Err(ReelError::InvalidTake(format!(
                "missing manifest file '{}'",
                manifest_path.display()
            )));
        }
        let raw = std::fs::read_to_string(&manifest_path).map_err(|err| {
            ReelError::InvalidTake(format!(
                "failed to read '{}': {err}",
                manifest_path.display()
            ))
        })?;
        // Tolerate optional UTF-8 BOM written by Windows PowerShell 5.1 `Set-Content -Encoding utf8`.
        let json_str = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let mut manifest: TakeManifest = serde_json::from_str(json_str).map_err(|err| {
            ReelError::InvalidTake(format!(
                "failed to parse '{}': {err}",
                manifest_path.display()
            ))
        })?;

        let marker_samples = validate_recorded_take(&dir, &manifest)?;
        if manifest.format_version < 3 {
            // Never use a corrected verdict to excuse corrupt evidence in an older recording.
            for action in &mut manifest.actions {
                (
                    action.pre_sample_id,
                    action.post_sample_id,
                    action.frame_index,
                ) = action_links(
                    &manifest.samples,
                    &manifest.frames,
                    action.id,
                    action.reel_ms,
                    manifest.shot.fps,
                );
            }
            let current = compute_review_evidence(&dir, &manifest, &marker_samples, false)?;
            current.apply_to(&mut manifest);
        }
        Ok(Self { dir, manifest })
    }

    /// Resolves a sample's PNG path relative to this Take's directory.
    pub fn sample_path(&self, sample_id: usize) -> Result<PathBuf, ReelError> {
        let sample = self.manifest.samples.get(sample_id).ok_or_else(|| {
            ReelError::InvalidTake(format!(
                "sample_id {sample_id} out of range (samples={})",
                self.manifest.samples.len()
            ))
        })?;
        Ok(self.dir.join(&sample.rel_path))
    }

    /// Renders a review contact sheet from this Take's raw source PNGs without modifying
    /// `take.json` or any source PNGs. Refuses to overwrite an existing `out_path`.
    pub fn render_review_sheet(&self, out_path: impl AsRef<Path>) -> Result<(), ReelError> {
        let out_path = out_path.as_ref();
        if out_path.exists() {
            return Err(ReelError::OutputExists {
                path: out_path.to_path_buf(),
            });
        }
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        render::render_contact_sheet(&self.dir, &self.manifest, out_path)
    }
}

fn validate_action_geometry(action: &ActionRecord, env: &EnvironmentInfo) -> Result<(), ReelError> {
    let label = format!("action #{} ('{}')", action.id, action.selector);
    let bounds = action.logical_bounds;
    let expected_bounds = map_logical_rect_to_pixels(
        bounds,
        Default::default(),
        env.scale_x,
        env.scale_y,
        env.frame_px,
        &label,
    )
    .map_err(|err| ReelError::InvalidTake(format!("{label} has invalid logical_bounds: {err}")))?;
    if action.pixel_bounds != expected_bounds {
        return Err(ReelError::InvalidTake(format!(
            "{label} pixel_bounds {:?} conflict with logical_bounds mapping {expected_bounds:?}",
            action.pixel_bounds
        )));
    }

    // PressOptions.position may choose an off-center point. Check it in logical space,
    // before the rectangle is clipped to the viewport and rounded to physical pixels.
    let point = action.click_logical;
    if !(bounds.x..=bounds.x + bounds.width).contains(&point.x)
        || !(bounds.y..=bounds.y + bounds.height).contains(&point.y)
    {
        return Err(ReelError::InvalidTake(format!(
            "{label} click_logical {point:?} is outside logical_bounds {bounds:?}"
        )));
    }
    let expected_point = map_logical_point_to_pixels(point, env.scale_x, env.scale_y);
    if action.click_pixel != expected_point {
        return Err(ReelError::InvalidTake(format!(
            "{label} click_pixel {:?} conflicts with click_logical mapping {expected_point:?}",
            action.click_pixel
        )));
    }
    Ok(())
}

/// Validates manifest invariants, sample PNG existence, SHA-256 digests, and exact `frame_px`
/// dimensions, frame-to-sample causal/time/reuse consistency, action/marker anchors, watched
/// region bounds, and persisted review verdict/pixel-evidence/key-frame consistency.
///
/// Checks the on-disk manifest using its original format's evidence rules.
pub fn validate_take_integrity(dir: &Path, manifest: &TakeManifest) -> Result<(), ReelError> {
    validate_recorded_take(dir, manifest).map(|_| ())
}

fn validate_recorded_take(
    dir: &Path,
    manifest: &TakeManifest,
) -> Result<Vec<Option<usize>>, ReelError> {
    if !(MIN_SUPPORTED_TAKE_FORMAT_VERSION..=TAKE_FORMAT_VERSION).contains(&manifest.format_version)
    {
        return Err(ReelError::InvalidTake(format!(
            "unsupported take format_version {} (supported versions: {}..={})",
            manifest.format_version, MIN_SUPPORTED_TAKE_FORMAT_VERSION, TAKE_FORMAT_VERSION
        )));
    }
    if !manifest.complete {
        return Err(ReelError::InvalidTake(
            "take manifest has complete=false (recording did not finish cleanly)".to_string(),
        ));
    }
    if manifest.shot.fps == 0 || manifest.shot.fps > 1000 {
        return Err(ReelError::InvalidTake(format!(
            "shot.fps ({}) must be in 1..=1000",
            manifest.shot.fps
        )));
    }
    if manifest.shot.scripted_duration_ms == 0 {
        return Err(ReelError::InvalidTake(
            "shot.scripted_duration_ms must be positive".to_string(),
        ));
    }
    if manifest.samples.is_empty() {
        return Err(ReelError::InvalidTake(
            "take manifest contains zero samples".to_string(),
        ));
    }
    if manifest.frames.is_empty() {
        return Err(ReelError::InvalidTake(
            "take manifest contains zero frames".to_string(),
        ));
    }
    let expected_frame_count =
        total_frame_count(manifest.shot.scripted_duration_ms, manifest.shot.fps);
    if manifest.shot.frame_count != expected_frame_count
        || manifest.frames.len() != expected_frame_count
    {
        return Err(ReelError::InvalidTake(format!(
            "frame count mismatch for scripted_duration_ms={} @ {} fps: shot.frame_count={}, frames.len()={}, expected {}",
            manifest.shot.scripted_duration_ms,
            manifest.shot.fps,
            manifest.shot.frame_count,
            manifest.frames.len(),
            expected_frame_count
        )));
    }
    let expected_encoded_ms = encoded_duration_ms(manifest.shot.frame_count, manifest.shot.fps);
    if (manifest.shot.encoded_duration_ms - expected_encoded_ms).abs() > 1e-3 {
        return Err(ReelError::InvalidTake(format!(
            "shot.encoded_duration_ms ({}) does not match frame_count={} @ {} fps ({expected_encoded_ms})",
            manifest.shot.encoded_duration_ms, manifest.shot.frame_count, manifest.shot.fps
        )));
    }
    let env = &manifest.environment;
    let expected_w = env.frame_px.width;
    let expected_h = env.frame_px.height;
    if expected_w == 0 || expected_h == 0 {
        return Err(ReelError::InvalidTake(format!(
            "invalid frame_px dimensions {}x{}",
            expected_w, expected_h
        )));
    }
    let viewport = env.viewport_pt;
    if !viewport.width.is_finite()
        || !viewport.height.is_finite()
        || viewport.width <= 0.0
        || viewport.height <= 0.0
        || viewport.width != manifest.shot.width_pt
        || viewport.height != manifest.shot.height_pt
    {
        return Err(ReelError::InvalidTake(format!(
            "invalid viewport_pt {viewport:?} for shot {}x{} pt",
            manifest.shot.width_pt, manifest.shot.height_pt
        )));
    }
    for (axis, scale, expected) in [
        ("x", env.scale_x, f64::from(expected_w) / viewport.width),
        ("y", env.scale_y, f64::from(expected_h) / viewport.height),
    ] {
        if !scale.is_finite() || scale != expected {
            return Err(ReelError::InvalidTake(format!(
                "scale_{axis} {scale} conflicts with frame_px / viewport_pt ({expected})"
            )));
        }
    }

    // Legacy R1 v1 layout detection: strictly requires `format_version == 1` AND complete
    // absence of `seq` and v1-R2 marker link fields across the entire manifest. Partial
    // omission in a newer v1 or any v2 manifest never triggers legacy compatibility.
    let is_legacy_v1 = manifest.format_version == 1
        && manifest.samples.iter().all(|s| s.seq == 0)
        && manifest.actions.iter().all(|a| a.seq == 0)
        && manifest.markers.iter().all(|m| {
            m.seq == 0
                && m.sample_id.is_none()
                && m.anchor_action_id.is_none()
                && m.since_anchor_ms.is_none()
        });

    if !is_legacy_v1 {
        for s in &manifest.samples {
            if s.seq == 0 {
                return Err(ReelError::InvalidTake(format!(
                    "sample #{} is missing causal seq metadata (format_version={})",
                    s.id, manifest.format_version
                )));
            }
        }
        for a in &manifest.actions {
            if a.seq == 0 {
                return Err(ReelError::InvalidTake(format!(
                    "action #{} ('{}') is missing causal seq metadata (format_version={})",
                    a.id, a.selector, manifest.format_version
                )));
            }
        }
        for m in &manifest.markers {
            if m.seq == 0 {
                return Err(ReelError::InvalidTake(format!(
                    "marker '{}' is missing causal seq metadata (format_version={})",
                    m.name, manifest.format_version
                )));
            }
        }
    }

    // 1. Validate action indexing, geometry, and monotonic clock order.
    for (a_idx, action) in manifest.actions.iter().enumerate() {
        if action.id != a_idx {
            return Err(ReelError::InvalidTake(format!(
                "action at index {a_idx} has mismatched id {}",
                action.id
            )));
        }
        validate_action_geometry(action, env)?;
        if action.app_ms.saturating_add(manifest.shot.warmup_ms) != action.raw_app_ms {
            return Err(ReelError::InvalidTake(format!(
                "action #{} ('{}') app_ms ({}) + warmup_ms ({}) != raw_app_ms ({})",
                action.id,
                action.selector,
                action.app_ms,
                manifest.shot.warmup_ms,
                action.raw_app_ms
            )));
        }
        if action.reel_ms > manifest.shot.scripted_duration_ms {
            return Err(ReelError::InvalidTake(format!(
                "action #{} ('{}') reel_ms {} exceeds scripted_duration_ms {}",
                action.id, action.selector, action.reel_ms, manifest.shot.scripted_duration_ms
            )));
        }
        if a_idx > 0 {
            let prev = &manifest.actions[a_idx - 1];
            if action.raw_app_ms < prev.raw_app_ms || action.reel_ms < prev.reel_ms {
                return Err(ReelError::InvalidTake(format!(
                    "action #{} timestamps (reel={} ms, raw_app={} ms) precede action #{} (reel={} ms, raw_app={} ms)",
                    action.id,
                    action.reel_ms,
                    action.raw_app_ms,
                    prev.id,
                    prev.reel_ms,
                    prev.raw_app_ms
                )));
            }
            if !is_legacy_v1 && action.seq <= prev.seq {
                return Err(ReelError::InvalidTake(format!(
                    "action #{} seq {} does not strictly follow action #{} seq {}",
                    action.id, action.seq, prev.id, prev.seq
                )));
            }
        }
    }

    // 2. Validate samples: IDs, order, timestamps, action epoch, PNG dimensions, SHA-256,
    // and consecutive sample pixel equality (O(1) RAM: at most 2 decoded PNGs resident).
    let mut prev_sample_img: Option<RgbaImage> = None;
    for (idx, sample) in manifest.samples.iter().enumerate() {
        if sample.id != idx || sample.order != idx {
            return Err(ReelError::InvalidTake(format!(
                "sample at index {idx} has mismatched id={} or order={}",
                sample.id, sample.order
            )));
        }
        if sample.app_ms.saturating_add(manifest.shot.warmup_ms) != sample.raw_app_ms {
            return Err(ReelError::InvalidTake(format!(
                "sample #{} app_ms ({}) + warmup_ms ({}) != raw_app_ms ({})",
                sample.id, sample.app_ms, manifest.shot.warmup_ms, sample.raw_app_ms
            )));
        }
        if sample.reel_ms >= manifest.shot.scripted_duration_ms {
            return Err(ReelError::InvalidTake(format!(
                "sample #{} reel_ms ({}) is outside [0, {})",
                sample.id, sample.reel_ms, manifest.shot.scripted_duration_ms
            )));
        }
        if sample.kind != SampleKind::Grid && sample.grid_start_num_ms.is_some() {
            return Err(ReelError::InvalidTake(format!(
                "non-grid sample #{} (kind={:?}) must not carry grid_start_num_ms {:?}",
                sample.id, sample.kind, sample.grid_start_num_ms
            )));
        }
        if idx > 0 {
            let prev = &manifest.samples[idx - 1];
            if sample.raw_app_ms < prev.raw_app_ms
                || sample.app_ms < prev.app_ms
                || sample.reel_ms < prev.reel_ms
            {
                return Err(ReelError::InvalidTake(format!(
                    "sample #{} timestamps (reel={} ms, app={} ms) regress behind sample #{} (reel={} ms, app={} ms)",
                    sample.id, sample.reel_ms, sample.app_ms, prev.id, prev.reel_ms, prev.app_ms
                )));
            }
            if sample.anchor_action_id < prev.anchor_action_id {
                return Err(ReelError::InvalidTake(format!(
                    "sample #{} anchor_action_id {:?} regresses behind sample #{} {:?}",
                    sample.id, sample.anchor_action_id, prev.id, prev.anchor_action_id
                )));
            }
            if !is_legacy_v1 && sample.seq <= prev.seq {
                return Err(ReelError::InvalidTake(format!(
                    "sample #{} seq {} does not strictly follow sample #{} seq {}",
                    sample.id, sample.seq, prev.id, prev.seq
                )));
            }
        }
        match sample.anchor_action_id {
            Some(aid) => {
                let act = manifest.actions.get(aid).ok_or_else(|| {
                    ReelError::InvalidTake(format!(
                        "sample #{} references out-of-range anchor_action_id {aid}",
                        sample.id
                    ))
                })?;
                if sample.raw_app_ms < act.raw_app_ms || sample.reel_ms < act.reel_ms {
                    return Err(ReelError::InvalidTake(format!(
                        "sample #{} (reel={} ms, raw_app={} ms) precedes its anchor action #{} (reel={} ms, raw_app={} ms)",
                        sample.id,
                        sample.reel_ms,
                        sample.raw_app_ms,
                        act.id,
                        act.reel_ms,
                        act.raw_app_ms
                    )));
                }
                if !is_legacy_v1 && sample.seq <= act.seq {
                    return Err(ReelError::InvalidTake(format!(
                        "sample #{} seq {} does not follow its anchor action #{} seq {}",
                        sample.id, sample.seq, act.id, act.seq
                    )));
                }
                let expected_since = sample.app_ms as i64 - act.app_ms as i64;
                if sample.since_anchor_ms != Some(expected_since) {
                    return Err(ReelError::InvalidTake(format!(
                        "sample #{} since_anchor_ms {:?} conflicts with app_ms {} vs action #{} app_ms {} (expected {expected_since})",
                        sample.id, sample.since_anchor_ms, sample.app_ms, act.id, act.app_ms
                    )));
                }
            }
            None => {
                if sample.since_anchor_ms.is_some() {
                    return Err(ReelError::InvalidTake(format!(
                        "sample #{} has anchor_action_id=null but non-null since_anchor_ms {:?}",
                        sample.id, sample.since_anchor_ms
                    )));
                }
            }
        }

        validate_relative_path(&sample.rel_path)?;
        let png_path = dir.join(&sample.rel_path);
        if !png_path.is_file() {
            return Err(ReelError::InvalidTake(format!(
                "missing sample PNG '{}' for sample #{}",
                sample.rel_path, sample.id
            )));
        }
        let bytes = std::fs::read(&png_path).map_err(|err| {
            ReelError::InvalidTake(format!(
                "failed to read sample PNG '{}' for sample #{}: {err}",
                sample.rel_path, sample.id
            ))
        })?;
        if sample.sha256.is_empty() {
            return Err(ReelError::InvalidTake(format!(
                "sample #{} ('{}') is missing its sha256 digest",
                sample.id, sample.rel_path
            )));
        }
        let actual_sha = sha256_hex(&bytes);
        if actual_sha != sample.sha256 {
            return Err(ReelError::InvalidTake(format!(
                "sample #{} ('{}') sha256 mismatch: manifest recorded {}, file is {actual_sha}",
                sample.id, sample.rel_path, sample.sha256
            )));
        }
        let img = image::load_from_memory(&bytes)
            .map_err(|err| {
                ReelError::InvalidTake(format!(
                    "corrupt or unreadable PNG '{}' for sample #{}: {err}",
                    sample.rel_path, sample.id
                ))
            })?
            .to_rgba8();
        if img.width() != expected_w || img.height() != expected_h {
            return Err(ReelError::InvalidTake(format!(
                "sample #{} ('{}') has dimensions {}x{}, expected {}x{}",
                sample.id,
                sample.rel_path,
                img.width(),
                img.height(),
                expected_w,
                expected_h
            )));
        }
        let expected_same_as_prev = match &prev_sample_img {
            Some(prev) => prev.as_raw() == img.as_raw(),
            None => false,
        };
        if sample.same_pixels_as_prev_sample != expected_same_as_prev {
            return Err(ReelError::InvalidTake(format!(
                "sample #{} ('{}') same_pixels_as_prev_sample={} conflicts with raw PNG comparison ({expected_same_as_prev})",
                sample.id, sample.rel_path, sample.same_pixels_as_prev_sample
            )));
        }
        prev_sample_img = Some(img);
    }
    drop(prev_sample_img);

    // 3. Validate output frames against sample timing, order, sample kind, and hold reuse rules.
    let mut sample_frame_uses: Vec<Vec<usize>> = vec![Vec::new(); manifest.samples.len()];
    for (idx, frame) in manifest.frames.iter().enumerate() {
        if frame.index != idx {
            return Err(ReelError::InvalidTake(format!(
                "frame at index {idx} has mismatched index {}",
                frame.index
            )));
        }
        let expected_num = frame_start_num_ms(idx);
        let expected_start = frame_start_ms(idx, manifest.shot.fps);
        if frame.start_num_ms != expected_num || (frame.start_ms - expected_start).abs() > 1e-3 {
            return Err(ReelError::InvalidTake(format!(
                "frame #{} start timing ({} ms, num={}) does not match grid position ({expected_start} ms, num={expected_num})",
                frame.index, frame.start_ms, frame.start_num_ms
            )));
        }
        let sample = manifest.samples.get(frame.sample_id).ok_or_else(|| {
            ReelError::InvalidTake(format!(
                "frame #{} references out-of-range sample_id {} (samples={})",
                frame.index,
                frame.sample_id,
                manifest.samples.len()
            ))
        })?;
        if sample.kind == SampleKind::Extra {
            return Err(ReelError::InvalidTake(format!(
                "frame #{} references extra-only sample #{} ('{}'), which cannot own an output frame",
                frame.index, sample.id, sample.rel_path
            )));
        }
        if frame.app_ms != sample.app_ms {
            return Err(ReelError::InvalidTake(format!(
                "frame #{} (start {:.0} ms, app_ms {}) conflicts with sample #{} ('{}', reel_ms {}, app_ms {})",
                frame.index,
                frame.start_ms,
                frame.app_ms,
                sample.id,
                sample.rel_path,
                sample.reel_ms,
                sample.app_ms
            )));
        }
        if frame.since_last_action_ms != sample.since_anchor_ms {
            return Err(ReelError::InvalidTake(format!(
                "frame #{} since_last_action_ms {:?} conflicts with sample #{} ('{}') since_anchor_ms {:?}",
                frame.index,
                frame.since_last_action_ms,
                sample.id,
                sample.rel_path,
                sample.since_anchor_ms
            )));
        }
        if idx == 0 {
            if frame.reused_sample {
                return Err(ReelError::InvalidTake(
                    "frame #0 cannot have reused_sample=true".to_string(),
                ));
            }
        } else {
            let prev = &manifest.frames[idx - 1];
            if frame.sample_id < prev.sample_id {
                return Err(ReelError::InvalidTake(format!(
                    "frame #{} (start {:.0} ms) references sample #{} ('{}'), regressing behind frame #{} sample #{}",
                    frame.index,
                    frame.start_ms,
                    sample.id,
                    sample.rel_path,
                    prev.index,
                    prev.sample_id
                )));
            }
            if frame.sample_id == prev.sample_id {
                if sample.kind != SampleKind::Hold {
                    return Err(ReelError::InvalidTake(format!(
                        "frame #{} reuses non-hold sample #{} ('{}', kind={:?})",
                        frame.index, sample.id, sample.rel_path, sample.kind
                    )));
                }
                if !frame.reused_sample {
                    return Err(ReelError::InvalidTake(format!(
                        "frame #{} repeats sample #{} from frame #{} without reused_sample=true",
                        frame.index, sample.id, prev.index
                    )));
                }
                if frame.pixels_changed {
                    return Err(ReelError::InvalidTake(format!(
                        "frame #{} has reused_sample=true (sample #{}) but pixels_changed=true",
                        frame.index, sample.id
                    )));
                }
            } else if frame.reused_sample {
                return Err(ReelError::InvalidTake(format!(
                    "frame #{} introduces sample #{} ('{}') but marks reused_sample=true",
                    frame.index, sample.id, sample.rel_path
                )));
            }
        }

        match sample.kind {
            SampleKind::Grid => {
                if frame.reused_sample {
                    return Err(ReelError::InvalidTake(format!(
                        "frame #{} references grid sample #{} with reused_sample=true",
                        frame.index, sample.id
                    )));
                }
                let expected_clock_reel = if manifest.format_version == 1 {
                    grid_frame_clock_reel_ms_v1_rounded(frame.index, manifest.shot.fps)
                } else {
                    grid_frame_clock_reel_ms(frame.index, manifest.shot.fps)
                };
                if sample.reel_ms != expected_clock_reel {
                    return Err(ReelError::InvalidTake(format!(
                        "frame #{} (exact start {:.3} ms) conflicts with grid sample #{} ('{}') reel_ms {} (expected {expected_clock_reel} ms for format_version={})",
                        frame.index,
                        frame.start_ms,
                        sample.id,
                        sample.rel_path,
                        sample.reel_ms,
                        manifest.format_version
                    )));
                }
                if manifest.format_version >= 2 {
                    if sample.grid_start_num_ms != Some(frame.start_num_ms) {
                        return Err(ReelError::InvalidTake(format!(
                            "grid sample #{} grid_start_num_ms ({:?}) conflicts with frame #{} start_num_ms ({}) in format_version={}",
                            sample.id,
                            sample.grid_start_num_ms,
                            frame.index,
                            frame.start_num_ms,
                            manifest.format_version
                        )));
                    }
                } else if let Some(grid_num) = sample.grid_start_num_ms
                    && grid_num != frame.start_num_ms
                {
                    return Err(ReelError::InvalidTake(format!(
                        "grid sample #{} grid_start_num_ms ({grid_num}) conflicts with frame #{} start_num_ms ({})",
                        sample.id, frame.index, frame.start_num_ms
                    )));
                }
            }
            SampleKind::Hold => {
                if !frame.reused_sample {
                    let expected_first = first_frame_at_or_after(sample.reel_ms, manifest.shot.fps);
                    if frame.index != expected_first {
                        return Err(ReelError::InvalidTake(format!(
                            "frame #{} starts hold sample #{} ('{}', reel_ms {}), expected frame #{}",
                            frame.index, sample.id, sample.rel_path, sample.reel_ms, expected_first
                        )));
                    }
                }
            }
            SampleKind::Extra => unreachable!("checked above"),
        }

        let uses = &mut sample_frame_uses[sample.id];
        if let Some(&last_use) = uses.last()
            && idx != last_use + 1
        {
            return Err(ReelError::InvalidTake(format!(
                "frame #{} non-contiguously reuses sample #{} ('{}') previously used at frame #{last_use}",
                frame.index, sample.id, sample.rel_path
            )));
        }
        uses.push(idx);
        if sample.kind == SampleKind::Grid && uses.len() > 1 {
            return Err(ReelError::InvalidTake(format!(
                "grid sample #{} ('{}') cannot be shared across frames {:?}",
                sample.id, sample.rel_path, uses
            )));
        }
    }

    // 3b. Enforce sample kind <-> output frame cardinality (e.g. a grid sample MUST back 1 frame).
    for sample in &manifest.samples {
        let uses = &sample_frame_uses[sample.id];
        match sample.kind {
            SampleKind::Grid => {
                if uses.len() != 1 {
                    return Err(ReelError::InvalidTake(format!(
                        "grid sample #{} ('{}', reel_ms={}) backs {} output frames (expected exactly 1)",
                        sample.id,
                        sample.rel_path,
                        sample.reel_ms,
                        uses.len()
                    )));
                }
            }
            SampleKind::Extra => {
                if !uses.is_empty() {
                    return Err(ReelError::InvalidTake(format!(
                        "extra sample #{} ('{}') unexpectedly backs frames {:?}",
                        sample.id, sample.rel_path, uses
                    )));
                }
            }
            SampleKind::Hold => {
                if uses.is_empty() {
                    // A positive-duration hold starting on an exact grid boundary must cover at
                    // least one output frame; only a sub-grid hold can legitimately back 0 frames.
                    let on_grid =
                        (u128::from(sample.reel_ms) * u128::from(manifest.shot.fps)) % 1000 == 0;
                    if on_grid {
                        return Err(ReelError::InvalidTake(format!(
                            "hold sample #{} ('{}', reel_ms={}) starts on a grid boundary but backs zero output frames",
                            sample.id, sample.rel_path, sample.reel_ms
                        )));
                    }
                    let next_fi = first_frame_at_or_after(sample.reel_ms, manifest.shot.fps);
                    if next_fi < manifest.frames.len()
                        && manifest.frames[next_fi].sample_id <= sample.id
                    {
                        return Err(ReelError::InvalidTake(format!(
                            "hold sample #{} ('{}', reel_ms={}) has no frames, but next frame #{next_fi} references earlier/same sample #{}",
                            sample.id,
                            sample.rel_path,
                            sample.reel_ms,
                            manifest.frames[next_fi].sample_id
                        )));
                    }
                }
            }
        }
    }

    // 4. Validate action pre/post sample references and post-action frame_index.
    for action in &manifest.actions {
        if let Some(pre) = action.pre_sample_id {
            let s = manifest.samples.get(pre).ok_or_else(|| {
                ReelError::InvalidTake(format!(
                    "action #{} pre_sample_id {pre} out of range",
                    action.id
                ))
            })?;
            if s.raw_app_ms > action.raw_app_ms || s.reel_ms > action.reel_ms {
                return Err(ReelError::InvalidTake(format!(
                    "action #{} ('{}') pre_sample_id #{pre} occurs after action timestamp",
                    action.id, action.selector
                )));
            }
            if s.anchor_action_id.is_some_and(|aid| aid >= action.id) {
                return Err(ReelError::InvalidTake(format!(
                    "action #{} ('{}') pre_sample_id #{pre} already carries post-action anchor {:?}",
                    action.id, action.selector, s.anchor_action_id
                )));
            }
        }
        if let Some(post) = action.post_sample_id {
            let s = manifest.samples.get(post).ok_or_else(|| {
                ReelError::InvalidTake(format!(
                    "action #{} post_sample_id {post} out of range",
                    action.id
                ))
            })?;
            if s.raw_app_ms < action.raw_app_ms || s.reel_ms < action.reel_ms {
                return Err(ReelError::InvalidTake(format!(
                    "action #{} ('{}') post_sample_id #{post} precedes action timestamp",
                    action.id, action.selector
                )));
            }
            if !s.anchor_action_id.is_some_and(|aid| aid >= action.id) {
                return Err(ReelError::InvalidTake(format!(
                    "action #{} ('{}') post_sample_id #{post} lacks post-action anchor (got {:?})",
                    action.id, action.selector, s.anchor_action_id
                )));
            }
        }
        let expected_fi = if manifest.format_version >= 3 {
            let (pre, post, frame) = action_links(
                &manifest.samples,
                &manifest.frames,
                action.id,
                action.reel_ms,
                manifest.shot.fps,
            );
            if (action.pre_sample_id, action.post_sample_id) != (pre, post) {
                return Err(ReelError::InvalidTake(format!(
                    "action #{} ('{}') pre_sample_id {:?} / post_sample_id {:?} conflict with the adjacent action epochs (expected {pre:?} / {post:?})",
                    action.id, action.selector, action.pre_sample_id, action.post_sample_id
                )));
            }
            frame
        } else {
            if !is_legacy_v1 {
                let expected_pre = manifest
                    .samples
                    .iter()
                    .rev()
                    .find(|s| s.seq < action.seq)
                    .map(|s| s.id);
                let expected_post = manifest
                    .samples
                    .iter()
                    .find(|s| s.seq > action.seq)
                    .map(|s| s.id);
                if action.pre_sample_id != expected_pre {
                    return Err(ReelError::InvalidTake(format!(
                        "action #{} ('{}') pre_sample_id {:?} conflicts with causal sample sequence (expected {:?})",
                        action.id, action.selector, action.pre_sample_id, expected_pre
                    )));
                }
                if action.post_sample_id != expected_post {
                    return Err(ReelError::InvalidTake(format!(
                        "action #{} ('{}') post_sample_id {:?} conflicts with causal sample sequence (expected {:?})",
                        action.id, action.selector, action.post_sample_id, expected_post
                    )));
                }
            }
            let candidate_fi = first_frame_at_or_after(action.reel_ms, manifest.shot.fps);
            if candidate_fi < manifest.frames.len()
                && action
                    .post_sample_id
                    .is_some_and(|post_id| manifest.frames[candidate_fi].sample_id >= post_id)
            {
                Some(candidate_fi)
            } else {
                None
            }
        };
        if action.frame_index != expected_fi {
            return Err(ReelError::InvalidTake(format!(
                "action #{} ('{}' @ {} ms) frame_index {:?} conflicts with post-action output grid (expected {:?})",
                action.id, action.selector, action.reel_ms, action.frame_index, expected_fi
            )));
        }
    }

    // 5. Validate markers against warmup clock, causal sequence, sample evidence, and grid.
    let mut effective_marker_samples: Vec<Option<usize>> =
        Vec::with_capacity(manifest.markers.len());
    for (m_idx, marker) in manifest.markers.iter().enumerate() {
        let is_pre_warmup = marker.raw_app_ms < manifest.shot.warmup_ms;
        if is_pre_warmup {
            if marker.app_ms != 0
                || marker.reel_ms != 0
                || marker.anchor_action_id.is_some()
                || marker.since_anchor_ms.is_some()
                || marker.sample_id.is_some()
                || marker.frame_index.is_some()
            {
                return Err(ReelError::InvalidTake(format!(
                    "pre-warmup marker '{}' (raw_app_ms={} < warmup_ms={}) must have app_ms=0, reel_ms=0, and no anchor/sample/frame link",
                    marker.name, marker.raw_app_ms, manifest.shot.warmup_ms
                )));
            }
        } else if marker.app_ms.saturating_add(manifest.shot.warmup_ms) != marker.raw_app_ms {
            return Err(ReelError::InvalidTake(format!(
                "marker '{}' app_ms ({}) + warmup_ms ({}) != raw_app_ms ({})",
                marker.name, marker.app_ms, manifest.shot.warmup_ms, marker.raw_app_ms
            )));
        }
        if marker.reel_ms > manifest.shot.scripted_duration_ms {
            return Err(ReelError::InvalidTake(format!(
                "marker '{}' reel_ms {} exceeds scripted_duration_ms {}",
                marker.name, marker.reel_ms, manifest.shot.scripted_duration_ms
            )));
        }
        if m_idx > 0 {
            let prev = &manifest.markers[m_idx - 1];
            if marker.raw_app_ms < prev.raw_app_ms || marker.reel_ms < prev.reel_ms {
                return Err(ReelError::InvalidTake(format!(
                    "marker '{}' (reel={} ms, raw_app={} ms) regresses behind marker '{}' (reel={} ms, raw_app={} ms)",
                    marker.name,
                    marker.reel_ms,
                    marker.raw_app_ms,
                    prev.name,
                    prev.reel_ms,
                    prev.raw_app_ms
                )));
            }
            if !is_legacy_v1 && marker.seq <= prev.seq {
                return Err(ReelError::InvalidTake(format!(
                    "marker '{}' seq {} does not strictly follow marker '{}' seq {}",
                    marker.name, marker.seq, prev.name, prev.seq
                )));
            }
        }

        if is_legacy_v1 {
            // Strictly recover effective marker sample ONLY when legacy v1 evidence matches
            // exact timestamps without fabricating sequence or borrowing neighboring frames.
            let recovered = if is_pre_warmup {
                None
            } else if let Some(fi) = marker.frame_index {
                let expected_fi = first_frame_at_or_after(marker.reel_ms, manifest.shot.fps);
                let frame = manifest.frames.get(fi).ok_or_else(|| {
                    ReelError::InvalidTake(format!(
                        "legacy marker '{}' references out-of-range frame_index {fi}",
                        marker.name
                    ))
                })?;
                if fi != expected_fi {
                    return Err(ReelError::InvalidTake(format!(
                        "legacy marker '{}' (reel_ms={}) frame_index {fi} does not match grid position {expected_fi}",
                        marker.name, marker.reel_ms
                    )));
                }
                let sample = &manifest.samples[frame.sample_id];
                if sample.raw_app_ms != marker.raw_app_ms
                    || sample.app_ms != marker.app_ms
                    || sample.reel_ms != marker.reel_ms
                {
                    return Err(ReelError::InvalidTake(format!(
                        "legacy marker '{}' (raw_app={} ms, app={} ms, reel={} ms) conflicts with frame #{fi} sample #{} (raw_app={} ms, app={} ms, reel={} ms)",
                        marker.name,
                        marker.raw_app_ms,
                        marker.app_ms,
                        marker.reel_ms,
                        sample.id,
                        sample.raw_app_ms,
                        sample.app_ms,
                        sample.reel_ms
                    )));
                }
                Some(sample.id)
            } else {
                let matching: Vec<usize> = manifest
                    .samples
                    .iter()
                    .filter(|s| {
                        s.raw_app_ms == marker.raw_app_ms
                            && s.app_ms == marker.app_ms
                            && s.reel_ms == marker.reel_ms
                    })
                    .map(|s| s.id)
                    .collect();
                let same_ts_action = manifest
                    .actions
                    .iter()
                    .any(|a| a.raw_app_ms == marker.raw_app_ms && a.reel_ms == marker.reel_ms);
                if matching.len() == 1 && !same_ts_action {
                    Some(matching[0])
                } else {
                    None
                }
            };
            effective_marker_samples.push(recovered);
        } else {
            match marker.anchor_action_id {
                Some(aid) => {
                    let act = manifest.actions.get(aid).ok_or_else(|| {
                        ReelError::InvalidTake(format!(
                            "marker '{}' references out-of-range anchor_action_id {aid}",
                            marker.name
                        ))
                    })?;
                    if marker.seq <= act.seq {
                        return Err(ReelError::InvalidTake(format!(
                            "marker '{}' seq {} precedes its anchor action #{} ('{}') seq {}",
                            marker.name, marker.seq, act.id, act.selector, act.seq
                        )));
                    }
                    if marker.raw_app_ms < act.raw_app_ms || marker.reel_ms < act.reel_ms {
                        return Err(ReelError::InvalidTake(format!(
                            "marker '{}' (reel={} ms, raw_app={} ms) precedes its anchor action #{} (reel={} ms, raw_app={} ms)",
                            marker.name,
                            marker.reel_ms,
                            marker.raw_app_ms,
                            act.id,
                            act.reel_ms,
                            act.raw_app_ms
                        )));
                    }
                    let expected_since = marker.app_ms as i64 - act.app_ms as i64;
                    if marker.since_anchor_ms != Some(expected_since) {
                        return Err(ReelError::InvalidTake(format!(
                            "marker '{}' since_anchor_ms {:?} conflicts with action #{} (expected {expected_since})",
                            marker.name, marker.since_anchor_ms, act.id
                        )));
                    }
                }
                None => {
                    if marker.since_anchor_ms.is_some() {
                        return Err(ReelError::InvalidTake(format!(
                            "marker '{}' has anchor_action_id=null but non-null since_anchor_ms {:?}",
                            marker.name, marker.since_anchor_ms
                        )));
                    }
                }
            }

            if let Some(sid) = marker.sample_id {
                let sample = manifest.samples.get(sid).ok_or_else(|| {
                    ReelError::InvalidTake(format!(
                        "marker '{}' references out-of-range sample_id {sid}",
                        marker.name
                    ))
                })?;
                if sample.raw_app_ms != marker.raw_app_ms
                    || sample.app_ms != marker.app_ms
                    || sample.anchor_action_id != marker.anchor_action_id
                {
                    return Err(ReelError::InvalidTake(format!(
                        "marker '{}' (raw_app={} ms, app={} ms, anchor={:?}) conflicts with sample #{} ('{}', raw_app={} ms, app={} ms, anchor={:?})",
                        marker.name,
                        marker.raw_app_ms,
                        marker.app_ms,
                        marker.anchor_action_id,
                        sample.id,
                        sample.rel_path,
                        sample.raw_app_ms,
                        sample.app_ms,
                        sample.anchor_action_id
                    )));
                }
            }

            let expected_sid = if is_pre_warmup {
                None
            } else {
                resolve_exact_marker_sample(
                    &manifest.samples,
                    marker.seq,
                    marker.raw_app_ms,
                    marker.app_ms,
                    marker.reel_ms,
                    marker.anchor_action_id,
                )
            };
            if marker.sample_id != expected_sid {
                return Err(ReelError::InvalidTake(format!(
                    "marker '{}' (seq={}, raw_app={} ms, reel={} ms) sample_id {:?} conflicts with causal sample mapping (expected {:?})",
                    marker.name,
                    marker.seq,
                    marker.raw_app_ms,
                    marker.reel_ms,
                    marker.sample_id,
                    expected_sid
                )));
            }

            let candidate_fi = first_frame_at_or_after(marker.reel_ms, manifest.shot.fps);
            let expected_marker_fi = match marker.sample_id {
                Some(sid)
                    if candidate_fi < manifest.frames.len()
                        && manifest.frames[candidate_fi].sample_id == sid =>
                {
                    Some(candidate_fi)
                }
                _ => None,
            };
            if marker.frame_index != expected_marker_fi {
                return Err(ReelError::InvalidTake(format!(
                    "marker '{}' frame_index {:?} conflicts with sample_id {:?} and timeline grid (expected {:?})",
                    marker.name, marker.frame_index, marker.sample_id, expected_marker_fi
                )));
            }
            effective_marker_samples.push(marker.sample_id);
        }
    }

    // 5b. Unified causal timeline verification across all samples, actions, and markers by `seq`.
    if !is_legacy_v1 {
        validate_unified_causal_sequence(manifest)?;
    }

    // 6. Validate watched regions and declared expectations.
    for region in &manifest.regions {
        if region.reel_ms > manifest.shot.scripted_duration_ms {
            return Err(ReelError::InvalidTake(format!(
                "watched region '{}' reel_ms {} exceeds scripted_duration_ms {}",
                region.name, region.reel_ms, manifest.shot.scripted_duration_ms
            )));
        }
        if region.logical_bounds.hidden {
            return Err(ReelError::InvalidTake(format!(
                "watched region '{}' has hidden logical_bounds",
                region.name
            )));
        }
        if region.logical_bounds.clipped {
            return Err(ReelError::InvalidTake(format!(
                "watched region '{}' has clipped=true logical_bounds",
                region.name
            )));
        }
        let r = region.pixel_bounds;
        if r.width == 0 || r.height == 0 {
            return Err(ReelError::InvalidTake(format!(
                "watched region '{}' has empty pixel_bounds ({}x{})",
                region.name, r.width, r.height
            )));
        }
        if r.x.saturating_add(r.width) > expected_w || r.y.saturating_add(r.height) > expected_h {
            return Err(ReelError::InvalidTake(format!(
                "watched region '{}' pixel_bounds ({}, {}, {}x{}) exceed frame_px {}x{}",
                region.name, r.x, r.y, r.width, r.height, expected_w, expected_h
            )));
        }
        let expected_px = map_logical_rect_to_pixels(
            region.logical_bounds.as_rect(),
            region.inset,
            manifest.environment.scale_x,
            manifest.environment.scale_y,
            manifest.environment.frame_px,
            &region.name,
        )
        .map_err(|err| {
            ReelError::InvalidTake(format!(
                "watched region '{}' logical_bounds/inset cannot map to pixel_bounds: {err}",
                region.name
            ))
        })?;
        if r != expected_px {
            return Err(ReelError::InvalidTake(format!(
                "watched region '{}' pixel_bounds ({}, {}, {}x{}) conflict with logical_bounds+inset mapping ({}, {}, {}x{})",
                region.name,
                r.x,
                r.y,
                r.width,
                r.height,
                expected_px.x,
                expected_px.y,
                expected_px.width,
                expected_px.height
            )));
        }
        if let Some(exp) = &region.expectations {
            if exp.min_changes == Some(0) {
                return Err(ReelError::InvalidTake(format!(
                    "watched region '{}' has invalid minChanges=0",
                    region.name
                )));
            }
            if let Some(ratio) = exp.region_change_ratio
                && (!ratio.is_finite() || !(0.0..=1.0).contains(&ratio))
            {
                return Err(ReelError::InvalidTake(format!(
                    "watched region '{}' has invalid regionChangeRatio ({ratio})",
                    region.name
                )));
            }
            for cp in &exp.checkpoints {
                if cp.at.trim().is_empty()
                    || cp.distinct_from.is_empty()
                    || cp.distinct_from.iter().any(|t| t.trim().is_empty())
                {
                    return Err(ReelError::InvalidTake(format!(
                        "watched region '{}' has checkpoint with empty 'at' or empty 'distinctFrom'",
                        region.name
                    )));
                }
                if let Some(delta) = cp.min_mean_delta
                    && (!delta.is_finite() || !(0.0..=255.0).contains(&delta))
                {
                    return Err(ReelError::InvalidTake(format!(
                        "watched region '{}' checkpoint '{}' has invalid minMeanDelta ({delta})",
                        region.name, cp.at
                    )));
                }
                if let Some(ratio) = cp.min_changed_ratio
                    && (!ratio.is_finite() || !(0.0..=1.0).contains(&ratio))
                {
                    return Err(ReelError::InvalidTake(format!(
                        "watched region '{}' checkpoint '{}' has invalid minChangedRatio ({ratio})",
                        region.name, cp.at
                    )));
                }
            }
        }
    }

    // 7. Validate persisted review evidence, frame pixel changes, region metrics, checks,
    // findings, and key_frames against single-source-of-truth raw-pixel recomputation.
    for finding in &manifest.review.findings {
        if let Some(fi) = finding.frame_index
            && fi >= manifest.frames.len()
        {
            return Err(ReelError::InvalidTake(format!(
                "review finding '{}' references out-of-range frame_index {fi}",
                finding.kind
            )));
        }
        if let Some(sid) = finding.sample_id {
            if sid >= manifest.samples.len() {
                return Err(ReelError::InvalidTake(format!(
                    "review finding '{}' references out-of-range sample_id {sid}",
                    finding.kind
                )));
            }
            if let Some(fi) = finding.frame_index
                && manifest.frames[fi].sample_id != sid
            {
                return Err(ReelError::InvalidTake(format!(
                    "review finding '{}' frame_index #{fi} (sample #{}) conflicts with finding.sample_id #{sid}",
                    finding.kind, manifest.frames[fi].sample_id
                )));
            }
        }
    }

    if manifest.review.key_frames.is_empty() {
        return Err(ReelError::InvalidTake(
            "review.key_frames cannot be empty in a completed take".to_string(),
        ));
    }
    let mut prev_sort_key: Option<(u128, usize, u8, usize)> = None;
    for kf in &manifest.review.key_frames {
        if kf.caption.trim().is_empty() {
            return Err(ReelError::InvalidTake(format!(
                "review key entry (frame {:?}, sample #{}) has an empty caption",
                kf.frame_index, kf.sample_id
            )));
        }
        let sort_key = match kf.frame_index {
            Some(fi) => {
                let frame = manifest.frames.get(fi).ok_or_else(|| {
                    ReelError::InvalidTake(format!(
                        "review key frame references out-of-range frame_index {fi}"
                    ))
                })?;
                if kf.sample_id != frame.sample_id {
                    return Err(ReelError::InvalidTake(format!(
                        "review key frame #{fi} references sample #{}, conflicting with frames[{fi}].sample_id #{}",
                        kf.sample_id, frame.sample_id
                    )));
                }
                if (kf.reel_ms - frame.start_ms).abs() > 1e-3
                    || kf.app_ms != frame.app_ms
                    || kf.since_last_action_ms != frame.since_last_action_ms
                {
                    return Err(ReelError::InvalidTake(format!(
                        "review key frame #{fi} timing metadata conflicts with frames[{fi}]"
                    )));
                }
                (u128::from(frame.start_num_ms), frame.sample_id, 0u8, fi)
            }
            None => {
                let sample = manifest.samples.get(kf.sample_id).ok_or_else(|| {
                    ReelError::InvalidTake(format!(
                        "inter-frame review key entry references out-of-range sample_id {}",
                        kf.sample_id
                    ))
                })?;
                if !sample_frame_uses[sample.id].is_empty() {
                    return Err(ReelError::InvalidTake(format!(
                        "review key entry for sample #{} omits frame_index, but sample #{} owns frames {:?}",
                        sample.id, sample.id, sample_frame_uses[sample.id]
                    )));
                }
                if (kf.reel_ms - sample.reel_ms as f64).abs() > 1e-3
                    || kf.app_ms != sample.app_ms
                    || kf.since_last_action_ms != sample.since_anchor_ms
                {
                    return Err(ReelError::InvalidTake(format!(
                        "inter-frame review key entry for sample #{} timing metadata conflicts with samples[{}]",
                        sample.id, sample.id
                    )));
                }
                (
                    u128::from(sample.reel_ms) * u128::from(manifest.shot.fps),
                    sample.id,
                    1u8,
                    usize::MAX,
                )
            }
        };
        if let Some(prev) = prev_sort_key
            && sort_key <= prev
        {
            return Err(ReelError::InvalidTake(format!(
                "review.key_frames are not in strictly ascending timeline order at frame_index={:?}, sample_id={}",
                kf.frame_index, kf.sample_id
            )));
        }
        prev_sort_key = Some(sort_key);
    }

    let computed = compute_review_evidence(
        dir,
        manifest,
        &effective_marker_samples,
        manifest.format_version < 3,
    )?;
    verify_persisted_review_against_computed(manifest, &computed, is_legacy_v1)?;

    Ok(effective_marker_samples)
}

fn validate_unified_causal_sequence(manifest: &TakeManifest) -> Result<(), ReelError> {
    enum CausalItem {
        Sample(usize),
        Action(usize),
        Marker(usize),
    }

    let mut events: Vec<(u64, CausalItem)> = Vec::with_capacity(
        manifest.samples.len() + manifest.actions.len() + manifest.markers.len(),
    );
    let mut seen_seq: HashSet<u64> = HashSet::new();

    for s in &manifest.samples {
        if !seen_seq.insert(s.seq) {
            return Err(ReelError::InvalidTake(format!(
                "duplicate causal seq {} on sample #{}",
                s.seq, s.id
            )));
        }
        events.push((s.seq, CausalItem::Sample(s.id)));
    }
    for a in &manifest.actions {
        if !seen_seq.insert(a.seq) {
            return Err(ReelError::InvalidTake(format!(
                "duplicate causal seq {} on action #{} ('{}')",
                a.seq, a.id, a.selector
            )));
        }
        events.push((a.seq, CausalItem::Action(a.id)));
    }
    for (idx, m) in manifest.markers.iter().enumerate() {
        if !seen_seq.insert(m.seq) {
            return Err(ReelError::InvalidTake(format!(
                "duplicate causal seq {} on marker '{}'",
                m.seq, m.name
            )));
        }
        events.push((m.seq, CausalItem::Marker(idx)));
    }

    events.sort_by_key(|(seq, _)| *seq);

    let mut last_raw_app_ms: u64 = 0;
    let mut last_app_ms: u64 = 0;
    let mut last_reel_ms: u64 = 0;
    let mut active_action_id: Option<usize> = None;

    for (seq, item) in events {
        match item {
            CausalItem::Sample(sid) => {
                let s = &manifest.samples[sid];
                if s.raw_app_ms < last_raw_app_ms
                    || s.app_ms < last_app_ms
                    || s.reel_ms < last_reel_ms
                {
                    return Err(ReelError::InvalidTake(format!(
                        "sample #{} (seq={seq}, raw_app={} ms, app={} ms, reel={} ms) violates monotonic causal timeline (previous raw_app={last_raw_app_ms}, app={last_app_ms}, reel={last_reel_ms})",
                        s.id, s.raw_app_ms, s.app_ms, s.reel_ms
                    )));
                }
                if s.anchor_action_id != active_action_id {
                    return Err(ReelError::InvalidTake(format!(
                        "sample #{} (seq={seq}) anchor_action_id {:?} conflicts with causal action epoch {:?}",
                        s.id, s.anchor_action_id, active_action_id
                    )));
                }
                last_raw_app_ms = s.raw_app_ms;
                last_app_ms = s.app_ms;
                last_reel_ms = s.reel_ms;
            }
            CausalItem::Action(aid) => {
                let a = &manifest.actions[aid];
                if a.raw_app_ms < last_raw_app_ms
                    || a.app_ms < last_app_ms
                    || a.reel_ms < last_reel_ms
                {
                    return Err(ReelError::InvalidTake(format!(
                        "action #{} ('{}', seq={seq}, raw_app={} ms, reel={} ms) violates monotonic causal timeline (previous raw_app={last_raw_app_ms}, reel={last_reel_ms})",
                        a.id, a.selector, a.raw_app_ms, a.reel_ms
                    )));
                }
                active_action_id = Some(a.id);
                last_raw_app_ms = a.raw_app_ms;
                last_app_ms = a.app_ms;
                last_reel_ms = a.reel_ms;
            }
            CausalItem::Marker(midx) => {
                let m = &manifest.markers[midx];
                if m.raw_app_ms < last_raw_app_ms
                    || m.app_ms < last_app_ms
                    || m.reel_ms < last_reel_ms
                {
                    return Err(ReelError::InvalidTake(format!(
                        "marker '{}' (seq={seq}, raw_app={} ms, app={} ms, reel={} ms) violates monotonic causal timeline (previous raw_app={last_raw_app_ms}, app={last_app_ms}, reel={last_reel_ms})",
                        m.name, m.raw_app_ms, m.app_ms, m.reel_ms
                    )));
                }
                if m.anchor_action_id != active_action_id {
                    return Err(ReelError::InvalidTake(format!(
                        "marker '{}' (seq={seq}) anchor_action_id {:?} conflicts with causal action epoch {:?}",
                        m.name, m.anchor_action_id, active_action_id
                    )));
                }
                last_raw_app_ms = m.raw_app_ms;
                last_app_ms = m.app_ms;
                last_reel_ms = m.reel_ms;
            }
        }
    }

    Ok(())
}

/// Pure read-only review evaluation result computed strictly from raw PNG pixels and
/// declared region expectations, shared by both `evaluate_take` (write path) and
/// `validate_take_integrity` (offline read/verify path).
struct ComputedReviewEvidence {
    frame_pixels_changed: Vec<bool>,
    region_metrics: Vec<RegionMetrics>,
    review: TakeReview,
}

fn verify_persisted_review_against_computed(
    manifest: &TakeManifest,
    computed: &ComputedReviewEvidence,
    is_legacy_v1: bool,
) -> Result<(), ReelError> {
    // 1. Verify frame-level `pixels_changed` matches raw pixel stream.
    for (idx, (frame, &expected_changed)) in manifest
        .frames
        .iter()
        .zip(&computed.frame_pixels_changed)
        .enumerate()
    {
        if frame.pixels_changed != expected_changed {
            return Err(ReelError::InvalidTake(format!(
                "frame #{idx} pixels_changed={} conflicts with raw PNG evaluation ({expected_changed})",
                frame.pixels_changed
            )));
        }
    }

    // 2. Verify EVERY watched region's persisted metrics (including observation-only regions)
    // against raw non-reused pixel evaluation under the region's declared tolerance & ratio.
    for (region, expected_m) in manifest.regions.iter().zip(&computed.region_metrics) {
        let actual_m = &region.metrics;
        if actual_m.changed_frames != expected_m.changed_frames
            || actual_m.first_change_frame != expected_m.first_change_frame
            || actual_m.last_change_frame != expected_m.last_change_frame
            || actual_m.max_stall_frames != expected_m.max_stall_frames
            || actual_m.max_stall_ms != expected_m.max_stall_ms
            || actual_m.real_tail_unchanged_samples != expected_m.real_tail_unchanged_samples
            || actual_m.real_tail_unchanged_ms != expected_m.real_tail_unchanged_ms
        {
            return Err(ReelError::InvalidTake(format!(
                "watched region '{}' persisted metrics (changed={:?}, first={:?}, last={:?}, stall={}ms/{}f, tail={}ms/{}s) conflict with raw pixel evaluation (changed={:?}, first={:?}, last={:?}, stall={}ms/{}f, tail={}ms/{}s)",
                region.name,
                actual_m.changed_frames,
                actual_m.first_change_frame,
                actual_m.last_change_frame,
                actual_m.max_stall_ms,
                actual_m.max_stall_frames,
                actual_m.real_tail_unchanged_ms,
                actual_m.real_tail_unchanged_samples,
                expected_m.changed_frames,
                expected_m.first_change_frame,
                expected_m.last_change_frame,
                expected_m.max_stall_ms,
                expected_m.max_stall_frames,
                expected_m.real_tail_unchanged_ms,
                expected_m.real_tail_unchanged_samples,
            )));
        }
    }

    // 3. Verify overall review status.
    if manifest.review.status != computed.review.status {
        return Err(ReelError::InvalidTake(format!(
            "review.status '{}' conflicts with evaluated status '{}'",
            manifest.review.status, computed.review.status
        )));
    }

    // 4. Verify review.checks 1-to-1 (region, kind, passed, structured expected & observed).
    if manifest.review.checks.len() != computed.review.checks.len() {
        return Err(ReelError::InvalidTake(format!(
            "take manifest has {} review checks, expected {} from declared region expectations",
            manifest.review.checks.len(),
            computed.review.checks.len()
        )));
    }
    for (idx, (actual, expected)) in manifest
        .review
        .checks
        .iter()
        .zip(&computed.review.checks)
        .enumerate()
    {
        if actual.region != expected.region || actual.kind != expected.kind {
            return Err(ReelError::InvalidTake(format!(
                "review check #{idx} is ('{}', '{}'), expected ('{}', '{}')",
                actual.region, actual.kind, expected.region, expected.kind
            )));
        }
        if actual.passed != expected.passed {
            return Err(ReelError::InvalidTake(format!(
                "review check '{}' on '{}' recorded passed={}, conflicting with raw pixel evaluation (expected passed={})",
                actual.kind, actual.region, actual.passed, expected.passed
            )));
        }
        if !json_structured_eq(&actual.expected, &expected.expected) {
            return Err(ReelError::InvalidTake(format!(
                "review check '{}' on '{}' recorded expected={} conflicting with declared expectations {}",
                actual.kind, actual.region, actual.expected, expected.expected
            )));
        }
        if !json_observed_eq(&actual.observed, &expected.observed) {
            return Err(ReelError::InvalidTake(format!(
                "review check '{}' on '{}' recorded observed={} conflicting with raw pixel evidence {}",
                actual.kind, actual.region, actual.observed, expected.observed
            )));
        }
    }

    // 5. Verify review.findings 1-to-1 (region, kind, location, sample_id, structured observed/expected).
    if manifest.review.findings.len() != computed.review.findings.len() {
        return Err(ReelError::InvalidTake(format!(
            "take manifest has {} review findings, expected {} from evaluated checks",
            manifest.review.findings.len(),
            computed.review.findings.len()
        )));
    }
    for (idx, (actual, expected)) in manifest
        .review
        .findings
        .iter()
        .zip(&computed.review.findings)
        .enumerate()
    {
        if actual.region != expected.region || actual.kind != expected.kind {
            return Err(ReelError::InvalidTake(format!(
                "review finding #{idx} is ('{}', '{}'), expected ('{}', '{}')",
                actual.region, actual.kind, expected.region, expected.kind
            )));
        }
        if manifest.format_version >= 2 {
            if actual.frame_index != expected.frame_index {
                return Err(ReelError::InvalidTake(format!(
                    "review finding '{}' on '{}' recorded frame_index {:?}, expected {:?}",
                    actual.kind, actual.region, actual.frame_index, expected.frame_index
                )));
            }
            if actual.sample_id != expected.sample_id {
                return Err(ReelError::InvalidTake(format!(
                    "review finding '{}' on '{}' recorded sample_id {:?}, expected {:?}",
                    actual.kind, actual.region, actual.sample_id, expected.sample_id
                )));
            }
        } else {
            let legacy_frame_ok = actual.frame_index == expected.frame_index
                || (actual.kind == "static_region"
                    && actual.frame_index
                        == manifest
                            .actions
                            .first()
                            .and_then(|a| a.frame_index)
                            .or(Some(0)))
                || (actual.kind == "insufficient_changes" && actual.frame_index.is_none())
                || ((actual.kind == "insufficient_tail_samples"
                    || actual.kind == "unsettled_tail")
                    && actual.frame_index == manifest.frames.last().map(|f| f.index));
            if !legacy_frame_ok {
                return Err(ReelError::InvalidTake(format!(
                    "review finding '{}' on '{}' recorded frame_index {:?}, expected {:?}",
                    actual.kind, actual.region, actual.frame_index, expected.frame_index
                )));
            }
            if let Some(sid) = actual.sample_id {
                let allowed_sid = actual
                    .frame_index
                    .and_then(|fi| manifest.frames.get(fi).map(|f| f.sample_id))
                    .or(expected.sample_id);
                if Some(sid) != allowed_sid {
                    return Err(ReelError::InvalidTake(format!(
                        "review finding '{}' on '{}' recorded sample_id Some({sid}), expected {:?}",
                        actual.kind, actual.region, allowed_sid
                    )));
                }
            }
        }
        if !json_structured_eq(&actual.expected, &expected.expected) {
            return Err(ReelError::InvalidTake(format!(
                "review finding '{}' on '{}' recorded expected={} conflicting with {}",
                actual.kind, actual.region, actual.expected, expected.expected
            )));
        }
        if !json_observed_eq(&actual.observed, &expected.observed) {
            return Err(ReelError::InvalidTake(format!(
                "review finding '{}' on '{}' recorded observed={} conflicting with {}",
                actual.kind, actual.region, actual.observed, expected.observed
            )));
        }
    }

    // 6. Verify review.key_frames completeness and correspondence.
    if manifest.format_version >= 2 {
        let cards = &manifest.review.key_frames;
        let expected_cards = &computed.review.key_frames;
        if cards.len() != expected_cards.len() {
            return Err(ReelError::InvalidTake(format!(
                "review.key_frames contains {} cards, expected {}",
                cards.len(),
                expected_cards.len()
            )));
        }
        for (idx, (card, expected)) in cards.iter().zip(expected_cards).enumerate() {
            if card.frame_index != expected.frame_index
                || card.sample_id != expected.sample_id
                || card.region != expected.region
            {
                return Err(ReelError::InvalidTake(format!(
                    "review.key_frames[{idx}] (frame {:?}, sample #{}, region {:?}) conflicts with expected frame {:?}, sample #{}, region {:?}",
                    card.frame_index,
                    card.sample_id,
                    card.region,
                    expected.frame_index,
                    expected.sample_id,
                    expected.region
                )));
            }
        }
    } else if !manifest.frames.is_empty() {
        let present_frames: HashSet<usize> = manifest
            .review
            .key_frames
            .iter()
            .filter_map(|k| k.frame_index)
            .collect();
        let last_idx = manifest.frames.len() - 1;
        let mut required_frames: Vec<usize> = vec![0, last_idx];
        // v1 sheets were capped. Both writers merged highlights in finding order,
        // but only the second writer highlighted the adjacent frames as well.
        let mut highlights = HashMap::new();
        let radius = usize::from(!is_legacy_v1);
        for f in &manifest.review.findings {
            if let Some(fi) = f.frame_index {
                required_frames.push(fi);
                for index in fi.saturating_sub(radius)..=(fi + radius).min(last_idx) {
                    highlights.entry(index).or_insert(f.region.as_str());
                }
            }
        }
        for a in &manifest.actions {
            if let Some(fi) = a.frame_index {
                required_frames.push(fi);
            }
        }
        for m in &manifest.markers {
            if let Some(fi) = m.frame_index {
                required_frames.push(fi);
            }
        }
        for r in &manifest.regions {
            for fi in [r.metrics.first_change_frame, r.metrics.last_change_frame]
                .into_iter()
                .flatten()
            {
                required_frames.push(fi);
                highlights.entry(fi).or_insert(r.name.as_str());
            }
        }
        for card in &manifest.review.key_frames {
            let expected = card.frame_index.and_then(|fi| highlights.get(&fi).copied());
            if card.region.as_deref() != expected {
                return Err(ReelError::InvalidTake(format!(
                    "v1 review key frame {:?} references region {:?}, expected {:?}",
                    card.frame_index, card.region, expected
                )));
            }
        }
        for req_fi in required_frames {
            if !present_frames.contains(&req_fi) {
                return Err(ReelError::InvalidTake(format!(
                    "review.key_frames is missing required frame #{req_fi}"
                )));
            }
        }
    }

    Ok(())
}

fn json_structured_eq(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        // A JSON rewrite may spell 1.0 as 1. Keep integer IDs exact.
        (Value::Number(x), Value::Number(y)) => {
            x == y || ((x.is_f64() || y.is_f64()) && x.as_f64() == y.as_f64())
        }
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| json_structured_eq(x, y))
        }
        (Value::Object(xs), Value::Object(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .all(|(k, v)| ys.get(k).is_some_and(|yv| json_structured_eq(v, yv)))
        }
        _ => false,
    }
}

fn json_observed_eq(actual: &serde_json::Value, expected: &serde_json::Value) -> bool {
    let (Some(ao), Some(eo)) = (actual.as_object(), expected.as_object()) else {
        return json_structured_eq(actual, expected);
    };
    if ao.len() != eo.len() {
        return false;
    }
    for (k, ev) in eo {
        let Some(av) = ao.get(k) else {
            return false;
        };
        let ok = match k.as_str() {
            // The recomputed value is already rounded to the wire precision.
            // A second tolerance here would accept a different observation.
            "mean_rgb_delta" | "changed_pixel_ratio" => {
                let max = if k == "mean_rgb_delta" { 255.0 } else { 1.0 };
                av.as_f64()
                    .is_some_and(|v| (0.0..=max).contains(&v) && Some(v) == ev.as_f64())
            }
            // Error text is explanatory prose; verify non-empty error string presence only.
            "error" => av.as_str().is_some_and(|s| !s.trim().is_empty()),
            _ => json_structured_eq(av, ev),
        };
        if !ok {
            return false;
        }
    }
    true
}

fn validate_relative_path(rel: &str) -> Result<(), ReelError> {
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(ReelError::InvalidTake(format!(
            "sample rel_path '{rel}' must be relative, not absolute"
        )));
    }
    for comp in path.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(ReelError::InvalidTake(format!(
                "sample rel_path '{rel}' contains disallowed path traversal"
            )));
        }
    }
    Ok(())
}

/// Evaluates raw PNG pixels on demand (O(1) RAM: at most 2 decoded PNGs resident at any time),
/// populates sample SHA-256 hashes, pixel-change flags, per-region non-reused motion metrics,
/// declarative checks, findings, and review key frames.
pub fn evaluate_take(take_dir: &Path, manifest: &mut TakeManifest) -> Result<(), ReelError> {
    let expected_w = manifest.environment.frame_px.width;
    let expected_h = manifest.environment.frame_px.height;

    // Pass 1: Hash and compare consecutive raw samples in capture order (at most 2 images in RAM).
    let mut prev_sample_img: Option<RgbaImage> = None;
    for sample in &mut manifest.samples {
        validate_relative_path(&sample.rel_path)?;
        let path = take_dir.join(&sample.rel_path);
        let bytes = std::fs::read(&path).map_err(|err| {
            ReelError::InvalidTake(format!(
                "failed to read sample #{} ('{}'): {err}",
                sample.id, sample.rel_path
            ))
        })?;
        sample.sha256 = sha256_hex(&bytes);

        let img = image::load_from_memory(&bytes)
            .map_err(|err| {
                ReelError::InvalidTake(format!(
                    "failed to decode PNG for sample #{} ('{}'): {err}",
                    sample.id, sample.rel_path
                ))
            })?
            .to_rgba8();
        if img.width() != expected_w || img.height() != expected_h {
            return Err(ReelError::InvalidTake(format!(
                "sample #{} ('{}') decoded as {}x{}, expected {}x{}",
                sample.id,
                sample.rel_path,
                img.width(),
                img.height(),
                expected_w,
                expected_h
            )));
        }

        sample.same_pixels_as_prev_sample = match &prev_sample_img {
            Some(prev) => prev.as_raw() == img.as_raw(),
            None => false,
        };
        prev_sample_img = Some(img);
    }
    drop(prev_sample_img);

    let effective_marker_samples: Vec<Option<usize>> =
        manifest.markers.iter().map(|m| m.sample_id).collect();
    let computed = compute_review_evidence(
        take_dir,
        manifest,
        &effective_marker_samples,
        manifest.format_version < 3,
    )?;
    computed.apply_to(manifest);
    Ok(())
}

impl ComputedReviewEvidence {
    fn apply_to(self, manifest: &mut TakeManifest) {
        for (frame, changed) in manifest.frames.iter_mut().zip(self.frame_pixels_changed) {
            frame.pixels_changed = changed;
        }
        for (region, metrics) in manifest.regions.iter_mut().zip(self.region_metrics) {
            region.metrics = metrics;
        }
        manifest.review = self.review;
    }
}

/// Pure single-source-of-truth evaluator shared between `evaluate_take` and
/// `validate_take_integrity`. Streams raw PNGs in O(1) RAM without mutating `manifest` or disk.
fn compute_review_evidence(
    take_dir: &Path,
    manifest: &TakeManifest,
    effective_marker_samples: &[Option<usize>],
    legacy: bool,
) -> Result<ComputedReviewEvidence, ReelError> {
    let expected_w = manifest.environment.frame_px.width;
    let expected_h = manifest.environment.frame_px.height;

    // Pass 2: follow the raw sample stream for settling and the output grid for frame metrics.
    struct RegionTracker {
        start_frame: usize,
        start_ms: u64,
        pixel_bounds: PixelRect,
        pixel_tolerance: u8,
        region_change_ratio: f64,
        /// `(frame_index, app_ms)` for every non-reused frame observed at or after `start_frame`.
        non_reused_frames: Vec<(usize, u64)>,
        changed_frames: Vec<usize>,
        observed_sample: bool,
        last_change_sample: Option<usize>,
        tail_samples: usize,
        tail_ms: u64,
    }

    let fps = manifest.shot.fps;
    let mut trackers: Vec<RegionTracker> = manifest
        .regions
        .iter()
        .map(|r| {
            let tol = r
                .expectations
                .as_ref()
                .and_then(|e| e.pixel_tolerance)
                .unwrap_or(DEFAULT_PIXEL_TOLERANCE);
            let ratio = r
                .expectations
                .as_ref()
                .and_then(|e| e.region_change_ratio)
                .unwrap_or(DEFAULT_REGION_CHANGE_RATIO);
            RegionTracker {
                start_frame: first_frame_at_or_after(r.reel_ms, fps),
                start_ms: r.reel_ms,
                pixel_bounds: r.pixel_bounds,
                pixel_tolerance: tol,
                region_change_ratio: ratio,
                non_reused_frames: Vec::new(),
                changed_frames: Vec::new(),
                observed_sample: false,
                last_change_sample: None,
                tail_samples: 0,
                tail_ms: 0,
            }
        })
        .collect();

    // A hold contributes exactly one real sample, no matter how many frames it occupies.
    let mut sample_frame = vec![None; manifest.samples.len()];
    for (index, frame) in manifest.frames.iter().enumerate() {
        let slot = sample_frame.get_mut(frame.sample_id).ok_or_else(|| {
            ReelError::InvalidTake(format!(
                "frame #{} references out-of-range sample {}",
                frame.index, frame.sample_id
            ))
        })?;
        if !frame.reused_sample {
            *slot = Some(index);
        }
    }
    let mut frame_pixels_changed = vec![false; manifest.frames.len()];
    let mut prev_frame: Option<RgbaImage> = None;
    let mut inter_frame: Option<RgbaImage> = None;
    for (sid, sample) in manifest.samples.iter().enumerate() {
        let fi = sample_frame[sid];
        if fi.is_none() && (legacy || trackers.is_empty()) {
            continue;
        }
        let img = load_rgba_checked(
            &take_dir.join(&sample.rel_path),
            expected_w,
            expected_h,
            &sample.rel_path,
        )?;
        if let Some(index) = fi {
            frame_pixels_changed[index] = prev_frame.as_ref().is_some_and(|prev| prev != &img);
        }
        for tracker in &mut trackers {
            let before_watch = if legacy {
                fi.is_some_and(|index| index < tracker.start_frame)
            } else {
                sample.reel_ms < tracker.start_ms
            };
            if before_watch {
                continue;
            }
            let changed_since = |prev: &RgbaImage| {
                let stats =
                    region_diff_stats(prev, &img, tracker.pixel_bounds, tracker.pixel_tolerance);
                stats.changed_pixels > 0 && stats.changed_pixel_ratio >= tracker.region_change_ratio
            };
            // Inter-frame evidence can break a stable tail without adding a video frame.
            let sample_changed = tracker.observed_sample
                && inter_frame
                    .as_ref()
                    .or(prev_frame.as_ref())
                    .is_some_and(changed_since);
            tracker.observed_sample = true;
            if sample_changed {
                tracker.last_change_sample = Some(sid);
                tracker.tail_samples = 0;
                tracker.tail_ms = 0;
            } else if let Some(last) = tracker.last_change_sample {
                tracker.tail_samples += 1;
                tracker.tail_ms = sample.app_ms.saturating_sub(manifest.samples[last].app_ms);
            }
            if let Some(index) = fi {
                let frame_changed = if inter_frame.is_some() {
                    prev_frame.as_ref().is_some_and(changed_since)
                } else {
                    sample_changed
                };
                if !tracker.non_reused_frames.is_empty() && frame_changed {
                    tracker.changed_frames.push(index);
                }
                tracker.non_reused_frames.push((index, sample.app_ms));
            }
        }
        if fi.is_some() {
            prev_frame = Some(img);
            inter_frame = None;
        } else {
            inter_frame = Some(img);
        }
    }
    drop(prev_frame);
    drop(inter_frame);

    // Keep the exact last change sample, even when it lies between output frames.
    let mut region_tail_start = Vec::with_capacity(trackers.len());
    let mut region_metrics: Vec<RegionMetrics> = Vec::with_capacity(trackers.len());
    let mut region_stall_frames: Vec<Option<usize>> = Vec::with_capacity(trackers.len());
    let mut region_first_observed: Vec<Option<usize>> = Vec::with_capacity(trackers.len());
    let mut region_last_observed: Vec<Option<usize>> = Vec::with_capacity(trackers.len());
    for tracker in trackers {
        let first_obs = tracker.non_reused_frames.first().map(|&(fi, _)| fi);
        let last_obs = tracker.non_reused_frames.last().map(|&(fi, _)| fi);
        let (mut metrics, worst_stall_frame) =
            compute_region_metrics(&tracker.non_reused_frames, tracker.changed_frames);
        metrics.real_tail_unchanged_samples = tracker.tail_samples;
        metrics.real_tail_unchanged_ms = tracker.tail_ms;
        region_tail_start.push(tracker.last_change_sample);
        region_metrics.push(metrics);
        region_stall_frames.push(worst_stall_frame);
        region_first_observed.push(first_obs);
        region_last_observed.push(last_obs);
    }

    // Pass 3: Evaluate declarative expectations and distinctness checkpoints.
    let mut any_expectations = false;
    let mut checks: Vec<ReviewCheck> = Vec::new();
    let mut findings: Vec<ReviewFinding> = Vec::new();

    for (region_idx, region) in manifest.regions.iter().enumerate() {
        let Some(exp) = &region.expectations else {
            continue;
        };
        if !exp.has_requirements() {
            continue;
        }
        any_expectations = true;
        let metrics = &region_metrics[region_idx];
        let tol = exp.pixel_tolerance.unwrap_or(DEFAULT_PIXEL_TOLERANCE);

        // mustChange
        if exp.must_change == Some(true) {
            let observed_count = metrics.changed_frames.len();
            let passed = observed_count >= 1;
            checks.push(ReviewCheck {
                region: region.name.clone(),
                kind: "must_change".to_string(),
                passed,
                summary: if passed {
                    format!("region changed on {observed_count} non-reused frame(s)")
                } else {
                    "region remained completely static across all non-reused frames".to_string()
                },
                observed: json!({ "changed_frames": observed_count }),
                expected: json!({ "min_changed_frames": 1 }),
            });
            if !passed {
                // Locate static_region at this region's own first observed non-reused frame
                // (never an unrelated global click or frame #0 outside the watch window).
                let frame_idx = region_first_observed[region_idx];
                findings.push(ReviewFinding {
                    region: region.name.clone(),
                    kind: "static_region".to_string(),
                    message: format!(
                        "watched region '{}' ({}) never changed across non-reused frames",
                        region.name, region.selector
                    ),
                    frame_index: frame_idx,
                    sample_id: frame_idx
                        .and_then(|fi| manifest.frames.get(fi).map(|f| f.sample_id)),
                    observed: json!({ "changed_frames": 0 }),
                    expected: json!({ "must_change": true }),
                });
            }
        }

        // minChanges
        if let Some(min_changes) = exp.min_changes {
            let observed_count = metrics.changed_frames.len();
            let passed = observed_count >= min_changes;
            checks.push(ReviewCheck {
                region: region.name.clone(),
                kind: "min_changes".to_string(),
                passed,
                summary: format!(
                    "observed {observed_count} changed non-reused frame(s), required >= {min_changes}"
                ),
                observed: json!({
                    "changed_frames": observed_count,
                    "indices": metrics.changed_frames,
                }),
                expected: json!({ "min_changes": min_changes }),
            });
            if !passed {
                let frame_idx = metrics
                    .last_change_frame
                    .or(metrics.first_change_frame)
                    .or(region_first_observed[region_idx]);
                findings.push(ReviewFinding {
                    region: region.name.clone(),
                    kind: "insufficient_changes".to_string(),
                    message: format!(
                        "watched region '{}' changed only {observed_count} time(s), expected at least {min_changes}",
                        region.name
                    ),
                    frame_index: frame_idx,
                    sample_id: frame_idx.and_then(|fi| manifest.frames.get(fi).map(|f| f.sample_id)),
                    observed: json!({ "changed_frames": observed_count }),
                    expected: json!({ "min_changes": min_changes }),
                });
            }
        }

        // maxStallMs
        if let Some(limit_ms) = exp.max_stall_ms {
            // An empty watch window has no measured stall, not a measured stall of 0 ms.
            let has_frames = region_first_observed[region_idx].is_some();
            let passed = has_frames && metrics.max_stall_ms <= limit_ms;
            let summary = if has_frames {
                format!(
                    "longest mid-motion stall was {} ms ({} frame(s)), limit <= {} ms",
                    metrics.max_stall_ms, metrics.max_stall_frames, limit_ms
                )
            } else {
                format!(
                    "cannot evaluate maxStallMs for '{}': no non-reused frames at or after {} ms",
                    region.name, region.reel_ms
                )
            };
            let observed = if has_frames {
                json!({
                    "max_stall_ms": metrics.max_stall_ms,
                    "max_stall_frames": metrics.max_stall_frames,
                })
            } else {
                json!({ "non_reused_frames": 0 })
            };
            let expected = json!({ "max_stall_ms": limit_ms });
            if !passed {
                let frame_idx = region_stall_frames[region_idx].or(metrics.first_change_frame);
                let (kind, message) = if has_frames {
                    let reason = format!(
                        "watched region '{}' stalled for {} ms ({} non-reused frames) between frames {:?} and {:?}, exceeding {} ms",
                        region.name,
                        metrics.max_stall_ms,
                        metrics.max_stall_frames,
                        metrics.first_change_frame,
                        metrics.last_change_frame,
                        limit_ms
                    );
                    ("motion_stall", reason)
                } else {
                    ("missing_evidence", summary.clone())
                };
                findings.push(ReviewFinding {
                    region: region.name.clone(),
                    kind: kind.to_string(),
                    message,
                    frame_index: frame_idx,
                    sample_id: frame_idx
                        .and_then(|fi| manifest.frames.get(fi).map(|f| f.sample_id)),
                    observed: observed.clone(),
                    expected: expected.clone(),
                });
            }
            checks.push(ReviewCheck {
                region: region.name.clone(),
                kind: "max_stall_ms".to_string(),
                passed,
                summary,
                observed,
                expected,
            });
        }

        // settleTailMs: measure app time from the last actual change, not reel dwell time.
        if let Some(required_ms) = exp.settle_tail_ms {
            let last_sid = region_tail_start[region_idx];
            let last_fi = last_sid.and_then(|sid| sample_frame[sid]);
            let has_real_samples = metrics.real_tail_unchanged_samples >= 1;
            let passed = has_real_samples && metrics.real_tail_unchanged_ms >= required_ms;
            let mut observed = json!({
                "real_tail_unchanged_ms": metrics.real_tail_unchanged_ms,
                "real_tail_unchanged_samples": metrics.real_tail_unchanged_samples,
                "last_change_frame": last_fi,
            });
            if !legacy {
                observed["last_change_sample_id"] = json!(last_sid);
            }
            checks.push(ReviewCheck {
                region: region.name.clone(),
                kind: "settle_tail_ms".to_string(),
                passed,
                summary: format!(
                    "real non-reused tail after last change: {} ms ({} sample(s)), required >= {} ms",
                    metrics.real_tail_unchanged_ms,
                    metrics.real_tail_unchanged_samples,
                    required_ms
                ),
                observed,
                expected: json!({ "settle_tail_ms": required_ms }),
            });
            if !passed {
                let kind = if !has_real_samples {
                    "insufficient_tail_samples"
                } else {
                    "unsettled_tail"
                };
                let location = match last_sid {
                    Some(sid) => format!("after sample #{sid}"),
                    None => "after a change".to_string(),
                };
                let message = if !has_real_samples {
                    format!(
                        "watched region '{}' has 0 real non-reused unchanged tail samples {location} (required >= {} ms; reused hold frames do not prove settling)",
                        region.name, required_ms
                    )
                } else {
                    format!(
                        "watched region '{}' only remained unchanged for {} ms ({} real samples) {location}, required >= {} ms",
                        region.name,
                        metrics.real_tail_unchanged_ms,
                        metrics.real_tail_unchanged_samples,
                        required_ms
                    )
                };
                let sid = last_sid.or_else(|| {
                    region_last_observed[region_idx].map(|fi| manifest.frames[fi].sample_id)
                });
                findings.push(ReviewFinding {
                    region: region.name.clone(),
                    kind: kind.to_string(),
                    message,
                    frame_index: sid.and_then(|sid| sample_frame[sid]),
                    sample_id: sid,
                    observed: json!({
                        "real_tail_unchanged_ms": metrics.real_tail_unchanged_ms,
                        "real_tail_unchanged_samples": metrics.real_tail_unchanged_samples,
                    }),
                    expected: json!({ "settle_tail_ms": required_ms }),
                });
            }
        }

        // checkpoints
        for cp in &exp.checkpoints {
            let min_mean = cp.min_mean_delta.unwrap_or(DEFAULT_MIN_MEAN_DELTA);
            let min_ratio = cp.min_changed_ratio.unwrap_or(DEFAULT_MIN_CHANGED_RATIO);

            let at_resolved =
                resolve_checkpoint_at_with_samples(manifest, &cp.at, effective_marker_samples);
            let (at_sample_id, at_frame_idx) = match at_resolved {
                Ok(v) => v,
                Err((err_kind, reason)) => {
                    checks.push(ReviewCheck {
                        region: region.name.clone(),
                        kind: format!("checkpoint:{}", cp.at),
                        passed: false,
                        summary: reason.clone(),
                        observed: json!({ "at": cp.at, "error": reason }),
                        expected: json!({
                            "distinct_from": cp.distinct_from,
                            "min_mean_delta": min_mean,
                            "min_changed_ratio": min_ratio,
                        }),
                    });
                    findings.push(ReviewFinding {
                        region: region.name.clone(),
                        kind: err_kind,
                        message: reason,
                        frame_index: None,
                        sample_id: None,
                        observed: json!({ "at": cp.at }),
                        expected: json!({ "marker_present": true }),
                    });
                    continue;
                }
            };

            let at_rel = manifest.samples[at_sample_id].rel_path.clone();
            let at_img =
                load_rgba_checked(&take_dir.join(&at_rel), expected_w, expected_h, &at_rel)?;

            for target in &cp.distinct_from {
                let target_resolved = resolve_checkpoint_target_with_samples(
                    manifest,
                    target,
                    effective_marker_samples,
                );
                let target_sample_id = match target_resolved {
                    Ok(sid) => sid,
                    Err((err_kind, reason)) => {
                        checks.push(ReviewCheck {
                            region: region.name.clone(),
                            kind: format!("checkpoint:{}!={}", cp.at, target),
                            passed: false,
                            summary: reason.clone(),
                            observed: json!({
                                "at": cp.at,
                                "at_sample_id": at_sample_id,
                                "target": target,
                                "error": reason,
                            }),
                            expected: json!({
                                "min_mean_delta": min_mean,
                                "min_changed_ratio": min_ratio,
                            }),
                        });
                        findings.push(ReviewFinding {
                            region: region.name.clone(),
                            kind: err_kind,
                            message: reason,
                            frame_index: at_frame_idx,
                            sample_id: Some(at_sample_id),
                            observed: json!({ "target": target }),
                            expected: json!({ "sample_available": true }),
                        });
                        continue;
                    }
                };

                let target_rel = manifest.samples[target_sample_id].rel_path.clone();
                let target_img = load_rgba_checked(
                    &take_dir.join(&target_rel),
                    expected_w,
                    expected_h,
                    &target_rel,
                )?;

                let stats = measure_region(&at_img, &target_img, region.pixel_bounds, tol, legacy);
                let passed =
                    stats.mean_rgb_delta >= min_mean && stats.changed_pixel_ratio >= min_ratio;
                let recorded_mean = (stats.mean_rgb_delta * 1000.0).round() / 1000.0;
                let recorded_ratio = (stats.changed_pixel_ratio * 10000.0).round() / 10000.0;

                let summary = format!(
                    "{} (sample #{}) vs {} (sample #{}): mean_rgb_delta={:.2} (min {:.2}), changed_ratio={:.4} (min {:.4})",
                    cp.at,
                    at_sample_id,
                    target,
                    target_sample_id,
                    stats.mean_rgb_delta,
                    min_mean,
                    stats.changed_pixel_ratio,
                    min_ratio
                );

                checks.push(ReviewCheck {
                    region: region.name.clone(),
                    kind: format!("checkpoint:{}!={}", cp.at, target),
                    passed,
                    summary: summary.clone(),
                    observed: json!({
                        "at": cp.at,
                        "at_frame_index": at_frame_idx,
                        "at_sample_id": at_sample_id,
                        "at_rel_path": at_rel,
                        "target": target,
                        "target_sample_id": target_sample_id,
                        "target_rel_path": target_rel,
                        "mean_rgb_delta": recorded_mean,
                        "changed_pixel_ratio": recorded_ratio,
                    }),
                    expected: json!({
                        "min_mean_delta": min_mean,
                        "min_changed_ratio": min_ratio,
                        "pixel_tolerance": tol,
                    }),
                });

                if !passed {
                    findings.push(ReviewFinding {
                        region: region.name.clone(),
                        kind: "checkpoint_not_distinct".to_string(),
                        message: format!(
                            "region '{}' at '{}' is not sufficiently distinct from '{}': {}",
                            region.name, cp.at, target, summary
                        ),
                        frame_index: at_frame_idx,
                        sample_id: Some(at_sample_id),
                        observed: json!({
                            "mean_rgb_delta": recorded_mean,
                            "changed_pixel_ratio": recorded_ratio,
                            "at_sample_id": at_sample_id,
                            "target_sample_id": target_sample_id,
                        }),
                        expected: json!({
                            "min_mean_delta": min_mean,
                            "min_changed_ratio": min_ratio,
                        }),
                    });
                }
            }
        }
    }

    let status = if !any_expectations {
        ReviewStatus::NotChecked
    } else if !checks.is_empty() && findings.is_empty() && checks.iter().all(|c| c.passed) {
        ReviewStatus::Passed
    } else {
        ReviewStatus::NeedsReview
    };

    let key_frames = select_key_frames(
        manifest,
        &region_metrics,
        effective_marker_samples,
        &checks,
        &findings,
        legacy,
    );

    Ok(ComputedReviewEvidence {
        frame_pixels_changed,
        region_metrics,
        review: TakeReview {
            status,
            checks,
            findings,
            key_frames,
        },
    })
}

/// Statistics computed over a watched region between two raw RGBA frames.
#[derive(Debug, Clone, Copy)]
pub struct RegionDiffStats {
    pub mean_rgb_delta: f64,
    pub changed_pixel_ratio: f64,
    pub changed_pixels: usize,
    pub total_pixels: usize,
}

/// Computes `mean_rgb_delta` (`(|dr|+|dg|+|db|)/3.0`, 0..=255) and `changed_pixel_ratio`
/// (fraction of pixels where `max(|dr|, |dg|, |db|, |da|) >= max(1, pixel_tolerance)`) over `rect`.
/// When `pixel_tolerance == 0`, identical pixels (`max_delta == 0`) remain unchanged while any
/// non-zero difference (`max_delta >= 1`) counts as changed.
pub fn region_diff_stats(
    a: &RgbaImage,
    b: &RgbaImage,
    rect: PixelRect,
    pixel_tolerance: u8,
) -> RegionDiffStats {
    measure_region(a, b, rect, pixel_tolerance, false)
}

fn measure_region(
    a: &RgbaImage,
    b: &RgbaImage,
    rect: PixelRect,
    pixel_tolerance: u8,
    legacy: bool,
) -> RegionDiffStats {
    let mut rgb_sum = 0u64;
    let mut legacy_sum = 0.0;
    let mut changed_pixels: usize = 0;
    let total_pixels = (rect.width as usize) * (rect.height as usize);
    if total_pixels == 0 {
        return RegionDiffStats {
            mean_rgb_delta: 0.0,
            changed_pixel_ratio: 0.0,
            changed_pixels: 0,
            total_pixels: 0,
        };
    }

    let threshold = pixel_tolerance.max(1);
    let x_end = rect.x + rect.width;
    let y_end = rect.y + rect.height;
    for y in rect.y..y_end {
        for x in rect.x..x_end {
            let pa = a.get_pixel(x, y);
            let pb = b.get_pixel(x, y);
            let dr = pa[0].abs_diff(pb[0]);
            let dg = pa[1].abs_diff(pb[1]);
            let db = pa[2].abs_diff(pb[2]);
            let da = pa[3].abs_diff(pb[3]);
            let delta = u16::from(dr) + u16::from(dg) + u16::from(db);
            if legacy {
                // Reproduce the original rounding only when validating a v1/v2 verdict.
                legacy_sum += f64::from(delta) / 3.0;
            } else {
                rgb_sum += u64::from(delta);
            }
            let max_delta = dr.max(dg).max(db).max(da);
            if max_delta >= threshold {
                changed_pixels += 1;
            }
        }
    }

    RegionDiffStats {
        mean_rgb_delta: if legacy {
            legacy_sum / (total_pixels as f64)
        } else {
            rgb_sum as f64 / (3.0 * total_pixels as f64)
        },
        changed_pixel_ratio: (changed_pixels as f64) / (total_pixels as f64),
        changed_pixels,
        total_pixels,
    }
}

fn compute_region_metrics(
    non_reused_frames: &[(usize, u64)],
    changed_frames: Vec<usize>,
) -> (RegionMetrics, Option<usize>) {
    let first_change_frame = changed_frames.first().copied();
    let last_change_frame = changed_frames.last().copied();
    let changed_set: HashSet<usize> = changed_frames.iter().copied().collect();

    let mut max_stall_frames: usize = 0;
    let mut max_stall_ms: u64 = 0;
    let mut worst_stall_frame: Option<usize> = None;

    if let (Some(first_f), Some(last_f)) = (first_change_frame, last_change_frame)
        && first_f != last_f
    {
        let start_pos = non_reused_frames.iter().position(|(f, _)| *f == first_f);
        let end_pos = non_reused_frames.iter().position(|(f, _)| *f == last_f);
        if let (Some(sp), Some(ep)) = (start_pos, end_pos)
            && ep > sp
        {
            let mut cur_stall_frames: usize = 0;
            let mut last_change_app_ms = non_reused_frames[sp].1;
            let mut cur_stall_start_frame: Option<usize> = None;

            for &(frame_idx, app_ms) in &non_reused_frames[sp + 1..=ep] {
                if changed_set.contains(&frame_idx) {
                    cur_stall_frames = 0;
                    cur_stall_start_frame = None;
                    last_change_app_ms = app_ms;
                } else {
                    cur_stall_frames += 1;
                    if cur_stall_start_frame.is_none() {
                        cur_stall_start_frame = Some(frame_idx);
                    }
                    let stall_ms = app_ms.saturating_sub(last_change_app_ms);
                    if cur_stall_frames > max_stall_frames || stall_ms > max_stall_ms {
                        max_stall_frames = max_stall_frames.max(cur_stall_frames);
                        if stall_ms >= max_stall_ms {
                            max_stall_ms = stall_ms;
                            worst_stall_frame = cur_stall_start_frame;
                        }
                    }
                }
            }
        }
    }

    (
        RegionMetrics {
            changed_frames,
            first_change_frame,
            last_change_frame,
            max_stall_frames,
            max_stall_ms,
            ..Default::default()
        },
        worst_stall_frame,
    )
}

fn resolve_marker_evidence_with_samples<'a>(
    manifest: &'a TakeManifest,
    marker_name: &str,
    context_label: &str,
    effective_marker_samples: &[Option<usize>],
) -> Result<(&'a MarkerRecord, usize), (String, String)> {
    let matches: Vec<(usize, &MarkerRecord)> = manifest
        .markers
        .iter()
        .enumerate()
        .filter(|(_, m)| m.name == marker_name)
        .collect();
    match matches.as_slice() {
        [] => Err((
            "missing_evidence".to_string(),
            format!("{context_label} found no recorded marker named '{marker_name}'"),
        )),
        [(idx, marker)] => {
            let sid = effective_marker_samples
                .get(*idx)
                .copied()
                .flatten()
                .ok_or_else(|| {
                    (
                        "missing_evidence".to_string(),
                        format!(
                            "{context_label} marker '{}' at reel_ms={} (app_ms={}) has no exact raw sample captured at that state",
                            marker.name, marker.reel_ms, marker.app_ms
                        ),
                    )
                })?;
            if sid >= manifest.samples.len() {
                return Err((
                    "missing_evidence".to_string(),
                    format!(
                        "{context_label} marker '{}' sample_id {sid} is out of bounds",
                        marker.name
                    ),
                ));
            }
            Ok((*marker, sid))
        }
        _ => Err((
            "ambiguous_evidence".to_string(),
            format!(
                "{context_label} matched {} markers named '{marker_name}'",
                matches.len()
            ),
        )),
    }
}

fn resolve_checkpoint_at_with_samples(
    manifest: &TakeManifest,
    at: &str,
    effective_marker_samples: &[Option<usize>],
) -> Result<(usize, Option<usize>), (String, String)> {
    if let Some(marker_name) = at.strip_prefix("mark:") {
        let (marker, sample_id) = resolve_marker_evidence_with_samples(
            manifest,
            marker_name,
            &format!("checkpoint '{at}'"),
            effective_marker_samples,
        )?;
        return Ok((sample_id, marker.frame_index));
    }
    if at == "frame:start" {
        let frame = manifest.frames.first().ok_or_else(|| {
            (
                "missing_evidence".to_string(),
                "checkpoint 'frame:start' has no frame 0".to_string(),
            )
        })?;
        return Ok((frame.sample_id, Some(frame.index)));
    }
    if at == "frame:end" {
        let frame = manifest.frames.last().ok_or_else(|| {
            (
                "missing_evidence".to_string(),
                "checkpoint 'frame:end' has no final frame".to_string(),
            )
        })?;
        return Ok((frame.sample_id, Some(frame.index)));
    }
    if at == "start" || at == "end" {
        if manifest.markers.iter().any(|m| m.name == at) {
            return Err((
                "ambiguous_evidence".to_string(),
                format!(
                    "checkpoint reference '{at}' is ambiguous because this shot also declared marker '{at}'; use 'mark:{at}' for the authored marker or 'frame:{at}' for the built-in {} output frame",
                    if at == "start" { "first" } else { "final" }
                ),
            ));
        }
        let frame = if at == "start" {
            manifest.frames.first()
        } else {
            manifest.frames.last()
        }
        .ok_or_else(|| {
            (
                "missing_evidence".to_string(),
                format!("checkpoint '{at}' has no output frame"),
            )
        })?;
        return Ok((frame.sample_id, Some(frame.index)));
    }
    let (marker, sample_id) = resolve_marker_evidence_with_samples(
        manifest,
        at,
        &format!("checkpoint '{at}'"),
        effective_marker_samples,
    )?;
    Ok((sample_id, marker.frame_index))
}

fn resolve_checkpoint_target_with_samples(
    manifest: &TakeManifest,
    target: &str,
    effective_marker_samples: &[Option<usize>],
) -> Result<usize, (String, String)> {
    if let Some(marker_name) = target.strip_prefix("mark:") {
        let (_marker, sample_id) = resolve_marker_evidence_with_samples(
            manifest,
            marker_name,
            &format!("checkpoint target '{target}'"),
            effective_marker_samples,
        )?;
        return Ok(sample_id);
    }
    if target == "frame:start" {
        return manifest.frames.first().map(|f| f.sample_id).ok_or_else(|| {
            (
                "missing_evidence".to_string(),
                "shot has no start frame".to_string(),
            )
        });
    }
    if target == "frame:end" {
        return manifest.frames.last().map(|f| f.sample_id).ok_or_else(|| {
            (
                "missing_evidence".to_string(),
                "shot has no end frame".to_string(),
            )
        });
    }
    if target == "start" || target == "end" {
        if manifest.markers.iter().any(|m| m.name == target) {
            return Err((
                "ambiguous_evidence".to_string(),
                format!(
                    "checkpoint target '{target}' is ambiguous because this shot also declared marker '{target}'; use 'mark:{target}' for the authored marker or 'frame:{target}' for the built-in {} output frame",
                    if target == "start" { "first" } else { "final" }
                ),
            ));
        }
        return if target == "start" {
            manifest.frames.first().map(|f| f.sample_id)
        } else {
            manifest.frames.last().map(|f| f.sample_id)
        }
        .ok_or_else(|| {
            (
                "missing_evidence".to_string(),
                format!("shot has no {target} frame"),
            )
        });
    }
    if let Some(selector) = target.strip_prefix("before:") {
        let matches: Vec<_> = manifest
            .actions
            .iter()
            .filter(|a| a.selector == selector)
            .collect();
        return match matches.as_slice() {
            [] => Err((
                "missing_evidence".to_string(),
                format!("checkpoint target '{target}' found no recorded action for '{selector}'"),
            )),
            [action] => action.pre_sample_id.ok_or_else(|| {
                (
                    "missing_evidence".to_string(),
                    format!(
                        "checkpoint target '{target}' has no sample captured before action '{selector}'"
                    ),
                )
            }),
            _ => Err((
                "ambiguous_evidence".to_string(),
                format!(
                    "checkpoint target '{target}' matched {} actions for '{selector}'",
                    matches.len()
                ),
            )),
        };
    }
    if let Some(selector) = target.strip_prefix("after:") {
        let matches: Vec<_> = manifest
            .actions
            .iter()
            .filter(|a| a.selector == selector)
            .collect();
        return match matches.as_slice() {
            [] => Err((
                "missing_evidence".to_string(),
                format!("checkpoint target '{target}' found no recorded action for '{selector}'"),
            )),
            [action] => action.post_sample_id.ok_or_else(|| {
                (
                    "missing_evidence".to_string(),
                    format!(
                        "checkpoint target '{target}' has no sample captured after action '{selector}'"
                    ),
                )
            }),
            _ => Err((
                "ambiguous_evidence".to_string(),
                format!(
                    "checkpoint target '{target}' matched {} actions for '{selector}'",
                    matches.len()
                ),
            )),
        };
    }
    Err((
        "missing_evidence".to_string(),
        format!(
            "unrecognized checkpoint target '{target}' (expected before:<sel>, after:<sel>, start, end, frame:start, frame:end, or mark:<name>)"
        ),
    ))
}

fn select_key_frames(
    manifest: &TakeManifest,
    region_metrics: &[RegionMetrics],
    effective_marker_samples: &[Option<usize>],
    checks: &[ReviewCheck],
    findings: &[ReviewFinding],
    legacy: bool,
) -> Vec<ReviewKeyFrame> {
    if manifest.frames.is_empty() {
        return Vec::new();
    }
    let last_idx = manifest.frames.len() - 1;
    let fps = manifest.shot.fps;

    let mut sample_frames: HashMap<usize, Vec<usize>> = HashMap::new();
    for frame in &manifest.frames {
        sample_frames
            .entry(frame.sample_id)
            .or_default()
            .push(frame.index);
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum KeyEntryId {
        /// Output frame at `frame_index`.
        Frame(usize),
        /// Inter-frame raw sample (`sample_id`) that backs zero output frames.
        SampleOnly(usize),
    }

    struct Merged {
        labels: Vec<String>,
        region: Option<String>,
    }

    let mut entries: BTreeMap<(u128, usize, u8, usize), (KeyEntryId, Merged)> = BTreeMap::new();

    let key_for_entry = |entry: KeyEntryId| -> (u128, usize, u8, usize) {
        match entry {
            KeyEntryId::Frame(fi) => {
                let frame = &manifest.frames[fi];
                (u128::from(frame.start_num_ms), frame.sample_id, 0u8, fi)
            }
            KeyEntryId::SampleOnly(sid) => {
                let sample = &manifest.samples[sid];
                (
                    u128::from(sample.reel_ms) * u128::from(fps),
                    sid,
                    1u8,
                    usize::MAX,
                )
            }
        }
    };

    let mut push = |entry: KeyEntryId, label: String, region: Option<String>| {
        let sort_key = key_for_entry(entry);
        let (_, merged) = entries.entry(sort_key).or_insert_with(|| {
            (
                entry,
                Merged {
                    labels: Vec::new(),
                    region: None,
                },
            )
        });
        if !merged.labels.contains(&label) {
            merged.labels.push(label);
        }
        if merged.region.is_none() {
            merged.region = region;
        }
    };

    // 1. Always include Start and Final output frames.
    push(KeyEntryId::Frame(0), "Start".to_string(), None);
    push(KeyEntryId::Frame(last_idx), "Final".to_string(), None);

    // 2. Include markers first so marker names (e.g. `Mark: 早期`, `Mark: midpoint`) lead
    // merged card captions and are never clipped off by narrow thumbnails.
    for (m_idx, marker) in manifest.markers.iter().enumerate() {
        let marker_sid = effective_marker_samples
            .get(m_idx)
            .copied()
            .flatten()
            .or(marker.sample_id);
        if let Some(fi) = marker.frame_index
            && fi <= last_idx
        {
            push(
                KeyEntryId::Frame(fi),
                format!("Mark: {}", marker.name),
                None,
            );
        } else if let Some(sid) = marker_sid
            && sid < manifest.samples.len()
        {
            if let Some(frames_for_s) = sample_frames.get(&sid)
                && let Some(&last_fi) = frames_for_s.last()
            {
                push(
                    KeyEntryId::Frame(last_fi),
                    format!("Mark: {}", marker.name),
                    None,
                );
            } else {
                push(
                    KeyEntryId::SampleOnly(sid),
                    format!("Mark: {}", marker.name),
                    None,
                );
            }
        }
    }

    // 3. Include ALL findings and their immediate neighboring frames (never silently dropped!).
    for finding in findings {
        // Show the sample that broke a stable tail even if the very next grid frame
        // had already returned to the final state.
        if !legacy
            && matches!(
                finding.kind.as_str(),
                "insufficient_tail_samples" | "unsettled_tail"
            )
            && let Some(prev) = finding.sample_id.and_then(|id| id.checked_sub(1))
            && !sample_frames.contains_key(&prev)
        {
            push(
                KeyEntryId::SampleOnly(prev),
                "Before tail change".to_string(),
                Some(finding.region.clone()),
            );
        }
        if let Some(idx) = finding.frame_index
            && idx <= last_idx
        {
            if idx > 0 {
                push(
                    KeyEntryId::Frame(idx - 1),
                    format!("Before finding ({})", finding.kind),
                    Some(finding.region.clone()),
                );
            }
            push(
                KeyEntryId::Frame(idx),
                format!("Finding: {}", finding.kind),
                Some(finding.region.clone()),
            );
            if idx < last_idx {
                push(
                    KeyEntryId::Frame(idx + 1),
                    format!("After finding ({})", finding.kind),
                    Some(finding.region.clone()),
                );
            }
        } else if let Some(sid) = finding.sample_id
            && sid < manifest.samples.len()
        {
            let sample = &manifest.samples[sid];
            let sample_num = u128::from(sample.reel_ms) * u128::from(fps);
            if let Some(before_fi) = manifest
                .frames
                .iter()
                .rposition(|f| u128::from(f.start_num_ms) <= sample_num && f.sample_id < sid)
            {
                push(
                    KeyEntryId::Frame(before_fi),
                    format!("Before finding ({})", finding.kind),
                    Some(finding.region.clone()),
                );
            }
            if let Some(frames_for_s) = sample_frames.get(&sid)
                && let Some(&fi) = frames_for_s.last()
            {
                push(
                    KeyEntryId::Frame(fi),
                    format!("Finding: {}", finding.kind),
                    Some(finding.region.clone()),
                );
            } else {
                push(
                    KeyEntryId::SampleOnly(sid),
                    format!("Finding: {}", finding.kind),
                    Some(finding.region.clone()),
                );
            }
            if let Some(after_fi) = manifest
                .frames
                .iter()
                .position(|f| u128::from(f.start_num_ms) >= sample_num && f.sample_id > sid)
            {
                push(
                    KeyEntryId::Frame(after_fi),
                    format!("After finding ({})", finding.kind),
                    Some(finding.region.clone()),
                );
            }
        }
    }

    // 4. Include pre-action and post-action frames.
    for action in &manifest.actions {
        if let Some(fi) = action.frame_index
            && fi <= last_idx
        {
            let pre = if legacy {
                fi.checked_sub(1).map(KeyEntryId::Frame)
            } else {
                action.pre_sample_id.map(|sid| {
                    sample_frames
                        .get(&sid)
                        .and_then(|frames| frames.last().copied())
                        .map_or(KeyEntryId::SampleOnly(sid), KeyEntryId::Frame)
                })
            };
            if let Some(entry) = pre {
                push(entry, format!("Pre-{}", action.kind), None);
            }
            push(
                KeyEntryId::Frame(fi),
                format!("Press {}", action.selector),
                None,
            );
        }
    }

    // 5. Include first/last change summary frames per watched region.
    for (region, metrics) in manifest.regions.iter().zip(region_metrics) {
        if let Some(first_c) = metrics.first_change_frame {
            push(
                KeyEntryId::Frame(first_c.min(last_idx)),
                format!("First change ({})", region.name),
                Some(region.name.clone()),
            );
        }
        if let Some(last_c) = metrics.last_change_frame {
            push(
                KeyEntryId::Frame(last_c.min(last_idx)),
                format!("Last change ({})", region.name),
                Some(region.name.clone()),
            );
        }
    }

    drop(push);

    // 6. Include comparison target samples of every failed checkpoint check when they are
    // inter-frame samples (e.g. `after:id:start` at an extra sample) or otherwise unrepresented
    // on the contact sheet, so reviewers always see both compared evidence images side-by-side.
    for check in checks {
        if check.passed || !check.kind.starts_with("checkpoint:") {
            continue;
        }
        let Some(target_sid) = check
            .observed
            .get("target_sample_id")
            .and_then(|v| v.as_u64())
            .and_then(|v| usize::try_from(v).ok())
        else {
            continue;
        };
        if target_sid >= manifest.samples.len() {
            continue;
        }
        let target_name = check
            .observed
            .get("target")
            .and_then(|v| v.as_str())
            .unwrap_or("target");
        let label = format!("Finding target: {target_name}");
        let region = Some(check.region.clone());

        let target_entry = if let Some(frames_for_s) = sample_frames.get(&target_sid) {
            let already_shown = entries.values().any(|(entry_id, _)| {
                matches!(entry_id, KeyEntryId::Frame(fi) if frames_for_s.contains(fi))
            });
            if !already_shown && let Some(&fi) = frames_for_s.first() {
                Some(KeyEntryId::Frame(fi))
            } else {
                None
            }
        } else {
            Some(KeyEntryId::SampleOnly(target_sid))
        };

        if let Some(entry) = target_entry {
            let sort_key = key_for_entry(entry);
            let (_, merged) = entries.entry(sort_key).or_insert_with(|| {
                (
                    entry,
                    Merged {
                        labels: Vec::new(),
                        region: None,
                    },
                )
            });
            if !merged.labels.contains(&label) {
                merged.labels.push(label);
            }
            if merged.region.is_none() {
                merged.region = region;
            }
        }
    }

    entries
        .into_values()
        .map(|(entry, merged)| match entry {
            KeyEntryId::Frame(frame_idx) => {
                let frame = &manifest.frames[frame_idx];
                ReviewKeyFrame {
                    frame_index: Some(frame.index),
                    sample_id: frame.sample_id,
                    reel_ms: frame.start_ms,
                    app_ms: frame.app_ms,
                    since_last_action_ms: frame.since_last_action_ms,
                    caption: merged.labels.join(" / "),
                    region: merged.region,
                }
            }
            KeyEntryId::SampleOnly(sid) => {
                let sample = &manifest.samples[sid];
                ReviewKeyFrame {
                    frame_index: None,
                    sample_id: sample.id,
                    reel_ms: sample.reel_ms as f64,
                    app_ms: sample.app_ms,
                    since_last_action_ms: sample.since_anchor_ms,
                    caption: merged.labels.join(" / "),
                    region: merged.region,
                }
            }
        })
        .collect()
}

fn load_rgba_checked(
    path: &Path,
    expected_w: u32,
    expected_h: u32,
    label: &str,
) -> Result<RgbaImage, ReelError> {
    let img = image::open(path)
        .map_err(|err| ReelError::InvalidTake(format!("failed to decode PNG '{label}': {err}")))?
        .to_rgba8();
    if img.width() != expected_w || img.height() != expected_h {
        return Err(ReelError::InvalidTake(format!(
            "PNG '{label}' has dimensions {}x{}, expected {}x{}",
            img.width(),
            img.height(),
            expected_w,
            expected_h
        )));
    }
    Ok(img)
}

/// Computes lowercase hex SHA-256 of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Computes lowercase hex SHA-256 of a file on disk.
pub fn sha256_file(path: &Path) -> Result<String, ReelError> {
    let bytes = std::fs::read(path)?;
    Ok(sha256_hex(&bytes))
}
