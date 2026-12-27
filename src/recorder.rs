//! Native Shell (`nsh test`) recording orchestrator, host provenance capture,
//! process-tree timeout enforcement, error classification, and two-stage Take publication.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::json;

use crate::ffmpeg::{self, EncodeReport, ExportOptions, OutputFormat};
use crate::model::{
    AssertionFailureInfo, DEFAULT_FPS, DEFAULT_TIMEOUT_MS, RecordingFaultInfo, ReelError, SizeU32,
    TakeManifest, WireEvent, WireEventPayload, extract_wire_events,
};
use crate::render;
use crate::review::{self, Take};
use crate::timeline::{self, EnvironmentSeed};
use crate::win32;

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns the embedded TypeScript Shot DSL runtime source (`ts/index.ts`).
pub fn embedded_ts_runtime() -> &'static str {
    include_str!("../ts/index.ts")
}

/// Environment overrides forwarded to `open(entry, ...)` in the Shot runtime.
#[derive(Debug, Clone, Default)]
pub struct RecordOverrides {
    pub reduced_motion: Option<bool>,
    pub color_scheme: Option<String>,
    pub locale: Option<String>,
    pub font_scale: Option<f64>,
    pub ui_scale: Option<f64>,
}

/// Options for `record_shot`.
#[derive(Debug, Clone)]
pub struct RecordOptions {
    pub script_path: PathBuf,
    pub out_dir: PathBuf,
    pub fps: u32,
    pub nsh_bin: String,
    pub nsh_runtime: Option<PathBuf>,
    pub ffmpeg_bin: String,
    pub timeout_ms: u64,
    pub overrides: RecordOverrides,
    pub no_video: bool,
}

impl Default for RecordOptions {
    fn default() -> Self {
        Self {
            script_path: PathBuf::new(),
            out_dir: PathBuf::new(),
            fps: DEFAULT_FPS,
            nsh_bin: "nsh".to_string(),
            nsh_runtime: None,
            ffmpeg_bin: "ffmpeg".to_string(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            overrides: RecordOverrides::default(),
            no_video: false,
        }
    }
}

/// Output summary produced by a completed `record_shot`.
#[derive(Debug, Clone)]
pub struct RecordOutcome {
    pub take: Take,
    pub video: Option<EncodeReport>,
    pub review_sheet_path: PathBuf,
    pub elapsed_ms: u64,
}

/// Resolved NSH CLI + host provenance and effective `NSH_RUNTIME` policy.
#[derive(Debug, Clone)]
pub struct ResolvedNshHost {
    pub cli_path: PathBuf,
    pub version: String,
    pub host_path: Option<PathBuf>,
    pub host_sha256: Option<String>,
    pub host_source: String,
    pub effective_nsh_runtime: Option<String>,
    pub clear_inherited_nsh_runtime: bool,
}

/// Executes a full native Windows recording run for `opts.script_path`:
/// Stage 1: runs `nsh test --target windows --headless --offline --reporter json`,
/// validates events & raw PNGs, evaluates motion review, writes `review.png` & `take.json`,
/// and atomically publishes `opts.out_dir`.
/// Stage 2: encodes `<out_dir>/take.mp4` via FFmpeg; if encoding fails, preserves the valid Take.
pub fn record_shot(opts: &RecordOptions) -> Result<RecordOutcome, ReelError> {
    win32::install_ctrl_handler();
    if win32::is_interrupted() {
        return Err(interrupted_recording_fault());
    }
    let started = Instant::now();

    if opts.fps == 0 || opts.fps > 1000 {
        return Err(ReelError::InvalidInput(format!(
            "fps ({}) must be in 1..=1000",
            opts.fps
        )));
    }
    if opts.timeout_ms == 0 {
        return Err(ReelError::InvalidInput(
            "timeout_ms must be greater than 0".to_string(),
        ));
    }
    // Non-finite overrides would serialize as null and silently use the shot defaults.
    if let Some(scale) = opts.overrides.font_scale
        && (!scale.is_finite() || scale <= 0.0)
    {
        return Err(ReelError::InvalidInput(format!(
            "--font-scale must be a finite positive number, got {scale}"
        )));
    }
    if let Some(scale) = opts.overrides.ui_scale
        && !(0.5..=3.0).contains(&scale)
    {
        return Err(ReelError::InvalidInput(format!(
            "--ui-scale must be between 0.5 and 3, got {scale}"
        )));
    }
    if opts.out_dir.exists() {
        return Err(ReelError::OutputExists {
            path: opts.out_dir.clone(),
        });
    }
    if !opts.script_path.is_file() {
        return Err(ReelError::InvalidInput(format!(
            "shot script file not found: '{}'",
            opts.script_path.display()
        )));
    }

    let script_abs = clean_abs_path(&opts.script_path)?;
    let reel_dir = script_abs
        .parent()
        .ok_or_else(|| ReelError::InvalidInput("script path has no parent directory".to_string()))?
        .to_path_buf();
    let app_dir = find_app_dir(&reel_dir);
    let test_dir = app_dir.join(".nsh");
    std::fs::create_dir_all(&test_dir)?;

    let out_abs = resolve_new_output_path(&opts.out_dir)?;
    if let Some(parent) = out_abs.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let run_id = generate_run_id();
    let staging_name = format!(
        ".{}.staging-{run_id}",
        out_abs
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "take".to_string())
    );
    let staging_dir = out_abs.with_file_name(staging_name);
    let staging_frames_dir = staging_dir.join("frames");
    std::fs::create_dir_all(&staging_frames_dir)?;
    let mut staging_guard = StagingDirGuard::new(staging_dir.clone());

    let mut nsh_host = resolve_nsh_host(&opts.nsh_bin, opts.nsh_runtime.as_deref())?;

