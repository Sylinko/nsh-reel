//! Core data model, manifest schema, wire protocol events, and error types for `nsh-reel`.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

/// Minimum supported `take.json` manifest format version when reading saved Takes.
pub const MIN_SUPPORTED_TAKE_FORMAT_VERSION: u32 = 1;

/// Current `take.json` manifest format version written for newly recorded Takes.
///
/// Format history:
/// - `v1`: Original Take schema (legacy R1 without `seq`/marker `sample_id`, and R2 with `seq`).
/// - `v2`: Adds `SampleRecord::grid_start_num_ms` (separating exact grid frame start from
///   requested integer clock advance), optional `ReviewFinding::sample_id`, and nullable
///   `ReviewKeyFrame::frame_index` for inter-frame raw sample evidence cards.
/// - `v3`: Action links cannot cross another action. Tail stability includes inter-frame
///   samples and RGB means use an exact integer sum before division.
pub const TAKE_FORMAT_VERSION: u32 = 3;

/// Default output frames per second when not overridden.
pub const DEFAULT_FPS: u32 = 20;

/// Default wall-clock recording timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// Default per-channel RGB difference threshold (0..=255) for pixel change detection.
pub const DEFAULT_PIXEL_TOLERANCE: u8 = 2;

/// Default fraction of pixels in a watched region that must change to mark a frame changed.
pub const DEFAULT_REGION_CHANGE_RATIO: f64 = 0.005;

/// Default minimum mean RGB delta (0..=255) for checkpoint distinctness checks.
pub const DEFAULT_MIN_MEAN_DELTA: f64 = 6.0;

/// Default minimum fraction of changed pixels (0..=1) for checkpoint distinctness checks.
pub const DEFAULT_MIN_CHANGED_RATIO: f64 = 0.02;

/// Detailed context for an application `expect(...)` assertion failure.
#[derive(Debug)]
pub struct AssertionFailureInfo {
    pub message: String,
    pub matcher: Option<String>,
    pub expected: Option<String>,
    pub actual: Option<String>,
    pub reel_ms: Option<u64>,
    pub app_ms: Option<u64>,
}

/// Detailed context for a selector, watch, timeout, protocol, or host recording fault.
#[derive(Debug)]
pub struct RecordingFaultInfo {
    pub kind: String,
    pub code: Option<String>,
    pub operation: Option<String>,
    pub selector: Option<String>,
    pub reel_ms: Option<u64>,
    pub app_ms: Option<u64>,
    pub message: String,
}

/// Distinct error categories so application assertion failures, recording faults,
/// encoder failures, and output-collision/validation errors are clearly separated.
#[derive(Debug, Error)]
pub enum ReelError {
    /// Application-level `expect(...)` assertion failed inside the shot body.
    #[error("application assertion failure: {}", .0.message)]
    AssertionFailure(Box<AssertionFailureInfo>),

    /// Selector, watch, timeout, protocol, or NSH host failure during recording.
    #[error("recording fault ({}): {}", .0.kind, .0.message)]
    RecordingFault(Box<RecordingFaultInfo>),

    /// FFmpeg encoding or comparison output failed.
    /// When occurring during Stage 2 of `record`, `preserved_take` holds the valid Take path.
    #[error("encoder fault: {message}")]
    EncoderFault {
        message: String,
        preserved_take: Option<PathBuf>,
    },

    /// Refused to overwrite an existing output file or directory.
    #[error("output path already exists: {}", path.display())]
    OutputExists { path: PathBuf },

    /// Saved Take failed integrity validation (missing PNG, wrong size, incomplete run, etc.).
    #[error("invalid take: {0}")]
    InvalidTake(String),

    /// Two takes cannot be validly compared (anchor, timeline, fps, or size mismatch).
    #[error("compare alignment error: {0}")]
    CompareError(String),

