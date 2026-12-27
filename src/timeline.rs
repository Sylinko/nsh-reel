//! Single source of truth for timeline grid math, segment-to-frame mapping,
//! two-axis logical-to-pixel geometry mapping, and canonical `TakeManifest` assembly.

use std::collections::HashMap;

use crate::model::{
    ActionRecord, AssertionFailureInfo, EnvironmentInfo, FrameRecord, LogicalBounds, MarkerRecord,
    PixelRect, PointF64, PointI32, RecordingFaultInfo, RectF64, ReelError, RegionInset,
    RegionMetrics, ReviewStatus, SampleKind, SampleRecord, SegmentKind, ShotInfo, SizeF64, SizeU32,
    TAKE_FORMAT_VERSION, TakeManifest, TakeReview, WatchedRegion, WireEvent, WireEventPayload,
};

/// Provenance inputs collected by the recorder (or offline test fixture) before manifest assembly.
#[derive(Debug, Clone)]
pub struct EnvironmentSeed {
    pub target: String,
    pub nsh_cli_path: String,
    pub nsh_version: String,
    pub nsh_host_path: Option<String>,
    pub nsh_host_sha256: Option<String>,
    pub nsh_host_source: String,
    pub nsh_runtime_env: Option<String>,
}

/// Computes total output frames for positive scripted duration `duration_ms` at `fps`:
/// `ceil(duration_ms * fps / 1000) = (duration_ms * fps + 999) / 1000`.
pub fn total_frame_count(duration_ms: u64, fps: u32) -> usize {
    if duration_ms == 0 || fps == 0 {
        return 0;
    }
    let num = u128::from(duration_ms) * u128::from(fps);
    usize::try_from(num.div_ceil(1000)).expect("frame count fits in usize")
}

/// Computes actual encoded duration in milliseconds for `frame_count` frames at `fps`.
pub fn encoded_duration_ms(frame_count: usize, fps: u32) -> f64 {
    if fps == 0 {
        return 0.0;
    }
    (frame_count as f64) * 1000.0 / f64::from(fps)
}

/// Exact floating-point start time in ms of output frame `index` (`index * 1000 / fps`).
pub fn frame_start_ms(index: usize, fps: u32) -> f64 {
    if fps == 0 {
        return 0.0;
    }
    (index as f64) * 1000.0 / f64::from(fps)
}

/// Exact integer numerator in ms of output frame `index` (`index * 1000`),
/// representing the exact rational start time `start_num_ms / fps` ms.
pub fn frame_start_num_ms(index: usize) -> u64 {
    (index as u64) * 1000
}

/// Returns true iff grid frame `index` falls in the half-open reel interval `[reel_start_ms, reel_end_ms)`.
/// Uses exact integer cross-multiplication: `i * 1000 >= R_start * fps && i * 1000 < R_end * fps`.
pub fn frame_in_interval(index: usize, reel_start_ms: u64, reel_end_ms: u64, fps: u32) -> bool {
    if reel_end_ms <= reel_start_ms || fps == 0 {
        return false;
    }
    let lhs = (index as u128) * 1000;
    let start_rhs = u128::from(reel_start_ms) * u128::from(fps);
    let end_rhs = u128::from(reel_end_ms) * u128::from(fps);
    lhs >= start_rhs && lhs < end_rhs
}

/// Returns all grid frame indices in the half-open reel interval `[reel_start_ms, reel_end_ms)`.
pub fn frames_in_interval(reel_start_ms: u64, reel_end_ms: u64, fps: u32) -> Vec<usize> {
    if reel_end_ms <= reel_start_ms || fps == 0 {
        return Vec::new();
    }
    let start_idx = first_frame_at_or_after(reel_start_ms, fps);
    let end_idx = first_frame_at_or_after(reel_end_ms, fps);
    (start_idx..end_idx).collect()
}

/// Returns the smallest grid frame index `i >= 0` whose start satisfies `i * 1000 >= reel_ms * fps`.
pub fn first_frame_at_or_after(reel_ms: u64, fps: u32) -> usize {
    if fps == 0 {
        return 0;
    }
    let rhs = u128::from(reel_ms) * u128::from(fps);
    usize::try_from(rhs.div_ceil(1000)).expect("frame index fits in usize")
}

/// Returns the integer clock reel position (`floor(frame_index * 1000 / fps)`)
/// requested for grid frame `frame_index` in format v2+.
///
/// The exact rational grid start is `frame_start_num_ms(frame_index) / fps` ms, whereas
/// the integer clock advance uses floor division so every grid frame inside `[reel_start_ms, reel_end_ms)`
/// is sampled strictly inside `[reel_start_ms, reel_end_ms)` and never crosses into the next segment.
pub fn grid_frame_clock_reel_ms(frame_index: usize, fps: u32) -> u64 {
    if fps == 0 {
        return 0;
    }
    let lhs = (frame_index as u128) * 1000;
    u64::try_from(lhs / u128::from(fps)).expect("clock reel_ms fits in u64")
}

/// Returns the legacy v1 integer clock reel position (`Math.round(frame_index * 1000 / fps)`),
/// using exact half-up integer arithmetic matching JavaScript `Math.round`.
/// Used strictly when validating `format_version == 1` Takes recorded before v2 switched
/// grid clock advances to floor division.
pub fn grid_frame_clock_reel_ms_v1_rounded(frame_index: usize, fps: u32) -> u64 {
    if fps == 0 {
        return 0;
    }
    let num = (frame_index as u128) * 1000;
    let d = u128::from(fps);
    let q = num / d;
    let r = num % d;
    let rounded = if r.saturating_mul(2) >= d { q + 1 } else { q };
    u64::try_from(rounded).expect("v1 rounded clock reel_ms fits in u64")
}

