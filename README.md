# nsh-reel

Record, review, and compare [Native&nbsp;Shell](https://nsh.dev/) animations.

![Before jumps straight to night while After fades gradually](https://raw.githubusercontent.com/Sylinko/nsh-reel/main/assets/dusk-comparison.gif)

The [same shot](https://github.com/Sylinko/nsh-reel/blob/main/examples/filter/dusk.reel.ts) on two builds: **Before** jumps to night. **After** fades over 1.6 seconds.

## Install

Use an active Windows desktop session with Rust, Native Shell (including the Windows host), and FFmpeg installed. Make sure `cargo`, `nsh`, and `ffmpeg` are on `PATH`.

```powershell
cargo install nsh-reel --locked
```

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

Open `artifacts/dusk/review.png` and look at frame 26. At 800 ms, the landscape should differ from both the daylight and night frames. Reel checks the original pixels before encoding.

- **Passed** — all motion checks passed.
- **NeedsReview** — a check failed or a sample was missing. Export and comparison still work.
- **NotChecked** — the shot defined no motion checks.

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