    /// Invalid CLI arguments or configuration.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// Underlying filesystem or process I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl ReelError {
    pub fn assertion_failure(info: AssertionFailureInfo) -> Self {
        Self::AssertionFailure(Box::new(info))
    }

    pub fn recording_fault(info: RecordingFaultInfo) -> Self {
        Self::RecordingFault(Box::new(info))
    }

    /// Returns a stable machine-readable category tag for exit reporting and tests.
    pub fn category(&self) -> &'static str {
        match self {
            ReelError::AssertionFailure(_) => "assertion_failure",
            ReelError::RecordingFault(_) => "recording_fault",
            ReelError::EncoderFault { .. } => "encoder_fault",
            ReelError::OutputExists { .. } => "output_exists",
            ReelError::InvalidTake(_) => "invalid_take",
            ReelError::CompareError(_) => "compare_error",
            ReelError::InvalidInput(_) => "invalid_input",
            ReelError::Io(_) => "io_error",
        }
    }
}

/// Top-level persisted `take.json` manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TakeManifest {
    pub format_version: u32,
    pub complete: bool,
    pub shot: ShotInfo,
    pub environment: EnvironmentInfo,
    pub samples: Vec<SampleRecord>,
    pub frames: Vec<FrameRecord>,
    pub actions: Vec<ActionRecord>,
    pub markers: Vec<MarkerRecord>,
    pub regions: Vec<WatchedRegion>,
    pub review: TakeReview,
}

/// Metadata describing the shot script and canonical output timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShotInfo {
    pub name: String,
    pub script_file: String,
    pub entry: String,
    pub fps: u32,
    pub width_pt: f64,
    pub height_pt: f64,
    pub scripted_duration_ms: u64,
    pub encoded_duration_ms: f64,
    pub warmup_ms: u64,
    pub frame_count: usize,
}

/// Recording environment, NSH host provenance, and viewport-to-pixel geometry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentInfo {
    pub target: String,
    pub nsh_cli_path: String,
    pub nsh_version: String,
    pub nsh_host_path: Option<String>,
    pub nsh_host_sha256: Option<String>,
    pub nsh_host_source: String,
    pub nsh_runtime_env: Option<String>,
    pub reduced_motion: Option<bool>,
    pub color_scheme: Option<String>,
    pub font_scale: Option<f64>,
    pub ui_scale: Option<f64>,
    pub locale: Option<String>,
    pub viewport_pt: SizeF64,
    pub frame_px: SizeU32,
    pub scale_x: f64,
    pub scale_y: f64,
}

/// Floating-point 2D size in logical points.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SizeF64 {
    pub width: f64,
    pub height: f64,
}

/// Integer 2D size in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeU32 {
    pub width: u32,
    pub height: u32,
}

/// 2D point in logical points.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct PointF64 {
    pub x: f64,
    pub y: f64,
}

/// 2D point in physical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointI32 {
    pub x: i32,
    pub y: i32,
}

/// Floating-point rectangle in logical points.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RectF64 {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Physical pixel rectangle (`x, y` top-left origin; positive `width, height`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Logical bounds reported by `app.layout(selector)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LogicalBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub clipped: bool,
}

impl LogicalBounds {
    pub fn as_rect(&self) -> RectF64 {
        RectF64 {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

/// Optional inward inset applied to a watched region's logical bounds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct RegionInset {
    #[serde(default)]
    pub top: f64,
    #[serde(default)]
    pub right: f64,
    #[serde(default)]
    pub bottom: f64,
    #[serde(default)]
    pub left: f64,
}

/// Kind of raw PNG screenshot capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SampleKind {
    /// Sample taken on an output timeline grid point inside `capture`.
    Grid,
    /// Single capture taken at the start of a `hold` segment and reused across its frames.
    Hold,
    /// Extra capture inside `capture(..., { samples })` that does not emit an output frame.
    Extra,
}

impl SampleKind {
    /// Stable lowercase sample kind label used in contact sheets and CLI review output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Grid => "grid",
            Self::Hold => "hold",
            Self::Extra => "extra",
        }
    }
}

