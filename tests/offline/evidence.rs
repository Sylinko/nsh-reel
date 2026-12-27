use super::*;
use nsh_reel::ffmpeg::validate_compare_alignment;
use nsh_reel::review::{evaluate_take, validate_take_integrity};

const BOUNDS: RectF64 = RectF64 {
    x: 0.0,
    y: 0.0,
    width: 100.0,
    height: 100.0,
};

fn panel(expectations: MotionExpectations) -> SyntheticShotBuilder {
    let mut shot = SyntheticShotBuilder::new("Panel", 20, 100.0, 100.0, 100, 100, None);
    shot.watch("panel", "id:panel", BOUNDS, None, Some(expectations));
    shot
}

fn distinct(at: &str, target: &str) -> DistinctCheckpoint {
    DistinctCheckpoint {
        at: at.into(),
        distinct_from: vec![target.into()],
        min_mean_delta: None,
        min_changed_ratio: None,
    }
}

fn gray(level: u8) -> RgbaImage {
    RgbaImage::from_pixel(100, 100, Rgba([level, level, level, 255]))
}

#[test]
fn adjacent_actions_cannot_borrow_another_actions_samples_or_comparison_frame() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("adjacent");
    let mut shot = panel(MotionExpectations {
        checkpoints: vec![
            distinct("frame:start", "after:id:a"),
            distinct("frame:end", "before:id:b"),
        ],
        ..Default::default()
    });
    shot.hold_with(50, |_, _| gray(0));
    shot.press("id:a", BOUNDS);
    shot.press("id:b", BOUNDS);
    shot.hold_with(50, |_, _| gray(255));
    let mut m = shot.publish_no_video(&dir).manifest;
    assert_eq!(m.format_version, 3);
    assert_eq!(m.actions[0].post_sample_id, None);
    assert_eq!(m.actions[0].frame_index, None);
    assert_eq!(m.actions[1].pre_sample_id, None);
    assert_eq!(m.actions[1].frame_index, Some(1));
    assert!(validate_compare_alignment(&m, &m, Some("id:a")).is_err());
    assert!(validate_compare_alignment(&m, &m, Some("id:b")).is_ok());
    assert_eq!(m.review.status, ReviewStatus::NeedsReview);
    assert_eq!(m.review.findings.len(), 2);
    assert!(
        m.review
            .findings
            .iter()
            .all(|f| f.kind == "missing_evidence")
    );
    assert!(!m.review.key_frames[0].caption.contains("Pre-press"));

    // The v2 writer took the first/last sample on either side, crossing other presses.
    m.actions[0].post_sample_id = Some(1);
    m.actions[0].frame_index = Some(1);
    m.actions[1].pre_sample_id = Some(0);
    assert!(validate_take_integrity(&dir, &m).is_err());
    m.format_version = 2;
    evaluate_take(&dir, &mut m).unwrap();
    assert_eq!(m.review.status, ReviewStatus::Passed);
    let path = dir.join("take.json");
    let original = serde_json::to_vec(&m).unwrap();
    std::fs::write(&path, &original).unwrap();
    let loaded = Take::load(&dir).unwrap().manifest;
    assert_eq!(loaded.review.status, ReviewStatus::NeedsReview);
    assert!(validate_compare_alignment(&loaded, &loaded, Some("id:a")).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);

    // Even a change towards the correct verdict cannot bypass v2 integrity checks.
    m.review.status = ReviewStatus::NeedsReview;
    std::fs::write(&path, serde_json::to_vec(&m).unwrap()).unwrap();
    assert!(matches!(Take::load(&dir), Err(ReelError::InvalidTake(_))));
}

#[test]
fn inter_frame_action_sample_is_evidence_but_not_a_later_actions_frame() {
    let tmp = TempDir::new().unwrap();
    let mut shot = panel(MotionExpectations {
        checkpoints: vec![distinct("frame:start", "after:id:a")],
        ..Default::default()
    });
    shot.hold_with(10, |_, _| gray(0));
    shot.press("id:a", BOUNDS);
    shot.capture_with(10, &[0], |_, _| gray(128));
    shot.press("id:b", BOUNDS);
    shot.hold_with(80, |_, _| gray(255));
    let m = shot
        .publish_no_video(&tmp.path().join("sample-only"))
        .manifest;
    assert_eq!(m.actions[0].post_sample_id, Some(1));
    assert_eq!(m.actions[0].frame_index, None);
    assert_eq!(m.actions[1].pre_sample_id, Some(1));
    assert_eq!(m.review.status, ReviewStatus::Passed);
    assert_eq!(m.review.checks[0].observed["target_sample_id"], 1);
    assert!(
        m.review
            .key_frames
            .iter()
            .any(|k| k.sample_id == 1 && k.caption.contains("Pre-press"))
    );
}

#[test]
fn inter_frame_flash_restarts_settling_without_changing_video_frame_counts() {
    let tmp = TempDir::new().unwrap();
    for (duration, expected_ms) in [(150, 0), (250, 100)] {
        let mut shot = panel(MotionExpectations {
            settle_tail_ms: Some(100),
            ..Default::default()
        });
        shot.hold_with(50, |_, _| gray(0));
        shot.press("id:toggle", BOUNDS);
        shot.capture_with(duration, &[75], |ms, _| {
            gray(if ms == 75 { 0 } else { 255 })
        });
        let dir = tmp.path().join(format!("flash-{duration}"));
        let m = shot.publish_no_video(&dir).manifest;
        let metrics = &m.regions[0].metrics;
        assert_eq!(metrics.changed_frames, [1]);
        assert_eq!(metrics.real_tail_unchanged_ms, expected_ms);
        assert_eq!(m.review.checks[0].observed["last_change_sample_id"], 4);
        if duration == 150 {
            assert_eq!(m.review.status, ReviewStatus::NeedsReview);
            assert!(
                m.review
                    .key_frames
                    .iter()
                    .any(|k| k.sample_id == 3 && k.frame_index.is_none())
            );
            let mut old = m;
            old.format_version = 2;
            evaluate_take(&dir, &mut old).unwrap();
            assert_eq!(old.review.status, ReviewStatus::Passed);
            std::fs::write(dir.join("take.json"), serde_json::to_vec(&old).unwrap()).unwrap();
            assert_eq!(
                Take::load(dir).unwrap().manifest.review.status,
                ReviewStatus::NeedsReview
            );
        } else {
            assert_eq!(m.review.status, ReviewStatus::Passed);
        }
    }
}

#[test]
fn threshold_mean_is_independent_of_pixel_order_and_is_not_rounded_for_comparison() {
    let tmp = TempDir::new().unwrap();
    // Per-pixel sums of 19 and 17 average exactly 6 per channel.
    for (name, flip, below) in [
        ("top", false, false),
        ("bottom", true, false),
        ("below", false, true),
    ] {
        let mut shot = panel(MotionExpectations {
            checkpoints: vec![distinct("frame:end", "frame:start")],
            ..Default::default()
        });
        shot.hold_with(50, |_, _| gray(0));
        shot.hold_with(50, |_, _| {
            RgbaImage::from_fn(100, 100, |x, y| {
                let red = if (y < 50) ^ flip { 7 } else { 5 };
                Rgba([red, 6, if below && x == 0 && y == 0 { 5 } else { 6 }, 255])
            })
        });
        let m = shot.publish_no_video(&tmp.path().join(name)).manifest;
        let check = &m.review.checks[0];
        assert_eq!(check.observed["mean_rgb_delta"], 6.0);
        assert_eq!(check.passed, !below);
    }
}