    // Write unique temporary runtime & test entry files inside `<app_dir>/.nsh/`,
    // protected by RAII cleanup on all exit paths.
    let runtime_filename = format!("reel-{run_id}-runtime.ts");
    let test_filename = format!("reel-{run_id}.test.ts");
    let runtime_file = test_dir.join(&runtime_filename);
    let test_file = test_dir.join(&test_filename);
    let nsh_test_subdir = test_dir.join("test");
    let nsh_bundled_run_js = nsh_test_subdir.join(format!("{test_filename}.run.js"));
    let _temp_guard = TempFilesGuard::new(
        vec![runtime_file.clone(), test_file.clone(), nsh_bundled_run_js],
        vec![nsh_test_subdir],
    );

    std::fs::write(&runtime_file, embedded_ts_runtime())?;

    let scene_import = relative_import_path(&test_dir, &script_abs)?;
    let entry_source = render_temp_test_entry(
        &run_id,
        opts.fps,
        &staging_frames_dir,
        &reel_dir,
        &test_dir,
        opts.timeout_ms,
        &opts.overrides,
        &runtime_filename,
        &scene_import,
    );
    std::fs::write(&test_file, entry_source)?;

    // Execute `nsh test .nsh/<test_filename> --target windows --headless --offline --reporter json`.
    let test_file_arg = PathBuf::from(".nsh").join(&test_filename);
    let proc_out = run_nsh_test_with_timeout(
        &nsh_host,
        &app_dir,
        &test_file_arg,
        Duration::from_millis(opts.timeout_ms),
    )?;

    let events = extract_wire_events(&proc_out.stderr, &run_id)?;
    let json_report = parse_nsh_json_report(&proc_out.stdout);

    // Inspect protocol errors and test reporter failures before building the Take.
    classify_and_check_run_errors(&events, json_report.as_ref(), &proc_out)?;

    // Verify the actual host executable from the live Reel -> CLI -> host process chain.
    verify_observed_host_provenance(&mut nsh_host, &proc_out, opts.nsh_runtime.as_deref())?;

    let env_seed = EnvironmentSeed {
        target: "windows".to_string(),
        nsh_cli_path: to_forward_slashes(&nsh_host.cli_path),
        nsh_version: nsh_host.version.clone(),
        nsh_host_path: nsh_host.host_path.as_deref().map(to_forward_slashes),
        nsh_host_sha256: nsh_host.host_sha256.clone(),
        nsh_host_source: nsh_host.host_source.clone(),
        nsh_runtime_env: nsh_host.effective_nsh_runtime.clone(),
    };

    let (take, review_sheet_path, video) = publish_take_and_video_from_events(
        &staging_dir,
        &out_abs,
        &mut staging_guard,
        &events,
        to_forward_slashes(&script_abs),
        env_seed,
        &opts.ffmpeg_bin,
        opts.no_video,
    )?;