/// One raw PNG file captured during recording.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleRecord {
    pub id: usize,
    #[serde(default)]
    pub seq: u64,
    pub rel_path: String,
    pub order: usize,
    pub kind: SampleKind,
    pub raw_app_ms: u64,
    pub app_ms: u64,
    pub reel_ms: u64,
    /// For `SampleKind::Grid`, exact rational grid frame start numerator (`frame_index * 1000`),
    /// where exact grid position is `grid_start_num_ms / fps` ms, kept distinct from the integer
    /// clock advance `reel_ms = floor(grid_start_num_ms / fps)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_start_num_ms: Option<u64>,
    pub anchor_action_id: Option<usize>,
    pub since_anchor_ms: Option<i64>,
    pub sha256: String,
    pub same_pixels_as_prev_sample: bool,
}

/// One output frame on the fixed-fps timeline (`0..frame_count`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameRecord {
    pub index: usize,
    /// Floating-point start time in milliseconds (`index * 1000.0 / fps`).
    pub start_ms: f64,
    /// Exact integer numerator in milliseconds (`index * 1000`), where exact start is `start_num_ms / fps` ms.
    pub start_num_ms: u64,
    pub sample_id: usize,
    pub reused_sample: bool,
    pub pixels_changed: bool,
    pub app_ms: u64,
    pub since_last_action_ms: Option<i64>,
}

/// One verified user interaction executed against the app.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionRecord {
    pub id: usize,
    #[serde(default)]
    pub seq: u64,
    pub kind: String,
    pub selector: String,
    pub raw_app_ms: u64,
    pub app_ms: u64,
    pub reel_ms: u64,
    pub frame_index: Option<usize>,
    pub pre_sample_id: Option<usize>,
    pub post_sample_id: Option<usize>,
    pub logical_bounds: RectF64,
    pub pixel_bounds: PixelRect,
    pub click_logical: PointF64,
    pub click_pixel: PointI32,
}

/// One named authored boundary marker (`shot.mark(name)`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkerRecord {
    pub name: String,
    #[serde(default)]
    pub seq: u64,
    pub raw_app_ms: u64,
    pub app_ms: u64,
    pub reel_ms: u64,
    #[serde(default)]
    pub anchor_action_id: Option<usize>,
    #[serde(default)]
    pub since_anchor_ms: Option<i64>,
    #[serde(default)]
    pub sample_id: Option<usize>,
    pub frame_index: Option<usize>,
}

/// Declarative distinctness check between a marker sample and one or more reference targets.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DistinctCheckpoint {
    pub at: String,
    pub distinct_from: Vec<String>,
    #[serde(default)]
    pub min_mean_delta: Option<f64>,
    #[serde(default)]
    pub min_changed_ratio: Option<f64>,
}

/// Optional motion requirements declared on a watched region.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MotionExpectations {
    #[serde(default)]
    pub must_change: Option<bool>,
    #[serde(default)]
    pub min_changes: Option<usize>,
    #[serde(default)]
    pub max_stall_ms: Option<u64>,
    #[serde(default)]
    pub settle_tail_ms: Option<u64>,
    #[serde(default)]
    pub pixel_tolerance: Option<u8>,
    #[serde(default)]
    pub region_change_ratio: Option<f64>,
    #[serde(default)]
    pub checkpoints: Vec<DistinctCheckpoint>,
}

impl MotionExpectations {
    /// Returns true if at least one declarative motion requirement/assertion is active.
    pub fn has_requirements(&self) -> bool {
        self.must_change == Some(true)
            || self.min_changes.is_some()
            || self.max_stall_ms.is_some()
            || self.settle_tail_ms.is_some()
            || !self.checkpoints.is_empty()
    }

    /// Returns true if any metric configuration (`pixel_tolerance`, `region_change_ratio`)
    /// or declarative requirement is specified on this watched region.
    pub fn has_any_setting(&self) -> bool {
        self.has_requirements()
            || self.pixel_tolerance.is_some()
            || self.region_change_ratio.is_some()
    }
}