/// Returns the integer millisecond clock advance offset from `reel_start_ms` to grid frame
/// `frame_index`: `floor((frame_index * 1000 - reel_start_ms * fps) / fps)`.
/// Guaranteed to stay strictly inside `[0, duration_ms)` whenever `frame_in_interval` holds.
pub fn grid_frame_offset_ms(frame_index: usize, reel_start_ms: u64, fps: u32) -> u64 {
    grid_frame_clock_reel_ms(frame_index, fps).saturating_sub(reel_start_ms)
}

/// Maps a logical rectangle with optional inward inset into physical pixels using two-axis scaling.
/// Clamps to `[0, frame_px]` after checking non-empty intersection and rejects empty pixel rectangles.
pub fn map_logical_rect_to_pixels(
    bounds: RectF64,
    inset: RegionInset,
    scale_x: f64,
    scale_y: f64,
    frame_px: SizeU32,
    label: &str,
) -> Result<PixelRect, ReelError> {
    if !scale_x.is_finite() || !scale_y.is_finite() || scale_x <= 0.0 || scale_y <= 0.0 {
        return Err(ReelError::InvalidTake(format!(
            "invalid pixel scale ({scale_x}, {scale_y}) while mapping {label}"
        )));
    }
    let lx = bounds.x + inset.left;
    let ly = bounds.y + inset.top;
    let lw = bounds.width - inset.left - inset.right;
    let lh = bounds.height - inset.top - inset.bottom;
    if !lx.is_finite() || !ly.is_finite() || !lw.is_finite() || !lh.is_finite() {
        return Err(ReelError::recording_fault(RecordingFaultInfo {
            kind: "watch".to_string(),
            code: Some("ERR_NSH_REEL_WATCH_INVALID".to_string()),
            operation: Some("map_bounds".to_string()),
            selector: Some(label.to_string()),
            reel_ms: None,
            app_ms: None,
            message: format!("non-finite logical bounds for {label}"),
        }));
    }
    if lw <= 0.0 || lh <= 0.0 {
        return Err(ReelError::recording_fault(RecordingFaultInfo {
            kind: "watch".to_string(),
            code: Some("ERR_NSH_REEL_WATCH_INVALID".to_string()),
            operation: Some("map_bounds".to_string()),
            selector: Some(label.to_string()),
            reel_ms: None,
            app_ms: None,
            message: format!(
                "logical bounds after inset for {label} are non-positive ({lw:.2} x {lh:.2} pt)"
            ),
        }));
    }

    let raw_x0 = (lx * scale_x).round() as i64;
    let raw_y0 = (ly * scale_y).round() as i64;
    let raw_x1 = ((lx + lw) * scale_x).round() as i64;
    let raw_y1 = ((ly + lh) * scale_y).round() as i64;

    let max_w = i64::from(frame_px.width);
    let max_h = i64::from(frame_px.height);

    let x0 = raw_x0.clamp(0, max_w);
    let y0 = raw_y0.clamp(0, max_h);
    let x1 = raw_x1.clamp(0, max_w);
    let y1 = raw_y1.clamp(0, max_h);

    if x1 <= x0 || y1 <= y0 {
        return Err(ReelError::recording_fault(RecordingFaultInfo {
            kind: "watch".to_string(),
            code: Some("ERR_NSH_REEL_WATCH_INVALID".to_string()),
            operation: Some("map_bounds".to_string()),
            selector: Some(label.to_string()),
            reel_ms: None,
            app_ms: None,
            message: format!(
                "mapped pixel bounds for {label} [{raw_x0},{raw_y0}..{raw_x1},{raw_y1}] do not intersect frame {}x{}",
                frame_px.width, frame_px.height
            ),
        }));
    }

    Ok(PixelRect {
        x: x0 as u32,
        y: y0 as u32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    })
}

/// Maps a logical point to physical pixel coordinates using exact two-axis scaling.
pub fn map_logical_point_to_pixels(point: PointF64, scale_x: f64, scale_y: f64) -> PointI32 {
    PointI32 {
        x: (point.x * scale_x).round() as i32,
        y: (point.y * scale_y).round() as i32,
    }
}

/// Even actions at the same millisecond have distinct sample epochs. A press without a
/// sample before the next press has no post image, and may not anchor a comparison.
pub(crate) fn action_links(
    samples: &[SampleRecord],
    frames: &[FrameRecord],
    action_id: usize,
    reel_ms: u64,
    fps: u32,
) -> (Option<usize>, Option<usize>, Option<usize>) {
    let split = samples.partition_point(|s| s.anchor_action_id < Some(action_id));
    let pre = samples[..split]
        .last()
        .filter(|s| s.anchor_action_id == action_id.checked_sub(1))
        .map(|s| s.id);
    let post = samples
        .get(split)
        .filter(|s| s.anchor_action_id == Some(action_id))
        .map(|s| s.id);
    let frame = frames
        .get(first_frame_at_or_after(reel_ms, fps))
        .filter(|f| samples[f.sample_id].anchor_action_id == Some(action_id))
        .map(|f| f.index);
    (pre, post, frame)
}

