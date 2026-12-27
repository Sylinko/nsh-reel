use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use nsh_reel::ffmpeg::{CompareOptions, ExportOptions, compare_takes, export_take};
use nsh_reel::model::{DEFAULT_FPS, DEFAULT_TIMEOUT_MS, ReelError, ReviewStatus};
use nsh_reel::recorder::{RecordOptions, RecordOverrides, record_shot};
use nsh_reel::review::Take;

#[derive(Debug, Parser)]
#[command(
    name = "nsh-reel",
    version,
    about = "Record, review, compare, and export deterministic Native Shell (NSH) UI interactions"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Record a TypeScript shot against a real Native Shell Windows host.
    Record {
        /// Path to the `.reel.ts` shot script.
        script: PathBuf,
        /// Destination directory for the Take (must not already exist).
        #[arg(long)]
        out: PathBuf,
        /// Output frame rate (1–1000 fps; GIF export supports up to 100 fps).
        #[arg(long, default_value_t = DEFAULT_FPS)]
        fps: u32,
        /// Path or executable name of the `nsh` CLI to invoke.
        #[arg(long, default_value = "nsh")]
        nsh: String,
        /// Explicit NSH_RUNTIME directory override.
        #[arg(long)]
        nsh_runtime: Option<PathBuf>,
        /// Path or executable name of FFmpeg.
        #[arg(long, default_value = "ffmpeg")]
        ffmpeg: String,
        /// Wall-clock timeout for `nsh test` in milliseconds.
        #[arg(long, default_value_t = DEFAULT_TIMEOUT_MS)]
        timeout_ms: u64,
        /// Override `reducedMotion` (`true` or `false`).
        #[arg(long)]
        reduced_motion: Option<bool>,
        /// Override `colorScheme` (`light` or `dark`).
        #[arg(long)]
        color_scheme: Option<String>,
        /// Override `locale` (e.g. `en-US`, `zh-CN`).
        #[arg(long)]
        locale: Option<String>,
        /// Override `fontScale` (positive).
        #[arg(long)]
        font_scale: Option<f64>,
        /// Override `uiScale` (0.5 to 3).
        #[arg(long)]
        ui_scale: Option<f64>,
        /// Publish the Take and review.png without running Stage 2 MP4 encoding.
        #[arg(long)]
        no_video: bool,
    },

    /// Inspect a saved Take offline without launching Native Shell or modifying the Take.
    Review {
        /// Path to the saved Take directory.
        take_dir: PathBuf,
        /// Optional path to render a fresh review contact sheet PNG (must not exist).
        #[arg(long)]
        sheet: Option<PathBuf>,
        /// Print machine-readable review summary JSON to stdout.
        #[arg(long)]
        json: bool,
    },

    /// Align two saved Takes on a shared interaction anchor and render a side-by-side comparison.
    Compare {
        /// Path to the `Before` Take directory.
        before_dir: PathBuf,
        /// Path to the `After` Take directory.
        after_dir: PathBuf,
        /// Destination `.mp4` or `.gif` path (must not already exist).
        #[arg(long)]
        out: PathBuf,
        /// Selector of the interaction anchor to align on (defaults to unique `press` action).
        #[arg(long)]
        anchor: Option<String>,
        /// Header label for the left panel.
        #[arg(long, default_value = "Before")]
        before_label: String,
        /// Header label for the right panel.
        #[arg(long, default_value = "After")]
        after_label: String,
        /// Overlay schematic click halos and semantic callout badges on both panels.
        #[arg(long)]
        annotate: bool,
        /// Path or executable name of FFmpeg.
        #[arg(long, default_value = "ffmpeg")]
        ffmpeg: String,
    },

    /// Export a saved Take offline to MP4 or GIF, with optional annotations or watched-region closeup.
    Export {
        /// Path to the saved Take directory.
        take_dir: PathBuf,
        /// Destination `.mp4` or `.gif` path (must not already exist).
        #[arg(long)]
        out: PathBuf,
        /// Overlay schematic click halo and semantic callout badges (source PNGs remain untouched).
        #[arg(long)]
        annotate: bool,
        /// Crop the export to a watched region's pixel bounds.
        #[arg(long)]
        closeup: bool,
        /// Choose the watched region to crop by name or selector.
        #[arg(long, requires = "closeup")]
        region: Option<String>,
        /// Path or executable name of FFmpeg.
        #[arg(long, default_value = "ffmpeg")]
        ffmpeg: String,
    },

    /// Write TypeScript declarations for defineShot in a Native Shell app.
    Types {
        /// Declaration file to create (must not already exist).
        #[arg(long, default_value = "nsh-reel.d.ts")]
        out: PathBuf,
    },
}