/// Frame metrics use non-reused output frames. Tail metrics use every raw sample.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegionMetrics {
    pub changed_frames: Vec<usize>,
    pub first_change_frame: Option<usize>,
    pub last_change_frame: Option<usize>,
    pub max_stall_frames: usize,
    pub max_stall_ms: u64,
    pub real_tail_unchanged_samples: usize,
    pub real_tail_unchanged_ms: u64,
}

/// One watched UI region tracked across raw frames.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchedRegion {
    pub name: String,
    pub selector: String,
    pub reel_ms: u64,
    pub logical_bounds: LogicalBounds,
    pub inset: RegionInset,
    pub pixel_bounds: PixelRect,
    pub expectations: Option<MotionExpectations>,
    pub metrics: RegionMetrics,
}

/// Overall motion review verdict for a Take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewStatus {
    /// No watched region declared motion expectations.
    NotChecked,
    /// All declared expectations passed with complete evidence.
    Passed,
    /// One or more declared expectations failed or lacked required evidence.
    NeedsReview,
}

impl fmt::Display for ReviewStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReviewStatus::NotChecked => write!(f, "NotChecked"),
            ReviewStatus::Passed => write!(f, "Passed"),
            ReviewStatus::NeedsReview => write!(f, "NeedsReview"),
        }
    }
}

/// One evaluated motion check with observed and expected values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewCheck {
    pub region: String,
    pub kind: String,
    pub passed: bool,
    pub summary: String,
    pub observed: serde_json::Value,
    pub expected: serde_json::Value,
}

/// One actionable review finding explaining why a Take needs review.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewFinding {
    pub region: String,
    pub kind: String,
    pub message: String,
    pub frame_index: Option<usize>,
    /// Exact raw sample ID associated with this finding (including inter-frame extra samples
    /// where `frame_index` is `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_id: Option<usize>,
    pub observed: serde_json::Value,
    pub expected: serde_json::Value,
}

/// One key frame (or inter-frame raw sample) selected for the `review.png` contact sheet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewKeyFrame {
    /// Output frame index when representing an output frame, or `None` when representing
    /// an inter-frame raw sample (such as an extra sample) with no output frame of its own.
    #[serde(default)]
    pub frame_index: Option<usize>,
    pub sample_id: usize,
    pub reel_ms: f64,
    pub app_ms: u64,
    pub since_last_action_ms: Option<i64>,
    pub caption: String,
    pub region: Option<String>,
}

/// Persisted review result inside `take.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TakeReview {
    pub status: ReviewStatus,
    pub checks: Vec<ReviewCheck>,
    pub findings: Vec<ReviewFinding>,
    pub key_frames: Vec<ReviewKeyFrame>,
}

// ---------------------------------------------------------------------------
// Wire protocol events emitted on stderr by the TypeScript runtime
// ---------------------------------------------------------------------------

/// Segment kind reported by `segment` wire events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SegmentKind {
    Hold,
    Capture,
}

/// Single sample point inside a `segment` wire event.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireSegmentPoint {
    #[serde(deserialize_with = "de_rounded_u64")]
    pub offset_ms: u64,
    pub sample_id: usize,
    pub kind: SampleKind,
    #[serde(default)]
    pub frame_indices: Vec<usize>,
}

/// Envelope for every JSON line framed with
/// `__NSH_REEL_EVT_<runId>__<JSON>__END_NSH_REEL_EVT__`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireEvent {
    pub seq: u64,
    #[serde(flatten)]
    pub payload: WireEventPayload,
}