    Ok(RecordOutcome {
        take,
        video,
        review_sheet_path,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Two-stage atomic publication shared by `record_shot` and offline integration tests:
/// Stage 1: Builds manifest, evaluates raw PNG pixels, renders `review.png`, writes `take.json`
///          with `complete = true`, and atomically renames `staging_dir` -> `out_dir`.
/// Stage 2: Encodes `<out_dir>/take.mp4` via FFmpeg; on encoder failure, preserves the complete Take.
#[allow(clippy::too_many_arguments)]
pub fn publish_take_and_video_from_events(
    staging_dir: &Path,
    out_dir: &Path,
    staging_guard: &mut StagingDirGuard,
    events: &[WireEvent],
    script_file: String,
    env_seed: EnvironmentSeed,
    ffmpeg_bin: &str,
    no_video: bool,
) -> Result<(Take, PathBuf, Option<EncodeReport>), ReelError> {
    if out_dir.exists() {
        return Err(ReelError::OutputExists {
            path: out_dir.to_path_buf(),
        });
    }

    // Detect physical frame_px from the first emitted sample PNG.
    let first_sample_rel = events
        .iter()
        .find_map(|ev| match &ev.payload {
            WireEventPayload::Sample { rel_path, .. } => Some(rel_path.as_str()),
            _ => None,
        })
        .ok_or_else(|| {
            ReelError::recording_fault(RecordingFaultInfo {
                kind: "protocol".to_string(),
                code: Some("ERR_NSH_REEL_NO_SAMPLES".to_string()),
                operation: Some("publish".to_string()),
                selector: None,
                reel_ms: None,
                app_ms: None,
                message: "recording emitted zero sample events".to_string(),
            })
        })?;

    let first_png = staging_dir.join(first_sample_rel);
    let (w, h) = image::image_dimensions(&first_png).map_err(|err| {
        ReelError::recording_fault(RecordingFaultInfo {
            kind: "capture".to_string(),
            code: Some("ERR_NSH_REEL_MISSING_PNG".to_string()),
            operation: Some("screenshot".to_string()),
            selector: None,
            reel_ms: None,
            app_ms: None,
            message: format!(
                "first captured sample PNG '{}' could not be read: {err}",
                first_png.display()
            ),
        })
    })?;
    let frame_px = SizeU32 {
        width: w,
        height: h,
    };

    let mut manifest =
        timeline::build_manifest_from_events(events, script_file, env_seed, frame_px)?;
    review::evaluate_take(staging_dir, &mut manifest)?;

    // Render `review.png` from raw samples inside staging_dir.
    let staging_sheet = staging_dir.join("review.png");
    render::render_contact_sheet(staging_dir, &manifest, &staging_sheet)?;

    // Mark complete and atomically write `take.json` inside staging_dir.
    manifest.complete = true;
    write_manifest_atomic(staging_dir, &manifest)?;

    // Run the exact same shared offline integrity validation (`Take::load`) inside
    // staging_dir BEFORE publishing to `out_dir`. If validation fails, `staging_guard`
    // removes `staging_dir` and `out_dir` is never created.
    let _staged_take = Take::load(staging_dir)?;

    if win32::is_interrupted() {
        return Err(interrupted_recording_fault());
    }

    // Atomically publish staging_dir -> out_dir (Stage 1 complete!).
    std::fs::rename(staging_dir, out_dir)?;
    staging_guard.disarm();

    let take = Take::load(out_dir)?;
    let review_sheet_path = out_dir.join("review.png");

    // Stage 2: Encode silent H.264 MP4; preserve Stage 1 Take on failure.
    if no_video {
        return Ok((take, review_sheet_path, None));
    }

    let mp4_path = out_dir.join("take.mp4");
    let export_opts = ExportOptions {
        ffmpeg_bin: ffmpeg_bin.to_string(),
        annotate: false,
        closeup: false,
        region: None,
    };
    match ffmpeg::export_loaded_take(&take, &mp4_path, OutputFormat::Mp4, &export_opts) {
        Ok(report) => Ok((take, review_sheet_path, Some(report))),
        Err(ReelError::EncoderFault { message, .. }) => Err(ReelError::EncoderFault {
            message: format!(
                "Take was saved and verified at '{}', but MP4 encoding failed: {message}. Retry encoding offline with: nsh-reel export \"{}\" --out \"{}\"",
                out_dir.display(),
                out_dir.display(),
                mp4_path.display()
            ),
            preserved_take: Some(out_dir.to_path_buf()),
        }),
        Err(other) => Err(other),
    }
}

/// Writes `take.json` atomically via a sibling temporary file.
pub fn write_manifest_atomic(dir: &Path, manifest: &TakeManifest) -> Result<(), ReelError> {
    let final_path = dir.join("take.json");
    let tmp_path = render::sibling_temp_path(&final_path, "json");
    let serialized = serde_json::to_string_pretty(manifest).map_err(|err| {
        ReelError::Io(std::io::Error::other(format!(
            "failed to serialize take.json: {err}"
        )))
    })?;
    if let Err(err) = std::fs::write(&tmp_path, serialized) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ReelError::Io(err));
    }
    std::fs::rename(&tmp_path, &final_path)?;
    Ok(())
}

/// Resolves the `nsh` CLI executable, enforces `NSH_RUNTIME` isolation for real Cargo checkouts,
/// and prepares initial host metadata following NSH's `crates/nsh-cli/src/runtime.rs` precedence.
/// Final host provenance is independently confirmed against the live OS process chain during recording.
pub fn resolve_nsh_host(
    nsh_bin: &str,
    explicit_nsh_runtime: Option<&Path>,
) -> Result<ResolvedNshHost, ReelError> {
    let cli_path = locate_executable(nsh_bin)?;
    let version = query_nsh_version(&cli_path)?;
    let checkout_root = detect_cargo_checkout_root(&cli_path);
    let bin_dir = cli_path.parent().unwrap_or_else(|| Path::new("."));
    let dist_host = bin_dir
        .join("..")
        .join("runtime")
        .join("windows")
        .join(host_exe_name());
    let sibling_host = bin_dir.join(host_exe_name());

    let (host_path, host_source, effective_nsh_runtime, clear_inherited_nsh_runtime) =
        if let Some(runtime_dir) = explicit_nsh_runtime {
            let abs_rt = clean_abs_path(runtime_dir).unwrap_or_else(|_| runtime_dir.to_path_buf());
            let host = abs_rt.join("windows").join(host_exe_name());
            (
                Some(host),
                "flag:--nsh-runtime".to_string(),
                Some(to_forward_slashes(&abs_rt)),
                false,
            )
        } else if let Some(root) = checkout_root {
            // Clear inherited NSH_RUNTIME so a shell-level prebuilt runtime cannot hijack
            // a real Cargo checkout, while still respecting NSH's `../runtime/windows` precedence.
            if dist_host.is_file() {
                let resolved_dist = clean_abs_path(&dist_host).unwrap_or(dist_host);
                let src = classify_actual_host_source(&cli_path, &resolved_dist, None, None);
                (Some(resolved_dist), src, None, true)
            } else {
                let commit = query_git_short_head(&root);
                let source = match commit {
                    Some(sha) => format!("cargo-checkout:{sha}"),
                    None => "cargo-checkout".to_string(),
                };
                (Some(sibling_host), source, None, true)
            }
        } else if let Ok(env_rt) = std::env::var("NSH_RUNTIME")
            && !env_rt.trim().is_empty()
        {
            let rt_path = PathBuf::from(&env_rt);
            let abs_rt = clean_abs_path(&rt_path).unwrap_or(rt_path);
            let host = abs_rt.join("windows").join(host_exe_name());
            (
                Some(host),
                "env:NSH_RUNTIME".to_string(),
                Some(to_forward_slashes(&abs_rt)),
                false,
            )
        } else if dist_host.is_file() {
            let resolved_dist = clean_abs_path(&dist_host).unwrap_or(dist_host);
            let src = classify_actual_host_source(&cli_path, &resolved_dist, None, None);
            (Some(resolved_dist), src, None, false)
        } else if sibling_host.is_file() {
            let resolved_sib = clean_abs_path(&sibling_host).unwrap_or(sibling_host);
            (Some(resolved_sib), "cli-sibling".to_string(), None, false)
        } else {
            (None, "unverified".to_string(), None, false)
        };

    let host_sha256 = host_path
        .as_deref()
        .filter(|p| p.is_file())
        .and_then(|p| review::sha256_file(p).ok());

    Ok(ResolvedNshHost {
        cli_path,
        version,
        host_path,
        host_sha256,
        host_source,
        effective_nsh_runtime,
        clear_inherited_nsh_runtime,
    })
}

fn host_exe_name() -> &'static str {
    if cfg!(windows) {
        "nsh-windows-host.exe"
    } else {
        "nsh-windows-host"
    }
}

