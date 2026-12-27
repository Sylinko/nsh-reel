<h1 align="center">nsh-reel</h1>

<p align="center">
  Record and compare <a href="https://nsh.dev/">Native&nbsp;Shell</a> animations.
</p>

<p align="center">
  <a href="https://crates.io/crates/nsh-reel"><img src="https://img.shields.io/crates/v/nsh-reel?style=flat-square&amp;label=crates.io&amp;labelColor=203342&amp;color=B65332" alt="Latest version on crates.io"></a>
  <a href="#install"><img src="https://img.shields.io/badge/capture-Windows-256A9B?style=flat-square&amp;labelColor=203342" alt="Recording on Windows"></a>
  <a href="https://github.com/Sylinko/nsh-reel/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-MIT-147D77?style=flat-square&amp;labelColor=203342" alt="MIT license"></a>
</p>

<p align="center">
  <img src="https://raw.githubusercontent.com/Sylinko/nsh-reel/main/assets/dusk-comparison.gif" width="840" alt="Two builds respond to the same click: Before jumps straight to night while After fades gradually.">
</p>

<p align="center">
  The <a href="https://github.com/Sylinko/nsh-reel/blob/main/examples/filter/dusk.reel.ts">same shot</a> on two builds. <strong>Before</strong> cuts to night. <strong>After</strong> fades over 1.6 seconds.
</p>

## Install

```powershell
cargo install nsh-reel --locked
```

Use an active Windows desktop with Rust, Native&nbsp;Shell (including the Windows host), and FFmpeg. Keep `cargo`, `nsh`, and `ffmpeg` on `PATH`.

## Record your first shot

Run `nsh-reel record` with a `.reel.ts` file from your app, or try the dusk example in PowerShell:

```powershell
git clone https://github.com/Sylinko/nsh-reel.git
cd nsh-reel
$shot = 'examples/filter/dusk.reel.ts'
nsh-reel record $shot --out artifacts/dusk
```

Open `artifacts/dusk/take.mp4` to watch the recording. Use a new output path for each run.

## Review and export offline

Keep `take.json` and `frames/` together to review or export without running the app again.

```powershell
nsh-reel review artifacts/dusk
nsh-reel export artifacts/dusk --out artifacts/dusk.gif --annotate
nsh-reel export artifacts/dusk --out artifacts/landscape.mp4 --closeup
```

Open `artifacts/dusk/review.png` and look at **frame 26**. At 800 ms, the landscape should differ from both the daylight and night frames. Reel checks the original pixels before encoding.

| Status | Meaning |
| --- | --- |
| `Passed` | All motion checks passed. |
| `NeedsReview` | A check failed or a sample was missing. You can still export and compare. |
| `NotChecked` | The shot defined no motion checks. |

## Compare two builds

Point `--nsh` at the second build. Reel aligns both recordings on the **Toggle dusk** click.

```powershell
nsh-reel record $shot --out artifacts/other --nsh 'C:\other-build\nsh.exe'
nsh-reel compare artifacts/dusk artifacts/other --out artifacts/diff.mp4 --annotate
```

## Write a shot

A `.reel.ts` script drives the app’s test clock. `hold` keeps a frame on screen, while `capture` advances the animation. Durations are in milliseconds.

```ts
const scene = { entry: "./App.tsx", width: 360, height: 240 };

defineShot("Fade in", scene, async ({ shot }) => {
  await shot.watch("id:bar", { mustChange: true });
  await shot.hold(100);
  await shot.press("id:start");
  await shot.capture(300);
  await shot.hold(200);
});
```

[MIT License](https://github.com/Sylinko/nsh-reel/blob/main/LICENSE)