/// Discriminated union of all wire protocol event payloads (matching `ts/index.ts`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireEventPayload {
    #[serde(rename_all = "camelCase")]
    RunStart {
        shot_name: String,
        entry: String,
        fps: u32,
        requested_viewport: SizeF64,
        #[serde(default)]
        reduced_motion: Option<bool>,
        #[serde(default)]
        color_scheme: Option<String>,
        #[serde(default)]
        font_scale: Option<f64>,
        #[serde(default)]
        ui_scale: Option<f64>,
        #[serde(default)]
        locale: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Viewport {
        logical_width: f64,
        logical_height: f64,
        #[serde(default)]
        scale_factor: Option<f64>,
    },
    #[serde(rename_all = "camelCase")]
    Advance {
        #[serde(deserialize_with = "de_rounded_u64")]
        duration_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        raw_app_start_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        raw_app_end_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        reel_ms: u64,
        #[serde(default)]
        is_warmup: bool,
    },
    #[serde(rename_all = "camelCase")]
    Watch {
        name: String,
        selector: String,
        #[serde(deserialize_with = "de_rounded_u64")]
        raw_app_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        app_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        reel_ms: u64,
        logical_bounds: LogicalBounds,
        #[serde(default)]
        inset: Option<RegionInset>,
        #[serde(default)]
        expectations: Option<MotionExpectations>,
    },
    #[serde(rename_all = "camelCase")]
    Action {
        action_id: usize,
        kind: String,
        selector: String,
        #[serde(deserialize_with = "de_rounded_u64")]
        raw_app_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        app_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        reel_ms: u64,
        logical_bounds: RectF64,
        click_logical: PointF64,
    },
    #[serde(rename_all = "camelCase")]
    Mark {
        name: String,
        #[serde(deserialize_with = "de_rounded_u64")]
        raw_app_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        app_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        reel_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    Sample {
        sample_id: usize,
        rel_path: String,
        kind: SampleKind,
        #[serde(deserialize_with = "de_rounded_u64")]
        raw_app_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        app_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        reel_ms: u64,
        #[serde(default)]
        anchor_action_id: Option<usize>,
        #[serde(default, deserialize_with = "de_opt_rounded_i64")]
        since_anchor_ms: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    Segment {
        kind: SegmentKind,
        #[serde(deserialize_with = "de_rounded_u64")]
        duration_ms: u64,
        #[serde(default, deserialize_with = "de_vec_rounded_u64")]
        extra_samples_ms: Vec<u64>,
        #[serde(deserialize_with = "de_rounded_u64")]
        reel_start_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        reel_end_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        raw_app_start_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        raw_app_end_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        app_start_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        app_end_ms: u64,
        #[serde(default)]
        points: Vec<WireSegmentPoint>,
    },
    #[serde(rename_all = "camelCase")]
    Error {
        category: String,
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        operation: Option<String>,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default, deserialize_with = "de_opt_rounded_u64")]
        raw_app_ms: Option<u64>,
        #[serde(default, deserialize_with = "de_opt_rounded_u64")]
        app_ms: Option<u64>,
        #[serde(default, deserialize_with = "de_opt_rounded_u64")]
        reel_ms: Option<u64>,
        message: String,
    },
    #[serde(rename_all = "camelCase")]
    RunComplete {
        total_samples: usize,
        #[serde(deserialize_with = "de_rounded_u64")]
        reel_duration_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        raw_app_duration_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        warmup_ms: u64,
        #[serde(deserialize_with = "de_rounded_u64")]
        app_duration_ms: u64,
    },
}