/// Returns true iff `dir` is a Cargo build profile directory (matches NSH's `cargo_profile_dir`).
pub fn is_cargo_profile_dir(dir: &Path) -> bool {
    dir.join(".cargo-lock").is_file()
}

/// Detects whether `cli_path` is inside a real Native Shell Cargo workspace checkout
/// (`<nsh-root>/target/<profile>/nsh[.exe]`), matching NSH's own `checkout_build` and
/// `cargo_profile_dir` markers (`.cargo-lock` inside the profile directory plus
/// `Cargo.toml` and `crates/nsh-ios-host/Cargo.toml` at the checkout root).
///
/// An ordinary Cargo `[workspace]` or copied `target/debug/nsh.exe` without these NSH
/// checkout markers returns `None`.
pub fn detect_cargo_checkout_root(cli_path: &Path) -> Option<PathBuf> {
    let bin_dir = cli_path.parent()?;
    if !is_cargo_profile_dir(bin_dir) {
        return None;
    }
    let target_dir = bin_dir.parent()?;
    let root = target_dir.parent()?;
    if root.join("Cargo.toml").is_file()
        && root
            .join("crates")
            .join("nsh-ios-host")
            .join("Cargo.toml")
            .is_file()
    {
        return Some(root.to_path_buf());
    }
    None
}

/// Classifies the build provenance of an actually executed `actual_host_path` relative to `cli_path`
/// and effective `NSH_RUNTIME` settings, without trusting CLI `--version` or unexecuted siblings.
pub fn classify_actual_host_source(
    cli_path: &Path,
    actual_host_path: &Path,
    explicit_nsh_runtime: Option<&Path>,
    effective_nsh_runtime: Option<&str>,
) -> String {
    if let Some(rt_dir) = explicit_nsh_runtime {
        let abs_rt = clean_abs_path(rt_dir).unwrap_or_else(|_| rt_dir.to_path_buf());
        let expected = abs_rt.join("windows").join(host_exe_name());
        if paths_equal_normalized(actual_host_path, &expected) {
            return "flag:--nsh-runtime".to_string();
        }
    }

    if explicit_nsh_runtime.is_none()
        && let Some(rt_str) = effective_nsh_runtime
    {
        let rt_dir = Path::new(rt_str);
        let abs_rt = clean_abs_path(rt_dir).unwrap_or_else(|_| rt_dir.to_path_buf());
        let expected = abs_rt.join("windows").join(host_exe_name());
        if paths_equal_normalized(actual_host_path, &expected) {
            return "env:NSH_RUNTIME".to_string();
        }
    }

    if let Some(bin_dir) = cli_path.parent() {
        let dist_host = bin_dir
            .join("..")
            .join("runtime")
            .join("windows")
            .join(host_exe_name());
        let sibling_host = bin_dir.join(host_exe_name());

        if paths_equal_normalized(actual_host_path, &dist_host) {
            let is_bin_folder = bin_dir
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("bin"));
            if is_bin_folder && !sibling_host.is_file() {
                return "distribution".to_string();
            }
            return "prebuilt-runtime".to_string();
        }

        if paths_equal_normalized(actual_host_path, &sibling_host) {
            if let Some(root) = detect_cargo_checkout_root(cli_path) {
                return match query_git_short_head(&root) {
                    Some(sha) => format!("cargo-checkout:{sha}"),
                    None => "cargo-checkout".to_string(),
                };
            }
            return "cli-sibling".to_string();
        }
    }

    "observed-process".to_string()
}

fn paths_equal_normalized(a: &Path, b: &Path) -> bool {
    let norm_a = clean_abs_path(a).unwrap_or_else(|_| strip_verbatim_prefix(a));
    let norm_b = clean_abs_path(b).unwrap_or_else(|_| strip_verbatim_prefix(b));
    let sa = to_forward_slashes(&norm_a);
    let sb = to_forward_slashes(&norm_b);
    if cfg!(windows) {
        sa.eq_ignore_ascii_case(&sb)
    } else {
        sa == sb
    }
}