/// Validates and assembles a canonical `TakeManifest` (with `complete: false` until
/// review finishes) from a validated wire event stream.
pub fn build_manifest_from_events(
    events: &[WireEvent],
    script_file: String,
    env_seed: EnvironmentSeed,
    frame_px: SizeU32,
) -> Result<TakeManifest, ReelError> {
    if frame_px.width == 0 || frame_px.height == 0 {
        return Err(ReelError::InvalidTake(
            "frame pixel dimensions must be positive".to_string(),
        ));
    }

    let mut run_start = None;
    let mut viewport: Option<(f64, f64)> = None;
    let mut run_complete = None;

    let mut samples: Vec<SampleRecord> = Vec::new();
    let mut current_action: Option<(usize, u64, u64)> = None;
    let mut running_warmup_ms: u64 = 0;

    struct PendingAction {
        seq: u64,
        action_id: usize,
        kind: String,
        selector: String,
        raw_app_ms: u64,
        app_ms: u64,
        reel_ms: u64,
        logical_bounds: RectF64,
        click_logical: PointF64,
    }
    let mut pending_actions: Vec<PendingAction> = Vec::new();

    struct PendingMarker {
        seq: u64,
        name: String,
        raw_app_ms: u64,
        app_ms: u64,
        reel_ms: u64,
        anchor_action_id: Option<usize>,
        since_anchor_ms: Option<i64>,
    }
    let mut pending_markers: Vec<PendingMarker> = Vec::new();

    struct PendingWatch {
        name: String,
        selector: String,
        app_ms: u64,
        reel_ms: u64,
        logical_bounds: LogicalBounds,
        inset: RegionInset,
        expectations: Option<crate::model::MotionExpectations>,
    }
    let mut pending_watches: Vec<PendingWatch> = Vec::new();

    struct PendingSegment {
        kind: SegmentKind,
        duration_ms: u64,
        reel_start_ms: u64,
        reel_end_ms: u64,
        points: Vec<crate::model::WireSegmentPoint>,
    }
    let mut pending_segments: Vec<PendingSegment> = Vec::new();

    for event in events {
        match &event.payload {
            WireEventPayload::RunStart {
                shot_name,
                entry,
                fps,
                requested_viewport,
                reduced_motion,
                color_scheme,
                font_scale,
                ui_scale,
                locale,
            } => {
                if run_start.is_some() {
                    return Err(protocol_fault(
                        "ERR_NSH_REEL_DUPLICATE_START",
                        "duplicate run_start event in recording stream",
                    ));
                }
                if *fps == 0 || *fps > 1000 {
                    return Err(protocol_fault(
                        "ERR_NSH_REEL_INVALID_FPS",
                        format!("fps ({fps}) must be in 1..=1000"),
                    ));
                }
                run_start = Some((
                    shot_name.clone(),
                    entry.clone(),
                    *fps,
                    *requested_viewport,
                    *reduced_motion,
                    color_scheme.clone(),
                    *font_scale,
                    *ui_scale,
                    locale.clone(),
                ));
            }
            WireEventPayload::Viewport {
                logical_width,
                logical_height,
                ..
            } => {
                if *logical_width > 0.0 && *logical_height > 0.0 {
                    viewport = Some((*logical_width, *logical_height));
                }
            }
            WireEventPayload::Advance {
                duration_ms,
                is_warmup,
                ..
            } => {
                if *is_warmup {
                    running_warmup_ms = running_warmup_ms.saturating_add(*duration_ms);
                }
            }
            WireEventPayload::Watch {
                name,
                selector,
                app_ms,
                reel_ms,
                logical_bounds,
                inset,
                expectations,
                ..
            } => {
                let effective_name = if name.trim().is_empty() {
                    selector.clone()
                } else {
                    name.clone()
                };
                if let Some(exp) = expectations {
                    validate_watch_expectations(exp, selector, *reel_ms, *app_ms)?;
                }
                let normalized_expectations =
                    expectations.clone().filter(|exp| exp.has_any_setting());
                pending_watches.push(PendingWatch {
                    name: effective_name,
                    selector: selector.clone(),
                    app_ms: *app_ms,
                    reel_ms: *reel_ms,
                    logical_bounds: *logical_bounds,
                    inset: inset.unwrap_or_default(),
                    expectations: normalized_expectations,
                });
            }
            WireEventPayload::Action {
                action_id,
                kind,
                selector,
                raw_app_ms,
                app_ms,
                reel_ms,
                logical_bounds,
                click_logical,
            } => {
                let expected_action_id = pending_actions.len();
                if *action_id != expected_action_id {
                    return Err(protocol_fault(
                        "ERR_NSH_REEL_ACTION_ORDER",
                        format!(
                            "action IDs must be contiguous starting at 0: expected {expected_action_id}, got {action_id}"
                        ),
                    ));
                }
                current_action = Some((*action_id, *raw_app_ms, *app_ms));
                pending_actions.push(PendingAction {
                    seq: event.seq,
                    action_id: *action_id,
                    kind: kind.clone(),
                    selector: selector.clone(),
                    raw_app_ms: *raw_app_ms,
                    app_ms: *app_ms,
                    reel_ms: *reel_ms,
                    logical_bounds: *logical_bounds,
                    click_logical: *click_logical,
                });
            }
            WireEventPayload::Mark {
                name,
                raw_app_ms,
                app_ms,
                reel_ms,
            } => {
                if app_ms.saturating_add(running_warmup_ms) != *raw_app_ms {
                    return Err(protocol_fault(
                        "ERR_NSH_REEL_CLOCK_MISMATCH",
                        format!(
                            "marker '{name}' app_ms ({app_ms}) + warmup_so_far ({running_warmup_ms}) != raw_app_ms ({raw_app_ms})"
                        ),
                    ));
                }
                let (anchor_action_id, since_anchor_ms) = match current_action {
                    Some((id, _act_raw, act_app)) => {
                        (Some(id), Some(*app_ms as i64 - act_app as i64))
                    }
                    None => (None, None),
                };
                pending_markers.push(PendingMarker {
                    seq: event.seq,
                    name: name.clone(),
                    raw_app_ms: *raw_app_ms,
                    app_ms: *app_ms,
                    reel_ms: *reel_ms,
                    anchor_action_id,
                    since_anchor_ms,
                });
            }
            WireEventPayload::Sample {
                sample_id,
                rel_path,
                kind,
                raw_app_ms,
                app_ms,
                reel_ms,
                anchor_action_id,
                since_anchor_ms,
            } => {
                let expected_id = samples.len();
                if *sample_id != expected_id {
                    return Err(protocol_fault(
                        "ERR_NSH_REEL_SAMPLE_ORDER",
                        format!(
                            "sample IDs must be contiguous starting at 0: expected {expected_id}, got {sample_id}"
                        ),
                    ));
                }
                let expected_anchor = current_action.map(|(id, _, _)| id);
                if *anchor_action_id != expected_anchor {
                    return Err(protocol_fault(
                        "ERR_NSH_REEL_SAMPLE_ANCHOR",
                        format!(
                            "sample #{sample_id} reported anchor_action_id {:?}, expected {:?}",
                            anchor_action_id, expected_anchor
                        ),
                    ));
                }
                samples.push(SampleRecord {
                    id: *sample_id,
                    seq: event.seq,
                    rel_path: rel_path.clone(),
                    order: expected_id,
                    kind: *kind,
                    raw_app_ms: *raw_app_ms,
                    app_ms: *app_ms,
                    reel_ms: *reel_ms,
                    grid_start_num_ms: None,
                    anchor_action_id: *anchor_action_id,
                    since_anchor_ms: *since_anchor_ms,
                    sha256: String::new(),
                    same_pixels_as_prev_sample: false,
                });
            }
            WireEventPayload::Segment {
                kind,
                duration_ms,
                reel_start_ms,
                reel_end_ms,
                points,
                ..
            } => {
                pending_segments.push(PendingSegment {
                    kind: *kind,
                    duration_ms: *duration_ms,
                    reel_start_ms: *reel_start_ms,
                    reel_end_ms: *reel_end_ms,
                    points: points.clone(),
                });
            }
            WireEventPayload::Error {
                category,
                code,
                operation,
                selector,
                app_ms,
                reel_ms,
                message,
                ..
            } => {
                if category == "assertion" {
                    return Err(ReelError::assertion_failure(AssertionFailureInfo {
                        message: message.clone(),
                        matcher: code.clone(),
                        expected: None,
                        actual: None,
                        reel_ms: *reel_ms,
                        app_ms: *app_ms,
                    }));
                }
                return Err(ReelError::recording_fault(RecordingFaultInfo {
                    kind: category.clone(),
                    code: code.clone(),
                    operation: operation.clone(),
                    selector: selector.clone(),
                    reel_ms: *reel_ms,
                    app_ms: *app_ms,
                    message: message.clone(),
                }));
            }
            WireEventPayload::RunComplete {
                total_samples,
                reel_duration_ms,
                raw_app_duration_ms,
                warmup_ms,
                app_duration_ms,
            } => {
                if run_complete.is_some() {
                    return Err(protocol_fault(
                        "ERR_NSH_REEL_DUPLICATE_COMPLETE",
                        "duplicate run_complete event in recording stream",
                    ));
                }
                run_complete = Some((
                    *total_samples,
                    *reel_duration_ms,
                    *raw_app_duration_ms,
                    *warmup_ms,
                    *app_duration_ms,
                ));
            }
        }
    }

    let (
        shot_name,
        entry,
        fps,
        requested_viewport,
        reduced_motion,
        color_scheme,
        font_scale,
        ui_scale,
        locale,
    ) = run_start.ok_or_else(|| {
        protocol_fault(
            "ERR_NSH_REEL_MISSING_START",
            "recording stream missing run_start event",
        )
    })?;

    let (total_samples, reel_duration_ms, _raw_app_duration_ms, warmup_ms, _app_duration_ms) =
        run_complete.ok_or_else(|| {
            protocol_fault(
                "ERR_NSH_REEL_INCOMPLETE",
                "recording aborted before run_complete was emitted",
            )
        })?;

    if samples.len() != total_samples {
        return Err(protocol_fault(
            "ERR_NSH_REEL_SAMPLE_COUNT",
            format!(
                "run_complete reported {total_samples} samples, but stream emitted {}",
                samples.len()
            ),
        ));
    }

    if warmup_ms != running_warmup_ms {
        return Err(protocol_fault(
            "ERR_NSH_REEL_WARMUP_MISMATCH",
            format!(
                "run_complete reported warmup_ms={warmup_ms}, but warmup advance events totaled {running_warmup_ms} ms"
            ),
        ));
    }

    if reel_duration_ms == 0 {
        return Err(protocol_fault(
            "ERR_NSH_REEL_EMPTY_TIMELINE",
            "shot produced zero reel duration; at least one capture() or hold() is required",
        ));
    }

    let frame_count = total_frame_count(reel_duration_ms, fps);
    if frame_count == 0 {
        return Err(protocol_fault(
            "ERR_NSH_REEL_EMPTY_TIMELINE",
            "shot produced zero output frames",
        ));
    }

    // Validate segment continuity and exact 1-to-1 frame assignment against canonical grid math.
    let mut assigned_frames: Vec<Option<FrameRecord>> = vec![None; frame_count];
    let mut reel_cursor: u64 = 0;

    for (seg_idx, seg) in pending_segments.iter().enumerate() {
        if seg.duration_ms == 0 {
            return Err(protocol_fault(
                "ERR_NSH_REEL_INVALID_SEGMENT",
                format!("segment #{seg_idx} has zero duration"),
            ));
        }
        if seg.reel_start_ms != reel_cursor {
            return Err(protocol_fault(
                "ERR_NSH_REEL_SEGMENT_GAP",
                format!(
                    "segment #{seg_idx} starts at {} ms, expected contiguous cursor {} ms",
                    seg.reel_start_ms, reel_cursor
                ),
            ));
        }
        if seg.reel_end_ms != seg.reel_start_ms + seg.duration_ms {
            return Err(protocol_fault(
                "ERR_NSH_REEL_SEGMENT_BOUNDS",
                format!(
                    "segment #{seg_idx} end {} ms does not match start {} + duration {}",
                    seg.reel_end_ms, seg.reel_start_ms, seg.duration_ms
                ),
            ));
        }
        reel_cursor = seg.reel_end_ms;

        let expected_frames = frames_in_interval(seg.reel_start_ms, seg.reel_end_ms, fps);

        match seg.kind {
            SegmentKind::Hold => {
                if expected_frames.is_empty() {
                    if seg.points.len() > 1 {
                        return Err(protocol_fault(
                            "ERR_NSH_REEL_HOLD_POINTS",
                            format!(
                                "hold segment #{seg_idx} with no grid frames had {} points",
                                seg.points.len()
                            ),
                        ));
                    }
                    if let Some(pt) = seg.points.first() {
                        if !pt.frame_indices.is_empty() {
                            return Err(protocol_fault(
                                "ERR_NSH_REEL_HOLD_FRAMES",
                                format!(
                                    "hold segment #{seg_idx} claimed frames {:?}, expected none",
                                    pt.frame_indices
                                ),
                            ));
                        }
                        if pt.sample_id >= samples.len() {
                            return Err(protocol_fault(
                                "ERR_NSH_REEL_SAMPLE_OOB",
                                format!(
                                    "hold segment #{seg_idx} references invalid sample {}",
                                    pt.sample_id
                                ),
                            ));
                        }
                    }
                } else {
                    if seg.points.len() != 1 {
                        return Err(protocol_fault(
                            "ERR_NSH_REEL_HOLD_POINTS",
                            format!(
                                "hold segment #{seg_idx} must have exactly 1 sample point, got {}",
                                seg.points.len()
                            ),
                        ));
                    }
                    let pt = &seg.points[0];
                    if pt.kind != SampleKind::Hold {
                        return Err(protocol_fault(
                            "ERR_NSH_REEL_HOLD_KIND",
                            format!("hold segment #{seg_idx} point must have kind=hold"),
                        ));
                    }
                    if pt.frame_indices != expected_frames {
                        return Err(protocol_fault(
                            "ERR_NSH_REEL_HOLD_GRID_MISMATCH",
                            format!(
                                "hold segment #{seg_idx} [{}, {}) ms frame mismatch: reported {:?}, expected {:?}",
                                seg.reel_start_ms,
                                seg.reel_end_ms,
                                pt.frame_indices,
                                expected_frames
                            ),
                        ));
                    }
                    let sample = samples.get(pt.sample_id).ok_or_else(|| {
                        protocol_fault(
                            "ERR_NSH_REEL_SAMPLE_OOB",
                            format!(
                                "hold segment #{seg_idx} references out-of-range sample {}",
                                pt.sample_id
                            ),
                        )
                    })?;

                    for (pos, &frame_idx) in expected_frames.iter().enumerate() {
                        if frame_idx >= frame_count {
                            return Err(protocol_fault(
                                "ERR_NSH_REEL_FRAME_OOB",
                                format!(
                                    "frame index {frame_idx} out of bounds (frame_count={frame_count})"
                                ),
                            ));
                        }
                        if assigned_frames[frame_idx].is_some() {
                            return Err(protocol_fault(
                                "ERR_NSH_REEL_DUPLICATE_FRAME",
                                format!("frame index {frame_idx} assigned more than once"),
                            ));
                        }
                        assigned_frames[frame_idx] = Some(FrameRecord {
                            index: frame_idx,
                            start_ms: frame_start_ms(frame_idx, fps),
                            start_num_ms: frame_start_num_ms(frame_idx),
                            sample_id: sample.id,
                            reused_sample: pos > 0,
                            pixels_changed: false,
                            app_ms: sample.app_ms,
                            since_last_action_ms: sample.since_anchor_ms,
                        });
                    }
                }
            }
            SegmentKind::Capture => {
                let mut claimed_frames = Vec::new();
                for pt in &seg.points {
                    let sample = samples.get_mut(pt.sample_id).ok_or_else(|| {
                        protocol_fault(
                            "ERR_NSH_REEL_SAMPLE_OOB",
                            format!(
                                "capture segment #{seg_idx} references out-of-range sample {}",
                                pt.sample_id
                            ),
                        )
                    })?;
                    match pt.kind {
                        SampleKind::Extra => {
                            if !pt.frame_indices.is_empty() {
                                return Err(protocol_fault(
                                    "ERR_NSH_REEL_EXTRA_FRAME",
                                    format!(
                                        "extra sample {} in segment #{seg_idx} must not claim output frames",
                                        pt.sample_id
                                    ),
                                ));
                            }
                            if pt.offset_ms >= seg.duration_ms {
                                return Err(protocol_fault(
                                    "ERR_NSH_REEL_EXTRA_OFFSET",
                                    format!(
                                        "extra sample {} offset {} ms is outside [0, {})",
                                        pt.sample_id, pt.offset_ms, seg.duration_ms
                                    ),
                                ));
                            }
                            let expected_reel = seg.reel_start_ms + pt.offset_ms;
                            if sample.reel_ms != expected_reel {
                                return Err(protocol_fault(
                                    "ERR_NSH_REEL_EXTRA_REEL_MS",
                                    format!(
                                        "extra sample {} reel_ms {} does not match expected {expected_reel} ms",
                                        pt.sample_id, sample.reel_ms
                                    ),
                                ));
                            }
                        }
                        SampleKind::Grid => {
                            if pt.frame_indices.len() != 1 {
                                return Err(protocol_fault(
                                    "ERR_NSH_REEL_GRID_FRAME_COUNT",
                                    format!(
                                        "grid sample {} in segment #{seg_idx} must claim exactly 1 frame, got {:?}",
                                        pt.sample_id, pt.frame_indices
                                    ),
                                ));
                            }
                            let frame_idx = pt.frame_indices[0];
                            if frame_idx >= frame_count {
                                return Err(protocol_fault(
                                    "ERR_NSH_REEL_FRAME_OOB",
                                    format!(
                                        "frame index {frame_idx} out of bounds (frame_count={frame_count})"
                                    ),
                                ));
                            }
                            if assigned_frames[frame_idx].is_some() {
                                return Err(protocol_fault(
                                    "ERR_NSH_REEL_DUPLICATE_FRAME",
                                    format!("frame index {frame_idx} assigned more than once"),
                                ));
                            }
                            let expected_offset =
                                grid_frame_offset_ms(frame_idx, seg.reel_start_ms, fps);
                            let expected_clock_reel = grid_frame_clock_reel_ms(frame_idx, fps);
                            if pt.offset_ms != expected_offset
                                || sample.reel_ms != expected_clock_reel
                                || sample.reel_ms >= seg.reel_end_ms
                            {
                                return Err(protocol_fault(
                                    "ERR_NSH_REEL_GRID_SAMPLE_TIMING",
                                    format!(
                                        "grid sample {} for frame #{frame_idx} has offset={} ms / reel_ms={} ms, expected offset={expected_offset} ms / reel_ms={expected_clock_reel} ms inside [{}, {})",
                                        pt.sample_id,
                                        pt.offset_ms,
                                        sample.reel_ms,
                                        seg.reel_start_ms,
                                        seg.reel_end_ms
                                    ),
                                ));
                            }
                            sample.grid_start_num_ms = Some(frame_start_num_ms(frame_idx));
                            claimed_frames.push(frame_idx);
                            assigned_frames[frame_idx] = Some(FrameRecord {
                                index: frame_idx,
                                start_ms: frame_start_ms(frame_idx, fps),
                                start_num_ms: frame_start_num_ms(frame_idx),
                                sample_id: sample.id,
                                reused_sample: false,
                                pixels_changed: false,
                                app_ms: sample.app_ms,
                                since_last_action_ms: sample.since_anchor_ms,
                            });
                        }
                        SampleKind::Hold => {
                            return Err(protocol_fault(
                                "ERR_NSH_REEL_CAPTURE_HOLD_KIND",
                                format!(
                                    "capture segment #{seg_idx} cannot contain hold-kind point"
                                ),
                            ));
                        }
                    }
                }
                if claimed_frames != expected_frames {
                    return Err(protocol_fault(
                        "ERR_NSH_REEL_CAPTURE_GRID_MISMATCH",
                        format!(
                            "capture segment #{seg_idx} [{}, {}) ms frame mismatch: reported {:?}, expected {:?}",
                            seg.reel_start_ms, seg.reel_end_ms, claimed_frames, expected_frames
                        ),
                    ));
                }
            }
        }
    }

    if reel_cursor != reel_duration_ms {
        return Err(protocol_fault(
            "ERR_NSH_REEL_DURATION_MISMATCH",
            format!(
                "segment sum {reel_cursor} ms does not match run_complete reel_duration_ms {reel_duration_ms} ms"
            ),
        ));
    }

    let mut frames = Vec::with_capacity(frame_count);
    for (idx, slot) in assigned_frames.into_iter().enumerate() {
        let frame = slot.ok_or_else(|| {
            protocol_fault(
                "ERR_NSH_REEL_MISSING_FRAME",
                format!("output frame #{idx} was not assigned by any segment"),
            )
        })?;
        frames.push(frame);
    }

    // Resolve viewport and two-axis logical-to-pixel scale.
    let viewport_pt = match viewport {
        Some((w, h)) => SizeF64 {
            width: w,
            height: h,
        },
        None => requested_viewport,
    };
    if !viewport_pt.width.is_finite()
        || !viewport_pt.height.is_finite()
        || viewport_pt.width <= 0.0
        || viewport_pt.height <= 0.0
    {
        return Err(protocol_fault(
            "ERR_NSH_REEL_INVALID_VIEWPORT",
            format!(
                "invalid logical viewport dimensions {} x {}",
                viewport_pt.width, viewport_pt.height
            ),
        ));
    }
    let scale_x = f64::from(frame_px.width) / viewport_pt.width;
    let scale_y = f64::from(frame_px.height) / viewport_pt.height;

    // Build actions with exact pre_sample_id / post_sample_id and true post-action frame_index.
    let mut actions = Vec::with_capacity(pending_actions.len());
    for act in pending_actions {
        let (pre_sample_id, post_sample_id, frame_index) =
            action_links(&samples, &frames, act.action_id, act.reel_ms, fps);
        let pixel_bounds = map_logical_rect_to_pixels(
            act.logical_bounds,
            RegionInset::default(),
            scale_x,
            scale_y,
            frame_px,
            &format!("action {}", act.selector),
        )?;
        let click_pixel = map_logical_point_to_pixels(act.click_logical, scale_x, scale_y);

        actions.push(ActionRecord {
            id: act.action_id,
            seq: act.seq,
            kind: act.kind,
            selector: act.selector,
            raw_app_ms: act.raw_app_ms,
            app_ms: act.app_ms,
            reel_ms: act.reel_ms,
            frame_index,
            pre_sample_id,
            post_sample_id,
            logical_bounds: act.logical_bounds,
            pixel_bounds,
            click_logical: act.click_logical,
            click_pixel,
        });
    }

    // Build markers linked to their exact causal state sample (never borrowing neighbor frames).
    let mut markers = Vec::with_capacity(pending_markers.len());
    for m in pending_markers {
        let sample_id = resolve_exact_marker_sample(
            &samples,
            m.seq,
            m.raw_app_ms,
            m.app_ms,
            m.reel_ms,
            m.anchor_action_id,
        );
        let candidate_fi = first_frame_at_or_after(m.reel_ms, fps);
        let frame_index = match sample_id {
            Some(sid) if candidate_fi < frame_count && frames[candidate_fi].sample_id == sid => {
                Some(candidate_fi)
            }
            _ => None,
        };
        markers.push(MarkerRecord {
            name: m.name,
            seq: m.seq,
            raw_app_ms: m.raw_app_ms,
            app_ms: m.app_ms,
            reel_ms: m.reel_ms,
            anchor_action_id: m.anchor_action_id,
            since_anchor_ms: m.since_anchor_ms,
            sample_id,
            frame_index,
        });
    }

    // Build watched regions with unique names and two-axis mapped pixel bounds.
    let mut region_name_counts: HashMap<String, usize> = HashMap::new();
    let mut regions = Vec::with_capacity(pending_watches.len());
    for w in pending_watches {
        let count = region_name_counts.entry(w.name.clone()).or_insert(0);
        let unique_name = if *count == 0 {
            w.name.clone()
        } else {
            format!("{}#{}", w.name, *count + 1)
        };
        *count += 1;

        if w.logical_bounds.hidden
            || w.logical_bounds.width <= 0.0
            || w.logical_bounds.height <= 0.0
        {
            return Err(ReelError::recording_fault(RecordingFaultInfo {
                kind: "watch".to_string(),
                code: Some("ERR_NSH_REEL_WATCH_INVALID".to_string()),
                operation: Some("watch".to_string()),
                selector: Some(w.selector),
                reel_ms: Some(w.reel_ms),
                app_ms: Some(w.app_ms),
                message: format!(
                    "watched region '{}' is hidden or empty ({:.1}x{:.1} pt)",
                    unique_name, w.logical_bounds.width, w.logical_bounds.height
                ),
            }));
        }

        if w.logical_bounds.clipped {
            return Err(ReelError::recording_fault(RecordingFaultInfo {
                kind: "watch".to_string(),
                code: Some("ERR_NSH_REEL_WATCH_CLIPPED".to_string()),
                operation: Some("watch".to_string()),
                selector: Some(w.selector),
                reel_ms: Some(w.reel_ms),
                app_ms: Some(w.app_ms),
                message: format!(
                    "watched region '{}' is clipped by an ancestor container (clipped=true), so its visible pixel region cannot be reliably isolated from neighboring views; watch the clipping container instead",
                    unique_name
                ),
            }));
        }

        let pixel_bounds = map_logical_rect_to_pixels(
            w.logical_bounds.as_rect(),
            w.inset,
            scale_x,
            scale_y,
            frame_px,
            &format!("watch '{}' ({})", unique_name, w.selector),
        )?;

        regions.push(WatchedRegion {
            name: unique_name,
            selector: w.selector,
            reel_ms: w.reel_ms,
            logical_bounds: w.logical_bounds,
            inset: w.inset,
            pixel_bounds,
            expectations: w.expectations,
            metrics: RegionMetrics::default(),
        });
    }

    let shot = ShotInfo {
        name: shot_name,
        script_file,
        entry,
        fps,
        width_pt: viewport_pt.width,
        height_pt: viewport_pt.height,
        scripted_duration_ms: reel_duration_ms,
        encoded_duration_ms: encoded_duration_ms(frame_count, fps),
        warmup_ms,
        frame_count,
    };

    let environment = EnvironmentInfo {
        target: env_seed.target,
        nsh_cli_path: env_seed.nsh_cli_path,
        nsh_version: env_seed.nsh_version,
        nsh_host_path: env_seed.nsh_host_path,
        nsh_host_sha256: env_seed.nsh_host_sha256,
        nsh_host_source: env_seed.nsh_host_source,
        nsh_runtime_env: env_seed.nsh_runtime_env,
        reduced_motion,
        color_scheme,
        font_scale,
        ui_scale,
        locale,
        viewport_pt,
        frame_px,
        scale_x,
        scale_y,
    };

    Ok(TakeManifest {
        format_version: TAKE_FORMAT_VERSION,
        complete: false,
        shot,
        environment,
        samples,
        frames,
        actions,
        markers,
        regions,
        review: TakeReview {
            status: ReviewStatus::NotChecked,
            checks: Vec::new(),
            findings: Vec::new(),
            key_frames: Vec::new(),
        },
    })
}