/// Extracts all framed wire protocol events for `run_id` from a stderr stream,
/// ignoring interleaved application logs and verifying strictly sequential `seq`.
pub fn extract_wire_events(stderr: &str, run_id: &str) -> Result<Vec<WireEvent>, ReelError> {
    let prefix = format!("__NSH_REEL_EVT_{run_id}__");
    let suffix = "__END_NSH_REEL_EVT__";
    let mut events = Vec::new();
    let mut expected_seq: u64 = 0;

    for (line_idx, line) in stderr.lines().enumerate() {
        let mut cursor = line;
        while let Some(start) = cursor.find(&prefix) {
            let after_prefix = &cursor[start + prefix.len()..];
            let Some(end) = after_prefix.find(suffix) else {
                return Err(ReelError::recording_fault(RecordingFaultInfo {
                    kind: "protocol".to_string(),
                    code: Some("ERR_NSH_REEL_PROTOCOL_TRUNCATED".to_string()),
                    operation: Some("extract_wire_events".to_string()),
                    selector: None,
                    reel_ms: None,
                    app_ms: None,
                    message: format!(
                        "unterminated event frame on stderr line {} for run_id={run_id}",
                        line_idx + 1
                    ),
                }));
            };
            let json_payload = &after_prefix[..end];
            let event: WireEvent = serde_json::from_str(json_payload).map_err(|err| {
                ReelError::recording_fault(RecordingFaultInfo {
                    kind: "protocol".to_string(),
                    code: Some("ERR_NSH_REEL_PROTOCOL_JSON".to_string()),
                    operation: Some("extract_wire_events".to_string()),
                    selector: None,
                    reel_ms: None,
                    app_ms: None,
                    message: format!(
                        "failed to parse wire event JSON on stderr line {}: {err}",
                        line_idx + 1
                    ),
                })
            })?;

            if event.seq != expected_seq {
                return Err(ReelError::recording_fault(RecordingFaultInfo {
                    kind: "protocol".to_string(),
                    code: Some("ERR_NSH_REEL_PROTOCOL_SEQUENCE".to_string()),
                    operation: Some("extract_wire_events".to_string()),
                    selector: None,
                    reel_ms: None,
                    app_ms: None,
                    message: format!(
                        "out-of-order or missing wire event sequence: expected seq {expected_seq}, got {}",
                        event.seq
                    ),
                }));
            }
            expected_seq += 1;
            events.push(event);
            cursor = &after_prefix[end + suffix.len()..];
        }
    }

    Ok(events)
}

/// Deserializes a non-negative integer or finite float (rounded to nearest `u64`).
fn de_rounded_u64<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    parse_rounded_u64(&val).map_err(serde::de::Error::custom)
}

fn de_opt_rounded_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    match val {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => parse_rounded_u64(&v)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

fn de_opt_rounded_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    match val {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => parse_rounded_i64(&v)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

fn de_vec_rounded_u64<'de, D>(deserializer: D) -> Result<Vec<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let vals = Vec::<serde_json::Value>::deserialize(deserializer)?;
    vals.iter()
        .map(parse_rounded_u64)
        .collect::<Result<Vec<_>, _>>()
        .map_err(serde::de::Error::custom)
}

fn parse_rounded_u64(val: &serde_json::Value) -> Result<u64, String> {
    if let Some(u) = val.as_u64() {
        return Ok(u);
    }
    if let Some(i) = val.as_i64() {
        return u64::try_from(i).map_err(|_| format!("expected non-negative integer ms, got {i}"));
    }
    if let Some(f) = val.as_f64() {
        if !f.is_finite() || f < 0.0 || f.fract() != 0.0 || f > (u64::MAX as f64) {
            return Err(format!(
                "expected non-negative integer ms without fractional part, got {f}"
            ));
        }
        return Ok(f as u64);
    }
    Err(format!("expected integer ms, got {val}"))
}

fn parse_rounded_i64(val: &serde_json::Value) -> Result<i64, String> {
    if let Some(i) = val.as_i64() {
        return Ok(i);
    }
    if let Some(u) = val.as_u64() {
        return i64::try_from(u).map_err(|_| format!("ms overflow: {u}"));
    }
    if let Some(f) = val.as_f64() {
        if !f.is_finite() || f.fract() != 0.0 || f < (i64::MIN as f64) || f > (i64::MAX as f64) {
            return Err(format!(
                "expected integer ms without fractional part, got {f}"
            ));
        }
        return Ok(f as i64);
    }
    Err(format!("expected integer ms, got {val}"))
}