fn verify_observed_host_provenance(
    nsh_host: &mut ResolvedNshHost,
    proc_out: &ProcessOutput,
    explicit_nsh_runtime: Option<&Path>,
) -> Result<(), ReelError> {
    #[cfg(windows)]
    {
        match proc_out.observed_hosts.as_slice() {
            [] => {
                return Err(ReelError::recording_fault(RecordingFaultInfo {
                    kind: "host_provenance".to_string(),
                    code: Some("ERR_NSH_REEL_HOST_UNVERIFIED".to_string()),
                    operation: Some("verify_host_process".to_string()),
                    selector: None,
                    reel_ms: None,
                    app_ms: None,
                    message: format!(
                        "could not verify live '{}' child process under nsh CLI pid {}; refusing to publish unverified host provenance",
                        host_exe_name(),
                        proc_out.cli_pid
                    ),
                }));
            }
            [observed_path] => {
                let verified_path = clean_abs_path(observed_path).map_err(|err| {
                    ReelError::recording_fault(RecordingFaultInfo {
                        kind: "host_provenance".to_string(),
                        code: Some("ERR_NSH_REEL_HOST_UNVERIFIED".to_string()),
                        operation: Some("verify_host_process".to_string()),
                        selector: None,
                        reel_ms: None,
                        app_ms: None,
                        message: format!(
                            "observed host process '{}', but its executable could not be resolved: {err}",
                            observed_path.display()
                        ),
                    })
                })?;
                let verified_sha = review::sha256_file(&verified_path).map_err(|err| {
                    ReelError::recording_fault(RecordingFaultInfo {
                        kind: "host_provenance".to_string(),
                        code: Some("ERR_NSH_REEL_HOST_UNVERIFIED".to_string()),
                        operation: Some("verify_host_process".to_string()),
                        selector: None,
                        reel_ms: None,
                        app_ms: None,
                        message: format!(
                            "failed to hash observed host executable '{}': {err}",
                            verified_path.display()
                        ),
                    })
                })?;
                let verified_source = classify_actual_host_source(
                    &nsh_host.cli_path,
                    &verified_path,
                    explicit_nsh_runtime,
                    nsh_host.effective_nsh_runtime.as_deref(),
                );
                nsh_host.host_path = Some(verified_path);
                nsh_host.host_sha256 = Some(verified_sha);
                nsh_host.host_source = verified_source;
            }
            many => {
                let list = many
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(ReelError::recording_fault(RecordingFaultInfo {
                    kind: "host_provenance".to_string(),
                    code: Some("ERR_NSH_REEL_HOST_AMBIGUOUS".to_string()),
                    operation: Some("verify_host_process".to_string()),
                    selector: None,
                    reel_ms: None,
                    app_ms: None,
                    message: format!(
                        "observed multiple distinct host executables under nsh CLI pid {}: [{list}]",
                        proc_out.cli_pid
                    ),
                }));
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (proc_out, explicit_nsh_runtime);
        if nsh_host.host_sha256.is_none()
            && let Some(ref host_path) = nsh_host.host_path
            && host_path.is_file()
        {
            nsh_host.host_sha256 = review::sha256_file(host_path).ok();
        }
    }
    Ok(())
}

fn locate_executable(bin: &str) -> Result<PathBuf, ReelError> {
    let candidate = Path::new(bin);
    if candidate.components().count() > 1 || candidate.is_file() {
        if candidate.is_file() {
            return clean_abs_path(candidate);
        }
        return Err(ReelError::recording_fault(RecordingFaultInfo {
            kind: "nsh_cli".to_string(),
            code: Some("ERR_NSH_REEL_CLI_NOT_FOUND".to_string()),
            operation: Some("resolve_nsh".to_string()),
            selector: None,
            reel_ms: None,
            app_ms: None,
            message: format!("nsh executable not found at '{}'", candidate.display()),
        }));
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let direct = dir.join(bin);
            if direct.is_file() {
                return clean_abs_path(&direct);
            }
            if cfg!(windows) && candidate.extension().is_none() {
                let with_exe = dir.join(format!("{bin}.exe"));
                if with_exe.is_file() {
                    return clean_abs_path(&with_exe);
                }
            }
        }
    }

    Err(ReelError::recording_fault(RecordingFaultInfo {
        kind: "nsh_cli".to_string(),
        code: Some("ERR_NSH_REEL_CLI_NOT_FOUND".to_string()),
        operation: Some("resolve_nsh".to_string()),
        selector: None,
        reel_ms: None,
        app_ms: None,
        message: format!(
            "could not find '{bin}' on PATH; pass --nsh <path-to-nsh.exe> or add nsh to PATH"
        ),
    }))
}

fn query_nsh_version(cli_path: &Path) -> Result<String, ReelError> {
    let output = Command::new(cli_path)
        .arg("--version")
        .output()
        .map_err(|err| {
            ReelError::recording_fault(RecordingFaultInfo {
                kind: "nsh_cli".to_string(),
                code: Some("ERR_NSH_REEL_CLI_EXEC".to_string()),
                operation: Some("version".to_string()),
                selector: None,
                reel_ms: None,
                app_ms: None,
                message: format!("failed to run '{} --version': {err}", cli_path.display()),
            })
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        return Err(ReelError::recording_fault(RecordingFaultInfo {
            kind: "nsh_cli".to_string(),
            code: Some("ERR_NSH_REEL_CLI_EXEC".to_string()),
            operation: Some("version".to_string()),
            selector: None,
            reel_ms: None,
            app_ms: None,
            message: format!(
                "'{} --version' exited with {}: {}",
                cli_path.display(),
                output.status,
                if stderr.is_empty() { stdout } else { stderr }
            ),
        }));
    }
    Ok(if stdout.is_empty() {
        "unknown".to_string()
    } else {
        stdout
    })
}

fn query_git_short_head(repo_dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .args([
            "-C",
            &repo_dir.to_string_lossy(),
            "rev-parse",
            "--short",
            "HEAD",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() { None } else { Some(sha) }
}

fn find_app_dir(start_dir: &Path) -> PathBuf {
    let mut cur = start_dir.to_path_buf();
    loop {
        if cur.join("nsh.json").is_file() {
            return cur;
        }
        let Some(parent) = cur.parent() else {
            return start_dir.to_path_buf();
        };
        cur = parent.to_path_buf();
    }
}

#[allow(clippy::too_many_arguments)]
fn render_temp_test_entry(
    run_id: &str,
    fps: u32,
    staging_frames_dir: &Path,
    reel_dir: &Path,
    test_dir: &Path,
    timeout_ms: u64,
    overrides: &RecordOverrides,
    runtime_filename: &str,
    scene_import: &str,
) -> String {
    let cfg = json!({
        "runId": run_id,
        "fps": fps,
        "stagingFramesDir": to_forward_slashes(staging_frames_dir),
        "reelDir": to_forward_slashes(reel_dir),
        "testDir": to_forward_slashes(test_dir),
        "timeoutMs": timeout_ms,
        "overrides": {
            "reducedMotion": overrides.reduced_motion,
            "colorScheme": overrides.color_scheme,
            "locale": overrides.locale,
            "fontScale": overrides.font_scale,
            "uiScale": overrides.ui_scale,
        },
    });
    let cfg_json = serde_json::to_string_pretty(&cfg).expect("config serializes to JSON");
    let runtime_import =
        serde_json::to_string(&format!("./{runtime_filename}")).expect("runtime import string");
    let scene_import_lit = serde_json::to_string(scene_import).expect("scene import string");

    format!(
        "(globalThis as any).__NSH_REEL_CONFIG__ = {cfg_json};\n\
         import {runtime_import};\n\
         import {scene_import_lit};\n\
         import {{ __nshReelRun }} from {runtime_import};\n\
         __nshReelRun();\n"
    )
}

struct ProcessOutput {
    cli_pid: u32,
    exit_code: Option<i32>,
    success: bool,
    stdout: String,
    stderr: String,
    observed_hosts: Vec<PathBuf>,
}

#[derive(Default)]
struct ProcessTreeTracker {
    tracked: HashMap<u32, win32::TrackedDescendant>,
    observed_hosts: Vec<PathBuf>,
}

impl ProcessTreeTracker {
    fn sample(
        &mut self,
        cli_pid: u32,
        root_handle: Option<&win32::OwnedProcessHandle>,
        root_identity: Option<&win32::ProcessIdentity>,
        job: Option<&win32::ChildJob>,
    ) {
        for (exe_name, exe_path) in win32::sample_verified_descendants(
            cli_pid,
            root_handle,
            root_identity,
            job,
            &mut self.tracked,
        ) {
            let is_host_name = exe_name.eq_ignore_ascii_case(host_exe_name());
            let is_host_path = exe_path
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(host_exe_name()));
            if (is_host_name || is_host_path)
                && let Some(raw_path) = exe_path
            {
                let normalized =
                    clean_abs_path(&raw_path).unwrap_or_else(|_| strip_verbatim_prefix(&raw_path));
                if !self
                    .observed_hosts
                    .iter()
                    .any(|existing| paths_equal_normalized(existing, &normalized))
                {
                    self.observed_hosts.push(normalized);
                }
            }
        }
    }
}

fn interrupted_recording_fault() -> ReelError {
    ReelError::recording_fault(RecordingFaultInfo {
        kind: "interrupted".to_string(),
        code: Some("ERR_NSH_REEL_INTERRUPTED".to_string()),
        operation: Some("nsh_test".to_string()),
        selector: None,
        reel_ms: None,
        app_ms: None,
        message: format!(
            "recording interrupted by {} and cleaned up temporary files",
            win32::interrupt_signal_name()
        ),
    })
}

fn run_nsh_test_with_timeout(
    nsh_host: &ResolvedNshHost,
    app_dir: &Path,
    test_file: &Path,
    timeout: Duration,
) -> Result<ProcessOutput, ReelError> {
    let mut cmd = Command::new(&nsh_host.cli_path);
    cmd.arg("test")
        .arg(test_file)
        .args([
            "--target",
            "windows",
            "--headless",
            "--offline",
            "--reporter",
            "json",
        ])
        .current_dir(app_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if nsh_host.clear_inherited_nsh_runtime {
        cmd.env_remove("NSH_RUNTIME");
    } else if let Some(ref rt) = nsh_host.effective_nsh_runtime {
        cmd.env("NSH_RUNTIME", rt);
    }

    let mut child = cmd.spawn().map_err(|err| {
        ReelError::recording_fault(RecordingFaultInfo {
            kind: "nsh_cli".to_string(),
            code: Some("ERR_NSH_REEL_SPAWN".to_string()),
            operation: Some("nsh_test".to_string()),
            selector: None,
            reel_ms: None,
            app_ms: None,
            message: format!(
                "failed to spawn '{} test': {err}",
                nsh_host.cli_path.display()
            ),
        })
    })?;

    let job = win32::ChildJob::attach(&child).map(Arc::new);
    let pid = child.id();
    let root_handle = win32::duplicate_child_handle(&child).map(Arc::new);
    let root_identity = win32::query_child_identity(&child).map(Arc::new);
    let tracker = Arc::new(Mutex::new(ProcessTreeTracker::default()));

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stdout_done = Arc::new(AtomicBool::new(false));
    let stderr_done = Arc::new(AtomicBool::new(false));

    let stdout_buf_t = Arc::clone(&stdout_buf);
    let stdout_done_t = Arc::clone(&stdout_done);
    let stdout_thread = std::thread::spawn(move || {
        if let Some(ref mut s) = stdout_pipe {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut guard) = stdout_buf_t.lock() {
                    guard.extend_from_slice(&chunk[..n]);
                }
            }
        }
        stdout_done_t.store(true, Ordering::Release);
    });

    let stderr_buf_t = Arc::clone(&stderr_buf);
    let stderr_done_t = Arc::clone(&stderr_done);
    let tracker_t = Arc::clone(&tracker);
    let job_t = job.clone();
    let root_handle_t = root_handle.clone();
    let root_identity_t = root_identity.clone();
    let stderr_thread = std::thread::spawn(move || {
        if let Some(ref mut s) = stderr_pipe {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                // Synchronously sample the live descendant process tree whenever wire events
                // stream in while the host app window is open and connected.
                if std::str::from_utf8(&chunk[..n])
                    .map(|txt| txt.contains("__NSH_REEL_EVT_"))
                    .unwrap_or(true)
                    && let Ok(mut tr) = tracker_t.lock()
                {
                    tr.sample(
                        pid,
                        root_handle_t.as_deref(),
                        root_identity_t.as_deref(),
                        job_t.as_deref(),
                    );
                }
                if let Ok(mut guard) = stderr_buf_t.lock() {
                    guard.extend_from_slice(&chunk[..n]);
                }
            }
        }
        stderr_done_t.store(true, Ordering::Release);
    });

    let drain_pipes = |stdout_thread: std::thread::JoinHandle<()>,
                       stderr_thread: std::thread::JoinHandle<()>| {
        let drain_deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < drain_deadline
            && (!stdout_done.load(Ordering::Acquire) || !stderr_done.load(Ordering::Acquire))
        {
            std::thread::sleep(Duration::from_millis(15));
        }
        if stdout_done.load(Ordering::Acquire) {
            let _ = stdout_thread.join();
        }
        if stderr_done.load(Ordering::Acquire) {
            let _ = stderr_thread.join();
        }
    };

    let terminate_owned_tree = |child: &mut std::process::Child| {
        if let Ok(mut tr) = tracker.lock() {
            win32::terminate_tree_and_wait(
                pid,
                root_handle.as_deref(),
                root_identity.as_deref(),
                &mut tr.tracked,
                job.as_deref(),
                child,
                Duration::from_secs(3),
            );
        } else {
            if let Some(ref j) = job {
                j.terminate();
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    };

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Ok(mut tr) = tracker.lock() {
            tr.sample(
                pid,
                root_handle.as_deref(),
                root_identity.as_deref(),
                job.as_deref(),
            );
        }
        if win32::is_interrupted() {
            terminate_owned_tree(&mut child);
            drain_pipes(stdout_thread, stderr_thread);
            return Err(interrupted_recording_fault());
        }

        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    terminate_owned_tree(&mut child);
                    drain_pipes(stdout_thread, stderr_thread);
                    let stderr_so_far = stderr_buf
                        .lock()
                        .map(|g| String::from_utf8_lossy(&g).into_owned())
                        .unwrap_or_default();
                    let tail = tail_snippet(&stderr_so_far, 400);
                    return Err(ReelError::recording_fault(RecordingFaultInfo {
                        kind: "timeout".to_string(),
                        code: Some("ERR_NSH_REEL_TIMEOUT".to_string()),
                        operation: Some("nsh_test".to_string()),
                        selector: None,
                        reel_ms: None,
                        app_ms: None,
                        message: format!(
                            "recording timed out after {} ms and process tree (pid {pid}) was terminated{}",
                            timeout.as_millis(),
                            if tail.is_empty() {
                                String::new()
                            } else {
                                format!("; last stderr: {tail}")
                            }
                        ),
                    }));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                terminate_owned_tree(&mut child);
                drain_pipes(stdout_thread, stderr_thread);
                return Err(ReelError::Io(err));
            }
        }
    };

    if win32::is_interrupted() {
        terminate_owned_tree(&mut child);
        drain_pipes(stdout_thread, stderr_thread);
        return Err(interrupted_recording_fault());
    }

    let _ = stdout_thread.join();
    let _ = stderr_thread.join();
    let stdout = stdout_buf
        .lock()
        .map(|g| String::from_utf8_lossy(&g).into_owned())
        .unwrap_or_default();
    let stderr = stderr_buf
        .lock()
        .map(|g| String::from_utf8_lossy(&g).into_owned())
        .unwrap_or_default();
    let observed_hosts = tracker
        .lock()
        .map(|tr| tr.observed_hosts.clone())
        .unwrap_or_default();

    Ok(ProcessOutput {
        cli_pid: pid,
        exit_code: status.code(),
        success: status.success(),
        stdout,
        stderr,
        observed_hosts,
    })
}