fn main() -> ExitCode {
    nsh_reel::win32::install_ctrl_handler();
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            print_error(&err);
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), ReelError> {
    match cli.command {
        Commands::Types { out } => {
            let mut file = match std::fs::File::create_new(&out) {
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(ReelError::OutputExists { path: out });
                }
                result => result?,
            };
            file.write_all(include_bytes!("../ts/global.d.ts"))?;
            println!("Wrote {}", out.display());
            Ok(())
        }
        Commands::Record {
            script,
            out,
            fps,
            nsh,
            nsh_runtime,
            ffmpeg,
            timeout_ms,
            reduced_motion,
            color_scheme,
            locale,
            font_scale,
            ui_scale,
            no_video,
        } => {
            let opts = RecordOptions {
                script_path: script,
                out_dir: out,
                fps,
                nsh_bin: nsh,
                nsh_runtime,
                ffmpeg_bin: ffmpeg,
                timeout_ms,
                overrides: RecordOverrides {
                    reduced_motion,
                    color_scheme,
                    locale,
                    font_scale,
                    ui_scale,
                },
                no_video,
            };
            let outcome = record_shot(&opts)?;
            let m = &outcome.take.manifest;
            println!(
                "Recorded '{}' -> {} ({} frames, {} fps, scripted {} ms / encoded {:.0} ms, wall {} ms)",
                m.shot.name,
                outcome.take.dir.display(),
                m.shot.frame_count,
                m.shot.fps,
                m.shot.scripted_duration_ms,
                m.shot.encoded_duration_ms,
                outcome.elapsed_ms
            );
            println!(
                "  NSH: {} ({}) | host: {} [{}]",
                m.environment.nsh_version,
                m.environment.nsh_cli_path,
                m.environment
                    .nsh_host_path
                    .as_deref()
                    .unwrap_or("<unknown>"),
                m.environment.nsh_host_source
            );
            println!("  Review sheet: {}", outcome.review_sheet_path.display());
            if let Some(ref vid) = outcome.video {
                println!(
                    "  Video: {} ({}x{} px, {} frames @ {} fps)",
                    vid.out_path.display(),
                    vid.width,
                    vid.height,
                    vid.frame_count,
                    vid.fps
                );
            }
            print_review_summary(&outcome.take);
            Ok(())
        }
        Commands::Review {
            take_dir,
            sheet,
            json,
        } => {
            let take = Take::load(&take_dir)?;
            if let Some(sheet_path) = sheet {
                take.render_review_sheet(&sheet_path)?;
                if !json {
                    println!("Rendered review contact sheet: {}", sheet_path.display());
                }
            }
            if json {
                let payload = serde_json::json!({
                    "take_dir": take.dir,
                    "shot": take.manifest.shot,
                    "environment": take.manifest.environment,
                    "review": take.manifest.review,
                    "regions": take.manifest.regions,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).expect("review JSON serializes")
                );
            } else {
                print_review_details(&take);
            }
            Ok(())
        }
        Commands::Compare {
            before_dir,
            after_dir,
            out,
            anchor,
            before_label,
            after_label,
            annotate,
            ffmpeg,
        } => {
            let opts = CompareOptions {
                ffmpeg_bin: ffmpeg,
                anchor,
                before_label,
                after_label,
                annotate,
            };
            let report = compare_takes(&before_dir, &after_dir, &out, &opts)?;
            println!(
                "Compared {} vs {} -> {} ({}x{} px, {} frames @ {} fps)",
                before_dir.display(),
                after_dir.display(),
                report.out_path.display(),
                report.width,
                report.height,
                report.frame_count,
                report.fps
            );
            Ok(())
        }
        Commands::Export {
            take_dir,
            out,
            annotate,
            closeup,
            region,
            ffmpeg,
        } => {
            let opts = ExportOptions {
                ffmpeg_bin: ffmpeg,
                annotate,
                closeup,
                region,
            };
            let report = export_take(&take_dir, &out, &opts)?;
            println!(
                "Exported {} -> {} ({}x{} px, {} frames @ {} fps)",
                take_dir.display(),
                report.out_path.display(),
                report.width,
                report.height,
                report.frame_count,
                report.fps
            );
            Ok(())
        }
    }
}

fn print_review_summary(take: &Take) {
    let rev = &take.manifest.review;
    println!("  Review status: {}", rev.status);
    if rev.status == ReviewStatus::NeedsReview {
        for finding in &rev.findings {
            let loc_part = match (finding.frame_index, finding.sample_id) {
                (Some(f), _) => format!(" (frame #{f})"),
                (None, Some(s)) => format!(" (sample #{s})"),
                (None, None) => String::new(),
            };
            println!(
                "    - [{}] {}{}: {}",
                finding.kind, finding.region, loc_part, finding.message
            );
        }
    }
}

