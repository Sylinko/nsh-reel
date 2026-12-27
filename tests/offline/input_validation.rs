use super::*;
use nsh_reel::recorder::{RecordOptions, RecordOverrides, record_shot};

fn pressed_take(dir: &Path, fps: u32) {
    let mut shot = SyntheticShotBuilder::new("Switch", fps, 64.0, 48.0, 64, 48, None);
    let bounds = RectF64 {
        x: 8.0,
        y: 8.0,
        width: 32.0,
        height: 24.0,
    };
    shot.watch("switch", "id:switch", bounds, None, None);
    shot.hold_with(50, |_, _| {
        RgbaImage::from_pixel(64, 48, Rgba([0, 0, 0, 255]))
    });
    shot.press("id:switch", bounds);
    shot.hold_with(50, |_, _| RgbaImage::from_pixel(64, 48, Rgba([255; 4])));
    shot.publish_no_video(dir);
}

#[test]
fn gif_cannot_preserve_120_fps_in_either_encoder_path() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("take");
    pressed_take(&dir, 120);
    let gif = tmp.path().join("out/fast.gif");
    for result in [
        export_take(&dir, &gif, &ExportOptions::default()),
        compare_takes(&dir, &dir, &gif, &CompareOptions::default()),
    ] {
        assert!(matches!(result, Err(ReelError::InvalidInput(msg))
            if msg.contains("120") && msg.contains("MP4")));
    }
    assert!(!gif.parent().unwrap().exists());

    let mp4 = tmp.path().join("out/fast.mp4");
    export_take(&dir, &mp4, &ExportOptions::default()).unwrap();
    assert_eq!(ffprobe_summary(&mp4)["streams"][0]["r_frame_rate"], "120/1");
}

#[test]
fn region_requires_closeup_and_100_fps_gif_is_allowed() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("take");
    pressed_take(&dir, 100);
    let gif = tmp.path().join("switch.gif");
    let mut options = ExportOptions {
        region: Some("switch".into()),
        ..Default::default()
    };
    assert!(matches!(export_take(&dir, &gif, &options),
        Err(ReelError::InvalidInput(msg)) if msg.contains("--closeup")));
    options.closeup = true;
    let report = export_take(&dir, &gif, &options).unwrap();
    assert_eq!((report.width, report.height), (32, 24));
}

#[test]
fn invalid_scale_overrides_are_rejected_before_recording() {
    for (font_scale, ui_scale, flag) in [
        (Some(f64::INFINITY), None, "--font-scale"),
        (Some(0.0), None, "--font-scale"),
        (None, Some(f64::NAN), "--ui-scale"),
        (None, Some(0.49), "--ui-scale"),
        (None, Some(3.01), "--ui-scale"),
    ] {
        let options = RecordOptions {
            overrides: RecordOverrides {
                font_scale,
                ui_scale,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(record_shot(&options),
            Err(ReelError::InvalidInput(msg)) if msg.contains(flag)));
    }
}