// ---------------------------------------------------------------------------
// `nsh test --reporter json` parser & error classifier
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct NshJsonReport {
    ok: bool,
    #[serde(default)]
    files: Vec<NshJsonFile>,
}

#[derive(Debug, Deserialize)]
struct NshJsonFile {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    tests: Vec<NshJsonTest>,
}

#[derive(Debug, Deserialize)]
struct NshJsonTest {
    name: String,
    status: String,
    #[serde(default)]
    failure: Option<NshJsonFailure>,
}

#[derive(Debug, Deserialize)]
struct NshJsonFailure {
    message: String,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    matcher: Option<String>,
    #[serde(default)]
    expected: Option<String>,
    #[serde(default)]
    actual: Option<String>,
}

fn parse_nsh_json_report(stdout: &str) -> Option<NshJsonReport> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(rep) = serde_json::from_str::<NshJsonReport>(trimmed) {
        return Some(rep);
    }
    // If anything prefixed stdout before the final JSON line, scan lines from the bottom.
    for line in trimmed.lines().rev() {
        let line = line.trim();
        if line.starts_with('{')
            && line.ends_with('}')
            && let Ok(rep) = serde_json::from_str::<NshJsonReport>(line)
        {
            return Some(rep);
        }
    }
    None
}

fn first_reporter_failure(report: &NshJsonReport) -> Option<(&str, &NshJsonFailure)> {
    for file in &report.files {
        for test in &file.tests {
            if test.status == "failed"
                && let Some(ref failure) = test.failure
            {
                return Some((test.name.as_str(), failure));
            }
        }
    }
    None
}