fn print_review_details(take: &Take) {
    let m = &take.manifest;
    println!("Shot: {} ({})", m.shot.name, m.shot.entry);
    println!(
        "Timeline: {} frames @ {} fps (scripted {} ms, encoded {:.0} ms, warmup {} ms)",
        m.shot.frame_count,
        m.shot.fps,
        m.shot.scripted_duration_ms,
        m.shot.encoded_duration_ms,
        m.shot.warmup_ms
    );
    println!(
        "Viewport: {:.0}x{:.0} pt -> {}x{} px (scale {:.3}x, {:.3}x)",
        m.environment.viewport_pt.width,
        m.environment.viewport_pt.height,
        m.environment.frame_px.width,
        m.environment.frame_px.height,
        m.environment.scale_x,
        m.environment.scale_y
    );
    println!(
        "Environment: target={} | {} | host={} ({}) | reducedMotion={:?}",
        m.environment.target,
        m.environment.nsh_version,
        m.environment
            .nsh_host_path
            .as_deref()
            .unwrap_or("<unknown>"),
        m.environment.nsh_host_source,
        m.environment.reduced_motion
    );
    println!("Review status: {}", m.review.status);

    if !m.regions.is_empty() {
        println!("Watched regions:");
        for r in &m.regions {
            println!(
                "  - {} ({}) px=({},{},{}x{}): changed={} frames, first={:?}, last={:?}, max_stall={}ms ({}f), real_tail={}ms ({} samples)",
                r.name,
                r.selector,
                r.pixel_bounds.x,
                r.pixel_bounds.y,
                r.pixel_bounds.width,
                r.pixel_bounds.height,
                r.metrics.changed_frames.len(),
                r.metrics.first_change_frame,
                r.metrics.last_change_frame,
                r.metrics.max_stall_ms,
                r.metrics.max_stall_frames,
                r.metrics.real_tail_unchanged_ms,
                r.metrics.real_tail_unchanged_samples
            );
        }
    }

    if !m.review.checks.is_empty() {
        println!("Checks:");
        for check in &m.review.checks {
            let mark = if check.passed { "PASS" } else { "FAIL" };
            println!(
                "  [{mark}] {} / {}: {}",
                check.region, check.kind, check.summary
            );
        }
    }

    if !m.review.findings.is_empty() {
        println!("Findings:");
        for finding in &m.review.findings {
            let loc_part = match (finding.frame_index, finding.sample_id) {
                (Some(f), _) => format!(" @ frame #{f}"),
                (None, Some(s)) => format!(" @ sample #{s}"),
                (None, None) => String::new(),
            };
            println!(
                "  - [{}] {}{}: {}",
                finding.kind, finding.region, loc_part, finding.message
            );
        }
    }

    println!("Key frames ({}):", m.review.key_frames.len());
    for kf in &m.review.key_frames {
        let rel = kf
            .since_last_action_ms
            .map(|ms| format!(" ({ms:+} ms)"))
            .unwrap_or_default();
        let reel_str = nsh_reel::render::format_ms_compact(kf.reel_ms);
        match kf.frame_index {
            Some(fi) => println!(
                "  #{fi:02} sample #{:02} | {reel_str} ms{rel} | {}",
                kf.sample_id, kf.caption
            ),
            None => {
                let kind = m
                    .samples
                    .get(kf.sample_id)
                    .map(|s| s.kind.label())
                    .unwrap_or("sample");
                println!(
                    "  --  sample #{:02} ({kind}) | {reel_str} ms{rel} | {}",
                    kf.sample_id, kf.caption
                );
            }
        }
    }
}

fn print_error(err: &ReelError) {
    eprintln!("error [{}]: {err}", err.category());
    match err {
        ReelError::AssertionFailure(info) => {
            if let Some(m) = &info.matcher {
                eprintln!("  matcher: {m}");
            }
            if let Some(e) = &info.expected {
                eprintln!("  expected: {e}");
            }
            if let Some(a) = &info.actual {
                eprintln!("  actual: {a}");
            }
            if info.reel_ms.is_some() || info.app_ms.is_some() {
                eprintln!(
                    "  position: reel_ms={:?}, app_ms={:?}",
                    info.reel_ms, info.app_ms
                );
            }
        }
        ReelError::RecordingFault(info) => {
            if let Some(c) = &info.code {
                eprintln!("  code: {c}");
            }
            if let Some(op) = &info.operation {
                eprintln!("  operation: {op}");
            }
            if let Some(sel) = &info.selector {
                eprintln!("  selector: {sel}");
            }
            if info.reel_ms.is_some() || info.app_ms.is_some() {
                eprintln!(
                    "  position: reel_ms={:?}, app_ms={:?}",
                    info.reel_ms, info.app_ms
                );
            }
        }
        ReelError::EncoderFault {
            preserved_take: Some(take_path),
            ..
        } => {
            eprintln!("  preserved_take: {}", take_path.display());
        }
        _ => {}
    }
}