pub(crate) fn resolve_exact_marker_sample(
    samples: &[SampleRecord],
    marker_seq: u64,
    marker_raw_app_ms: u64,
    marker_app_ms: u64,
    marker_reel_ms: u64,
    marker_anchor_action_id: Option<usize>,
) -> Option<usize> {
    let matching = |s: &&SampleRecord| {
        s.raw_app_ms == marker_raw_app_ms
            && s.app_ms == marker_app_ms
            && s.anchor_action_id == marker_anchor_action_id
    };
    if let Some(s) = samples
        .iter()
        .filter(matching)
        .find(|s| s.reel_ms == marker_reel_ms && s.seq >= marker_seq)
    {
        return Some(s.id);
    }
    if let Some(s) = samples
        .iter()
        .rev()
        .filter(matching)
        .find(|s| s.reel_ms == marker_reel_ms && s.seq < marker_seq)
    {
        return Some(s.id);
    }
    if let Some(s) = samples
        .iter()
        .filter(matching)
        .find(|s| s.seq >= marker_seq)
    {
        return Some(s.id);
    }
    samples
        .iter()
        .rev()
        .filter(matching)
        .find(|s| s.seq < marker_seq)
        .map(|s| s.id)
}

fn validate_watch_expectations(
    exp: &crate::model::MotionExpectations,
    selector: &str,
    reel_ms: u64,
    app_ms: u64,
) -> Result<(), ReelError> {
    if exp.min_changes == Some(0) {
        return Err(ReelError::recording_fault(RecordingFaultInfo {
            kind: "watch".to_string(),
            code: Some("ERR_NSH_REEL_WATCH_INVALID".to_string()),
            operation: Some("watch".to_string()),
            selector: Some(selector.to_string()),
            reel_ms: Some(reel_ms),
            app_ms: Some(app_ms),
            message: format!("watch({selector:?}): minChanges must be >= 1"),
        }));
    }
    if let Some(ratio) = exp.region_change_ratio
        && (!ratio.is_finite() || !(0.0..=1.0).contains(&ratio))
    {
        return Err(ReelError::recording_fault(RecordingFaultInfo {
            kind: "watch".to_string(),
            code: Some("ERR_NSH_REEL_WATCH_INVALID".to_string()),
            operation: Some("watch".to_string()),
            selector: Some(selector.to_string()),
            reel_ms: Some(reel_ms),
            app_ms: Some(app_ms),
            message: format!("watch({selector:?}): regionChangeRatio ({ratio}) must be in 0..=1"),
        }));
    }
    for (idx, cp) in exp.checkpoints.iter().enumerate() {
        if cp.at.trim().is_empty() {
            return Err(ReelError::recording_fault(RecordingFaultInfo {
                kind: "watch".to_string(),
                code: Some("ERR_NSH_REEL_INVALID_CHECKPOINT".to_string()),
                operation: Some("watch".to_string()),
                selector: Some(selector.to_string()),
                reel_ms: Some(reel_ms),
                app_ms: Some(app_ms),
                message: format!(
                    "watch({selector:?}): checkpoint #{idx} requires a non-empty 'at' marker name"
                ),
            }));
        }
        if cp.distinct_from.is_empty() || cp.distinct_from.iter().any(|t| t.trim().is_empty()) {
            return Err(ReelError::recording_fault(RecordingFaultInfo {
                kind: "watch".to_string(),
                code: Some("ERR_NSH_REEL_INVALID_CHECKPOINT".to_string()),
                operation: Some("watch".to_string()),
                selector: Some(selector.to_string()),
                reel_ms: Some(reel_ms),
                app_ms: Some(app_ms),
                message: format!(
                    "watch({selector:?}): checkpoint at {:?} requires a non-empty 'distinctFrom' list of targets",
                    cp.at
                ),
            }));
        }
        if let Some(delta) = cp.min_mean_delta
            && (!delta.is_finite() || !(0.0..=255.0).contains(&delta))
        {
            return Err(ReelError::recording_fault(RecordingFaultInfo {
                kind: "watch".to_string(),
                code: Some("ERR_NSH_REEL_INVALID_CHECKPOINT".to_string()),
                operation: Some("watch".to_string()),
                selector: Some(selector.to_string()),
                reel_ms: Some(reel_ms),
                app_ms: Some(app_ms),
                message: format!(
                    "watch({selector:?}): checkpoint at {:?} minMeanDelta ({delta}) must be in 0..=255",
                    cp.at
                ),
            }));
        }
        if let Some(ratio) = cp.min_changed_ratio
            && (!ratio.is_finite() || !(0.0..=1.0).contains(&ratio))
        {
            return Err(ReelError::recording_fault(RecordingFaultInfo {
                kind: "watch".to_string(),
                code: Some("ERR_NSH_REEL_INVALID_CHECKPOINT".to_string()),
                operation: Some("watch".to_string()),
                selector: Some(selector.to_string()),
                reel_ms: Some(reel_ms),
                app_ms: Some(app_ms),
                message: format!(
                    "watch({selector:?}): checkpoint at {:?} minChangedRatio ({ratio}) must be in 0..=1",
                    cp.at
                ),
            }));
        }
    }
    Ok(())
}

fn protocol_fault(code: &str, message: impl Into<String>) -> ReelError {
    ReelError::recording_fault(RecordingFaultInfo {
        kind: "protocol".to_string(),
        code: Some(code.to_string()),
        operation: Some("timeline".to_string()),
        selector: None,
        reel_ms: None,
        app_ms: None,
        message: message.into(),
    })
}