fn first_reporter_file_error(report: &NshJsonReport) -> Option<&str> {
    report.files.iter().find_map(|f| f.error.as_deref())
}

fn classify_and_check_run_errors(
    events: &[WireEvent],
    report: Option<&NshJsonReport>,
    proc_out: &ProcessOutput,
) -> Result<(), ReelError> {
    let reporter_failure = report.and_then(first_reporter_failure);

    // 1. Explicit structured wire error takes precedence (it carries exact operation, selector, reelMs, appMs).
    for event in events {
        if let WireEventPayload::Error {
            category,
            code,
            operation,
            selector,
            app_ms,
            reel_ms,
            message,
            ..
        } = &event.payload
        {
            if category == "assertion" {
                let (matcher, expected, actual) = match reporter_failure {
                    Some((_, f)) => (f.matcher.clone(), f.expected.clone(), f.actual.clone()),
                    None => (code.clone(), None, None),
                };
                return Err(ReelError::assertion_failure(AssertionFailureInfo {
                    message: message.clone(),
                    matcher,
                    expected,
                    actual,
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
    }

    // 2. Reporter JSON failure (distinguishes `expect(...)` assertion failure via `matcher` from runtime/selector faults).
    if let Some((_, failure)) = reporter_failure {
        if failure.matcher.is_some() {
            return Err(ReelError::assertion_failure(AssertionFailureInfo {
                message: failure.message.clone(),
                matcher: failure.matcher.clone(),
                expected: failure.expected.clone(),
                actual: failure.actual.clone(),
                reel_ms: None,
                app_ms: None,
            }));
        }
        return Err(ReelError::recording_fault(RecordingFaultInfo {
            kind: "test_failure".to_string(),
            code: failure.code.clone(),
            operation: Some("nsh_test".to_string()),
            selector: None,
            reel_ms: None,
            app_ms: None,
            message: failure.message.clone(),
        }));
    }

    if let Some(file_err) = report.and_then(first_reporter_file_error) {
        return Err(ReelError::recording_fault(RecordingFaultInfo {
            kind: "bundle_or_load".to_string(),
            code: Some("ERR_NSH_REEL_FILE_ERROR".to_string()),
            operation: Some("nsh_test".to_string()),
            selector: None,
            reel_ms: None,
            app_ms: None,
            message: file_err.to_string(),
        }));
    }

    if !proc_out.success || report.is_some_and(|r| !r.ok) {
        let stderr_tail = tail_snippet(&proc_out.stderr, 600);
        let stdout_tail = tail_snippet(&proc_out.stdout, 400);
        return Err(ReelError::recording_fault(RecordingFaultInfo {
            kind: "nsh_exit".to_string(),
            code: Some("ERR_NSH_REEL_NONZERO_EXIT".to_string()),
            operation: Some("nsh_test".to_string()),
            selector: None,
            reel_ms: None,
            app_ms: None,
            message: format!(
                "nsh test exited with code {:?}; stderr: {}; stdout: {}",
                proc_out.exit_code,
                if stderr_tail.is_empty() {
                    "<empty>"
                } else {
                    &stderr_tail
                },
                if stdout_tail.is_empty() {
                    "<empty>"
                } else {
                    &stdout_tail
                }
            ),
        }));
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// RAII cleanup guards & path helpers
// ---------------------------------------------------------------------------

/// RAII guard that removes generated temporary test files (and empty `.nsh/test/` dir) on drop.
pub struct TempFilesGuard {
    files: Vec<PathBuf>,
    empty_dirs_to_prune: Vec<PathBuf>,
}

impl TempFilesGuard {
    pub fn new(files: Vec<PathBuf>, empty_dirs_to_prune: Vec<PathBuf>) -> Self {
        Self {
            files,
            empty_dirs_to_prune,
        }
    }
}

impl Drop for TempFilesGuard {
    fn drop(&mut self) {
        for f in &self.files {
            win32::remove_file_resilient(f);
        }
        for d in &self.empty_dirs_to_prune {
            // Only removes `.nsh/test` if completely empty, preserving concurrent or user files.
            let _ = std::fs::remove_dir(d);
        }
    }
}

/// RAII guard that deletes an incomplete staging directory unless `.disarm()` is called
/// after atomic publication succeeds.
pub struct StagingDirGuard {
    dir: PathBuf,
    armed: bool,
}

impl StagingDirGuard {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, armed: true }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if self.armed && self.dir.exists() {
            win32::remove_dir_all_resilient(&self.dir);
        }
    }
}

fn generate_run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("{nanos:x}_{pid:x}_{seq:x}")
}

fn clean_abs_path(path: &Path) -> Result<PathBuf, ReelError> {
    let canon = std::fs::canonicalize(path)?;
    Ok(strip_verbatim_prefix(&canon))
}

fn resolve_new_output_path(path: &Path) -> Result<PathBuf, ReelError> {
    if path.is_absolute() {
        return Ok(strip_verbatim_prefix(path));
    }
    let cwd = std::env::current_dir()?;
    Ok(strip_verbatim_prefix(&cwd.join(path)))
}

/// Strips Windows `\\?\` extended-length verbatim path prefixes that JS/NSH tooling rejects.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(stripped);
    }
    path.to_path_buf()
}

/// Formats a path with forward slashes for JS/manifest portability.
pub fn to_forward_slashes(path: &Path) -> String {
    strip_verbatim_prefix(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Computes a relative forward-slash ES import specifier from `from_dir` to `to_file`.
pub fn relative_import_path(from_dir: &Path, to_file: &Path) -> Result<String, ReelError> {
    let from_clean = strip_verbatim_prefix(from_dir);
    let to_clean = strip_verbatim_prefix(to_file);
    let from_comps: Vec<Component<'_>> = from_clean.components().collect();
    let to_comps: Vec<Component<'_>> = to_clean.components().collect();

    // Compare Windows drive prefixes case-insensitively.
    let same_prefix = match (from_comps.first(), to_comps.first()) {
        (Some(Component::Prefix(a)), Some(Component::Prefix(b))) => a
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
        (Some(Component::Prefix(_)), _) | (_, Some(Component::Prefix(_))) => false,
        _ => true,
    };
    if !same_prefix {
        return Ok(to_forward_slashes(&to_clean));
    }

    let mut common = 0;
    while common < from_comps.len() && common < to_comps.len() {
        let eq = if cfg!(windows) {
            from_comps[common]
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&to_comps[common].as_os_str().to_string_lossy())
        } else {
            from_comps[common] == to_comps[common]
        };
        if !eq {
            break;
        }
        common += 1;
    }

    let mut parts: Vec<String> = Vec::new();
    for _ in common..from_comps.len() {
        parts.push("..".to_string());
    }
    for comp in &to_comps[common..] {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    let joined = parts.join("/");
    if joined.starts_with("../") || joined.starts_with("./") {
        Ok(joined)
    } else {
        Ok(format!("./{joined}"))
    }
}

fn tail_snippet(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_string()
    } else {
        let start: String = trimmed.chars().skip(count - max_chars).collect();
        format!("...{start}")
    }
}
