import { expect, open, test } from "nsh/test";
import type {
  App,
  ColorScheme,
  OpenOptions,
  PressOptions as NshPressOptions,
} from "nsh/test";

export type PressOptions = NshPressOptions;

export interface ShotOptions {
  /** App entry file path, resolved relative to the `.reel.ts` scene file. */
  entry: string;
  /** Logical viewport width in points (default 390). */
  width?: number;
  /** Logical viewport height in points (default 844). */
  height?: number;
  /** User reduced-motion preference (default false unless overridden by CLI). */
  reducedMotion?: boolean;
  /** System color scheme ("light" | "dark"). */
  colorScheme?: ColorScheme;
  /** BCP 47 locale tag. */
  locale?: string;
  /** Text font scale multiplier (> 0). */
  fontScale?: number;
  /** Interface zoom scale multiplier (0.5..=3). */
  uiScale?: number;
}

export interface CaptureOptions {
  /** Extra sample offsets in milliseconds relative to this `capture()` start (`0 <= s < durationMs`). */
  samples?: number[];
}

export interface RegionInset {
  top?: number;
  right?: number;
  bottom?: number;
  left?: number;
}

export interface DistinctCheckpoint {
  /**
   * Reference point to evaluate:
   * - `"mark:<name>"`: always resolves the authored marker `<name>` (even if named `"start"` or `"end"`).
   * - `"frame:start"` / `"frame:end"`: always resolves the built-in first / final output frame.
   * - `"start"` / `"end"`: built-in first / final output frame when no authored marker shares that name;
   *   reported as `ambiguous_evidence` (`NeedsReview`) if the shot also calls `shot.mark("start")` / `shot.mark("end")`.
   * - `"<name>"`: authored marker name emitted via `shot.mark(name)`.
   */
  at: string;
  /**
   * Reference frames/samples to compare against (must be non-empty):
   * `"before:<selector>"`, `"after:<selector>"`, `"start"`, `"end"`,
   * `"frame:start"`, `"frame:end"`, or `"mark:<name>"`.
   *
   * Bare `"start"` / `"end"` is reported as `ambiguous_evidence` (`NeedsReview`) if the shot also
   * declares a marker with that name; use `"mark:<name>"` or `"frame:start"` / `"frame:end"` to disambiguate.
   */
  distinctFrom: string[];
  /** Minimum mean per-channel RGB delta (0..=255). */
  minMeanDelta?: number;
  /** Minimum fraction of pixels exceeding pixel tolerance (0..=1). */
  minChangedRatio?: number;
}

export interface MotionExpectations {
  mustChange?: boolean;
  minChanges?: number;
  maxStallMs?: number;
  settleTailMs?: number;
  pixelTolerance?: number;
  regionChangeRatio?: number;
  checkpoints?: DistinctCheckpoint[];
}

export interface WatchOptions extends MotionExpectations {
  /** Friendly display name for this watched region (defaults to selector). */
  name?: string;
  /** Inward inset in logical points from the target element's layout bounds. */
  inset?: RegionInset;
}

export interface Shot {
  /** Advance the app clock by `durationMs` without advancing reel output time. */
  advance(durationMs: number): Promise<void>;
  /** Register and validate a watched region on the current layout. */
  watch(selector: string, options?: WatchOptions): Promise<void>;
  /** Capture one frame of the current state and hold it for `durationMs` of reel time. */
  hold(durationMs: number): Promise<void>;
  /** Validate and press the element matching `selector`, recording an action anchor on success. */
  press(selector: string, options?: PressOptions): Promise<void>;
  /** Advance app and reel clocks together by `durationMs`, sampling output grid frames and extra offsets. */
  capture(durationMs: number, options?: CaptureOptions): Promise<void>;
  /**
   * Record a named marker at the current reel and app timestamps without consuming a frame.
   * Note: naming a marker `"start"` or `"end"` makes bare `"start"`/`"end"` checkpoint references
   * ambiguous; reference the marker explicitly as `"mark:start"`/`"mark:end"` or the built-in
   * frame as `"frame:start"`/`"frame:end"`.
   */
  mark(name: string): void;
  /** Current reel output timeline position in milliseconds. */
  readonly reelMs: number;
  /** Current app timeline position in milliseconds (excluding warmup). */
  readonly appMs: number;
  /** Current raw app clock position in milliseconds (including warmup). */
  readonly rawAppMs: number;
}

export interface ShotContext {
  shot: Shot;
  app: App;
  expect: typeof expect;
}

interface ReelOverrides {
  reducedMotion?: boolean | null;
  colorScheme?: ColorScheme | null;
  locale?: string | null;
  fontScale?: number | null;
  uiScale?: number | null;
}

interface ReelConfig {
  runId: string;
  fps: number;
  stagingFramesDir: string;
  reelDir: string;
  testDir: string;
  timeoutMs?: number;
  overrides?: ReelOverrides;
}

interface RegisteredShot {
  name: string;
  options: ShotOptions;
  body: (ctx: ShotContext) => Promise<void> | void;
}

interface SegmentPoint {
  offsetMs: number;
  sampleId: number;
  kind: "grid" | "hold" | "extra";
  frameIndices: number[];
}

type ErrorCategory = "selector" | "assertion" | "watch" | "runtime";

interface CodedError extends Error {
  code?: string;
}

const GLOBAL_SHOTS_KEY = "__NSH_REEL_SHOTS__";
const GLOBAL_CONFIG_KEY = "__NSH_REEL_CONFIG__";

/**
 * Registers a shot for `nsh-reel`. Safe to call either via the global
 * `defineShot(...)` binding or by importing `{ defineShot }` from `ts/index.ts`.
 */
export function defineShot(
  name: string,
  options: ShotOptions,
  body: (ctx: ShotContext) => Promise<void> | void,
): void {
  const g = globalThis as Record<string, unknown>;
  let shots = g[GLOBAL_SHOTS_KEY] as RegisteredShot[] | undefined;
  if (!Array.isArray(shots)) {
    shots = [];
    g[GLOBAL_SHOTS_KEY] = shots;
  }
  shots.push({ name, options, body });
}

{
  const g = globalThis as Record<string, unknown>;
  if (!Array.isArray(g[GLOBAL_SHOTS_KEY])) {
    g[GLOBAL_SHOTS_KEY] = [];
  }
  g.defineShot = defineShot;
}

function normalizeSlashes(input: string): string {
  return input.replace(/\\/g, "/");
}

function splitRootAndSegments(rawPath: string): { root: string; segments: string[] } {
  const p = normalizeSlashes(rawPath);
  let root = "";
  let rest = p;

  const driveMatch = /^([A-Za-z]:)(?:\/(.*))?$/.exec(p);
  if (driveMatch) {
    root = driveMatch[1];
    rest = driveMatch[2] ?? "";
  } else if (p.startsWith("//")) {
    const parts = p.slice(2).split("/");
    if (parts.length >= 2) {
      root = `//${parts[0]}/${parts[1]}`;
      rest = parts.slice(2).join("/");
    } else {
      root = "//";
      rest = p.slice(2);
    }
  } else if (p.startsWith("/")) {
    root = "/";
    rest = p.slice(1);
  }

  const segments: string[] = [];
  for (const seg of rest.split("/")) {
    if (seg === "" || seg === ".") {
      continue;
    }
    if (seg === "..") {
      if (segments.length > 0 && segments[segments.length - 1] !== "..") {
        segments.pop();
      } else if (root === "") {
        segments.push("..");
      }
    } else {
      segments.push(seg);
    }
  }

  return { root, segments };
}

function joinAndNormalizePath(baseDir: string, targetPath: string): { root: string; segments: string[] } {
  const normalizedTarget = normalizeSlashes(targetPath);
  const isAbsolute =
    normalizedTarget.startsWith("/") || /^[A-Za-z]:(?:\/|$)/.test(normalizedTarget);
  if (isAbsolute) {
    return splitRootAndSegments(normalizedTarget);
  }
  const normalizedBase = normalizeSlashes(baseDir).replace(/\/+$/, "");
  return splitRootAndSegments(`${normalizedBase}/${normalizedTarget}`);
}

function formatNormalizedPath(parsed: { root: string; segments: string[] }): string {
  if (parsed.root === "/") {
    return `/${parsed.segments.join("/")}`;
  }
  if (parsed.root !== "") {
    return parsed.segments.length > 0
      ? `${parsed.root}/${parsed.segments.join("/")}`
      : `${parsed.root}/`;
  }
  return parsed.segments.join("/");
}

function relativeForwardPath(fromDir: string, toFile: { root: string; segments: string[] }): string {
  const from = splitRootAndSegments(fromDir);
  const isWindowsRoot = /^[A-Za-z]:$/.test(from.root) || /^[A-Za-z]:$/.test(toFile.root);
  const rootsMatch = isWindowsRoot
    ? from.root.toLowerCase() === toFile.root.toLowerCase()
    : from.root === toFile.root;

  if (!rootsMatch) {
    return formatNormalizedPath(toFile);
  }

  let common = 0;
  const limit = Math.min(from.segments.length, toFile.segments.length);
  while (common < limit) {
    const a = isWindowsRoot ? from.segments[common].toLowerCase() : from.segments[common];
    const b = isWindowsRoot ? toFile.segments[common].toLowerCase() : toFile.segments[common];
    if (a !== b) break;
    common += 1;
  }

  const ups = from.segments.length - common;
  const down = toFile.segments.slice(common);
  if (ups === 0) {
    return down.length > 0 ? `./${down.join("/")}` : ".";
  }
  const prefix = "../".repeat(ups);
  return down.length > 0 ? `${prefix}${down.join("/")}` : prefix.slice(0, -1);
}

function resolveEntryRelativeToTest(reelDir: string, testDir: string, entry: string): string {
  const resolvedEntry = joinAndNormalizePath(reelDir, entry);
  return relativeForwardPath(testDir, resolvedEntry);
}

/**
 * Exact integer cross-multiplication grid membership for half-open interval
 * `[reelStartMs, reelEndMs)`: frame `i >= 0` belongs iff
 * `i * 1000 >= reelStartMs * fps && i * 1000 < reelEndMs * fps`.
 */
function gridFramesInInterval(reelStartMs: number, reelEndMs: number, fps: number): number[] {
  const startBound = reelStartMs * fps;
  const endBound = reelEndMs * fps;
  let i = Math.max(0, Math.floor(startBound / 1000));
  while (i * 1000 < startBound) {
    i += 1;
  }
  const frames: number[] = [];
  while (i * 1000 < endBound) {
    frames.push(i);
    i += 1;
  }
  return frames;
}

function errorMessage(err: unknown): string {
  if (err instanceof Error) {
    return err.message || String(err);
  }
  if (err && typeof err === "object" && "message" in err) {
    const msg = (err as { message?: unknown }).message;
    if (typeof msg === "string" && msg.length > 0) {
      return msg;
    }
  }
  return String(err);
}

function extractErrorCode(err: unknown): string | null {
  if (err && typeof err === "object" && "code" in err) {
    const code = (err as { code?: unknown }).code;
    if (typeof code === "string" && code.length > 0) {
      return code;
    }
  }
  return null;
}

function isAssertionError(err: unknown): boolean {
  if (err && typeof err === "object" && "matcher" in err) {
    const matcher = (err as { matcher?: unknown }).matcher;
    if (matcher != null) {
      return true;
    }
  }
  const msg = errorMessage(err);
  return (
    msg.startsWith("expected ") ||
    msg.startsWith("expect(") ||
    msg.includes("`expect(") ||
    msg.includes("AssertionError")
  );
}

function normalizeExpectations(options?: WatchOptions): MotionExpectations | null {
  if (!options) return null;
  const out: MotionExpectations = {};
  let hasAny = false;

  if (options.mustChange !== undefined) {
    out.mustChange = options.mustChange;
    hasAny = true;
  }
  if (options.minChanges !== undefined) {
    out.minChanges = options.minChanges;
    hasAny = true;
  }
  if (options.maxStallMs !== undefined) {
    out.maxStallMs = options.maxStallMs;
    hasAny = true;
  }
  if (options.settleTailMs !== undefined) {
    out.settleTailMs = options.settleTailMs;
    hasAny = true;
  }
  if (options.pixelTolerance !== undefined) {
    out.pixelTolerance = options.pixelTolerance;
    hasAny = true;
  }
  if (options.regionChangeRatio !== undefined) {
    out.regionChangeRatio = options.regionChangeRatio;
    hasAny = true;
  }
  if (options.checkpoints !== undefined && options.checkpoints.length > 0) {
    out.checkpoints = options.checkpoints.map((cp) => {
      const normalized: DistinctCheckpoint = {
        at: cp.at,
        distinctFrom: [...cp.distinctFrom],
      };
      if (cp.minMeanDelta !== undefined) {
        normalized.minMeanDelta = cp.minMeanDelta;
      }
      if (cp.minChangedRatio !== undefined) {
        normalized.minChangedRatio = cp.minChangedRatio;
      }
      return normalized;
    });
    hasAny = true;
  }

  return hasAny ? out : null;
}

function padSampleId(id: number): string {
  return String(id).padStart(4, "0");
}

/**
 * Entry point invoked by the Rust CLI's generated `.test.ts` wrapper after
 * `__NSH_REEL_CONFIG__` has been populated and the scene file has been loaded.
 */
export function __nshReelRun(): void {
  const g = globalThis as Record<string, unknown>;
  const cfg = g[GLOBAL_CONFIG_KEY] as ReelConfig | undefined;
  if (!cfg || typeof cfg.runId !== "string" || cfg.runId.length === 0) {
    throw new Error("nsh-reel: missing __NSH_REEL_CONFIG__");
  }
  if (
    typeof cfg.fps !== "number" ||
    !Number.isSafeInteger(cfg.fps) ||
    cfg.fps <= 0 ||
    cfg.fps > 1000
  ) {
    throw new Error(`nsh-reel: invalid fps ${String(cfg.fps)} (must be an integer in 1..=1000)`);
  }

  let seq = 0;
  const emit = (payload: Record<string, unknown>): void => {
    const event = { seq: seq++, ...payload };
    console.log(`__NSH_REEL_EVT_${cfg.runId}__${JSON.stringify(event)}__END_NSH_REEL_EVT__`);
  };

  const shots = (g[GLOBAL_SHOTS_KEY] as RegisteredShot[] | undefined) ?? [];
  const timeoutMs =
    typeof cfg.timeoutMs === "number" && Number.isFinite(cfg.timeoutMs) && cfg.timeoutMs > 0
      ? cfg.timeoutMs
      : 120000;

  if (!Array.isArray(shots) || shots.length === 0) {
    test(
      "nsh-reel: missing shot",
      () => {
        const message = "No shot was registered via defineShot(...) in the scene file";
        emit({
          type: "error",
          category: "runtime",
          code: "ERR_NSH_REEL_NO_SHOT",
          operation: "register",
          selector: null,
          rawAppMs: 0,
          appMs: 0,
          reelMs: 0,
          message,
        });
        throw new Error(message);
      },
      timeoutMs,
    );
    return;
  }

  if (shots.length > 1) {
    test(
      "nsh-reel: multiple shots",
      () => {
        const message = `Expected exactly one defineShot(...) per scene file, found ${shots.length}`;
        emit({
          type: "error",
          category: "runtime",
          code: "ERR_NSH_REEL_MULTIPLE_SHOTS",
          operation: "register",
          selector: null,
          rawAppMs: 0,
          appMs: 0,
          reelMs: 0,
          message,
        });
        throw new Error(message);
      },
      timeoutMs,
    );
    return;
  }

  const registered = shots[0];
  const stagingFramesDir = normalizeSlashes(cfg.stagingFramesDir).replace(/\/+$/, "");

  test(
    registered.name,
    async () => {
      const opts = registered.options ?? ({ entry: "" } as ShotOptions);
      const overrides = cfg.overrides ?? {};

      const requestedWidth = opts.width ?? 390;
      const requestedHeight = opts.height ?? 844;
      const reducedMotion = overrides.reducedMotion ?? opts.reducedMotion ?? false;
      const colorScheme: ColorScheme | null = overrides.colorScheme ?? opts.colorScheme ?? null;
      const locale: string | null = overrides.locale ?? opts.locale ?? null;
      const fontScale: number | null = overrides.fontScale ?? opts.fontScale ?? null;
      const uiScale: number | null = overrides.uiScale ?? opts.uiScale ?? null;

      let rawAppMs = 0;
      let warmupMs = 0;
      let reelMs = 0;
      let hasRecordedActionOrSegment = false;
      let nextSampleId = 0;
      let nextActionId = 0;
      let lastActionId: number | null = null;
      let lastActionRawAppMs: number | null = null;

      let logicalWidth = requestedWidth;
      let logicalHeight = requestedHeight;
      let scaleFactor: number | null = null;
      let hasEmittedError = false;
      let lastEmittedError: unknown = null;

      const currentAppMs = (): number => rawAppMs - warmupMs;

      const fail = (
        category: ErrorCategory,
        code: string,
        operation: string | null,
        selector: string | null,
        message: string,
      ): never => {
        emit({
          type: "error",
          category,
          code,
          operation,
          selector,
          rawAppMs,
          appMs: currentAppMs(),
          reelMs,
          message,
        });
        const err: CodedError = new Error(message);
        err.code = code;
        hasEmittedError = true;
        lastEmittedError = err;
        throw err;
      };

      emit({
        type: "run_start",
        shotName: registered.name,
        entry: opts.entry,
        fps: cfg.fps,
        requestedViewport: { width: requestedWidth, height: requestedHeight },
        reducedMotion,
        colorScheme,
        fontScale,
        uiScale,
        locale,
      });

      try {
        if (typeof opts.entry !== "string" || opts.entry.trim().length === 0) {
          fail(
            "runtime",
            "ERR_NSH_REEL_INVALID_ENTRY",
            "open",
            null,
            "Shot options.entry must be a non-empty file path",
          );
        }

        const entryRelToTest = resolveEntryRelativeToTest(cfg.reelDir, cfg.testDir, opts.entry);
        const openOpts: OpenOptions = {
          width: requestedWidth,
          height: requestedHeight,
          clock: {},
          reducedMotion,
        };
        if (colorScheme != null) openOpts.colorScheme = colorScheme;
        if (locale != null) openOpts.locale = locale;
        if (fontScale != null) openOpts.fontScale = fontScale;
        if (uiScale != null) openOpts.uiScale = uiScale;

        const app = await open(entryRelToTest, openOpts);
        const clock = app.clock;
        if (!clock) {
          fail(
            "runtime",
            "ERR_NSH_REEL_NO_CLOCK",
            "open",
            null,
            "Manual clock was not initialized by open(..., { clock: {} })",
          );
        }
        clock.pause();

        let hasWindowBounds = false;
        try {
          const winState = app.window("main")?.state();
          if (winState) {
            if (
              typeof winState.scaleFactor === "number" &&
              Number.isFinite(winState.scaleFactor) &&
              winState.scaleFactor > 0
            ) {
              scaleFactor = winState.scaleFactor;
            }
            const cb = winState.contentBounds;
            if (cb && cb.width > 0 && cb.height > 0) {
              logicalWidth = cb.width;
              logicalHeight = cb.height;
              hasWindowBounds = true;
            }
          }
        } catch {
          // Fall back to layoutTree / requested viewport below.
        }

        if (!hasWindowBounds) {
          try {
            const tree = app.layoutTree();
            if (Array.isArray(tree) && tree.length > 0) {
              const rootFrame = tree[0]?.frame;
              if (rootFrame && rootFrame.width > 0 && rootFrame.height > 0) {
                logicalWidth = rootFrame.width;
                logicalHeight = rootFrame.height;
              }
            }
          } catch {
            // Keep requested viewport.
          }
        }

        emit({
          type: "viewport",
          logicalWidth,
          logicalHeight,
          scaleFactor,
        });

        const captureSample = async (
          kind: "grid" | "hold" | "extra",
          sampleReelMs: number,
        ): Promise<number> => {
          const sampleId = nextSampleId++;
          const fileName = `sample-${padSampleId(sampleId)}.png`;
          const relPath = `frames/${fileName}`;
          const fullPath = `${stagingFramesDir}/${fileName}`;
          await app.screenshot(fullPath);

          const sinceAnchorMs =
            lastActionId !== null && lastActionRawAppMs !== null
              ? rawAppMs - lastActionRawAppMs
              : null;

          emit({
            type: "sample",
            sampleId,
            relPath,
            kind,
            rawAppMs,
            appMs: currentAppMs(),
            reelMs: sampleReelMs,
            anchorActionId: lastActionId,
            sinceAnchorMs,
          });
          return sampleId;
        };

        const validatePositiveDuration = (operation: string, durationMs: number): void => {
          if (
            typeof durationMs !== "number" ||
            !Number.isFinite(durationMs) ||
            !Number.isSafeInteger(durationMs) ||
            durationMs <= 0
          ) {
            fail(
              "runtime",
              "ERR_NSH_REEL_INVALID_DURATION",
              operation,
              null,
              `${operation}(${String(durationMs)}) requires a positive integer duration in milliseconds (reelMs=${reelMs}, appMs=${currentAppMs()})`,
            );
          }
        };

        const shot: Shot = {
          get reelMs(): number {
            return reelMs;
          },
          get appMs(): number {
            return currentAppMs();
          },
          get rawAppMs(): number {
            return rawAppMs;
          },

          async advance(durationMs: number): Promise<void> {
            validatePositiveDuration("advance", durationMs);
            const rawAppStartMs = rawAppMs;
            await clock.runFor(durationMs);
            rawAppMs += durationMs;
            const isWarmup = reelMs === 0 && !hasRecordedActionOrSegment;
            if (isWarmup) {
              warmupMs += durationMs;
            }
            emit({
              type: "advance",
              durationMs,
              rawAppStartMs,
              rawAppEndMs: rawAppMs,
              reelMs,
              isWarmup,
            });
          },

          async watch(selector: string, watchOptions?: WatchOptions): Promise<void> {
            if (typeof selector !== "string" || selector.trim().length === 0) {
              fail(
                "watch",
                "ERR_NSH_REEL_WATCH_INVALID",
                "watch",
                String(selector),
                `watch: selector must be a non-empty string (reelMs=${reelMs}, appMs=${currentAppMs()})`,
              );
            }

            const count = app.count(selector);
            if (count === 0) {
              fail(
                "watch",
                "ERR_NSH_REEL_TARGET_MISSING",
                "watch",
                selector,
                `watch(${JSON.stringify(selector)}): no view matches selector at reelMs=${reelMs}, appMs=${currentAppMs()}`,
              );
            }
            if (count > 1) {
              fail(
                "watch",
                "ERR_NSH_REEL_TARGET_AMBIGUOUS",
                "watch",
                selector,
                `watch(${JSON.stringify(selector)}): selector matched ${count} views (expected 1) at reelMs=${reelMs}, appMs=${currentAppMs()}`,
              );
            }

            const layout = app.layout(selector);
            if (
              !layout ||
              layout.hidden ||
              !Number.isFinite(layout.x) ||
              !Number.isFinite(layout.y) ||
              !Number.isFinite(layout.width) ||
              !Number.isFinite(layout.height) ||
              layout.width <= 0 ||
              layout.height <= 0
            ) {
              fail(
                "watch",
                "ERR_NSH_REEL_WATCH_INVALID",
                "watch",
                selector,
                `watch(${JSON.stringify(selector)}): invalid or hidden layout bounds ${JSON.stringify(layout)} in viewport ${logicalWidth}x${logicalHeight} at reelMs=${reelMs}, appMs=${currentAppMs()}`,
              );
            }

            if (layout.clipped) {
              fail(
                "watch",
                "ERR_NSH_REEL_WATCH_CLIPPED",
                "watch",
                selector,
                `watch(${JSON.stringify(selector)}): target layout is clipped by an ancestor container (clipped=true, bounds=${JSON.stringify(layout)}), so its visible pixel region cannot be reliably isolated from neighboring views at reelMs=${reelMs}, appMs=${currentAppMs()}; watch the clipping container instead`,
              );
            }

            const inset: Required<RegionInset> = {
              top: watchOptions?.inset?.top ?? 0,
              right: watchOptions?.inset?.right ?? 0,
              bottom: watchOptions?.inset?.bottom ?? 0,
              left: watchOptions?.inset?.left ?? 0,
            };

            if (
              !Number.isFinite(inset.top) ||
              !Number.isFinite(inset.right) ||
              !Number.isFinite(inset.bottom) ||
              !Number.isFinite(inset.left) ||
              inset.top < 0 ||
              inset.right < 0 ||
              inset.bottom < 0 ||
              inset.left < 0
            ) {
              fail(
                "watch",
                "ERR_NSH_REEL_WATCH_INVALID",
                "watch",
                selector,
                `watch(${JSON.stringify(selector)}): inset ${JSON.stringify(inset)} must have finite non-negative sides (bounds=${JSON.stringify(layout)}, viewport=${logicalWidth}x${logicalHeight}, reelMs=${reelMs}, appMs=${currentAppMs()})`,
              );
            }

            const ix0 = layout.x + inset.left;
            const iy0 = layout.y + inset.top;
            const ix1 = layout.x + layout.width - inset.right;
            const iy1 = layout.y + layout.height - inset.bottom;
            const iw = ix1 - ix0;
            const ih = iy1 - iy0;

            const vx0 = Math.max(0, ix0);
            const vy0 = Math.max(0, iy0);
            const vx1 = Math.min(logicalWidth, ix1);
            const vy1 = Math.min(logicalHeight, iy1);

            if (iw <= 0 || ih <= 0 || vx1 <= vx0 || vy1 <= vy0) {
              fail(
                "watch",
                "ERR_NSH_REEL_WATCH_INVALID",
                "watch",
                selector,
                `watch(${JSON.stringify(selector)}): region after inset ${JSON.stringify(inset)} has empty size or lies outside viewport ${logicalWidth}x${logicalHeight} (bounds=${JSON.stringify(layout)}, insetRect={x:${ix0},y:${iy0},width:${iw},height:${ih}}, reelMs=${reelMs}, appMs=${currentAppMs()})`,
              );
            }

            if (watchOptions !== undefined) {
              if (
                watchOptions.minChanges !== undefined &&
                (typeof watchOptions.minChanges !== "number" ||
                  !Number.isSafeInteger(watchOptions.minChanges) ||
                  watchOptions.minChanges < 1)
              ) {
                fail(
                  "watch",
                  "ERR_NSH_REEL_WATCH_INVALID",
                  "watch",
                  selector,
                  `watch(${JSON.stringify(selector)}): minChanges (${String(watchOptions.minChanges)}) must be an integer >= 1 at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                );
              }
              if (
                watchOptions.maxStallMs !== undefined &&
                (typeof watchOptions.maxStallMs !== "number" ||
                  !Number.isSafeInteger(watchOptions.maxStallMs) ||
                  watchOptions.maxStallMs < 0)
              ) {
                fail(
                  "watch",
                  "ERR_NSH_REEL_WATCH_INVALID",
                  "watch",
                  selector,
                  `watch(${JSON.stringify(selector)}): maxStallMs (${String(watchOptions.maxStallMs)}) must be an integer >= 0 at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                );
              }
              if (
                watchOptions.settleTailMs !== undefined &&
                (typeof watchOptions.settleTailMs !== "number" ||
                  !Number.isSafeInteger(watchOptions.settleTailMs) ||
                  watchOptions.settleTailMs < 0)
              ) {
                fail(
                  "watch",
                  "ERR_NSH_REEL_WATCH_INVALID",
                  "watch",
                  selector,
                  `watch(${JSON.stringify(selector)}): settleTailMs (${String(watchOptions.settleTailMs)}) must be an integer >= 0 at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                );
              }
              if (
                watchOptions.pixelTolerance !== undefined &&
                (typeof watchOptions.pixelTolerance !== "number" ||
                  !Number.isSafeInteger(watchOptions.pixelTolerance) ||
                  watchOptions.pixelTolerance < 0 ||
                  watchOptions.pixelTolerance > 255)
              ) {
                fail(
                  "watch",
                  "ERR_NSH_REEL_WATCH_INVALID",
                  "watch",
                  selector,
                  `watch(${JSON.stringify(selector)}): pixelTolerance (${String(watchOptions.pixelTolerance)}) must be an integer in 0..=255 at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                );
              }
              if (
                watchOptions.regionChangeRatio !== undefined &&
                (typeof watchOptions.regionChangeRatio !== "number" ||
                  !Number.isFinite(watchOptions.regionChangeRatio) ||
                  watchOptions.regionChangeRatio < 0 ||
                  watchOptions.regionChangeRatio > 1)
              ) {
                fail(
                  "watch",
                  "ERR_NSH_REEL_WATCH_INVALID",
                  "watch",
                  selector,
                  `watch(${JSON.stringify(selector)}): regionChangeRatio (${String(watchOptions.regionChangeRatio)}) must be in 0..=1 at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                );
              }
              if (watchOptions.checkpoints !== undefined) {
                if (!Array.isArray(watchOptions.checkpoints)) {
                  fail(
                    "watch",
                    "ERR_NSH_REEL_INVALID_CHECKPOINT",
                    "watch",
                    selector,
                    `watch(${JSON.stringify(selector)}): checkpoints must be an array at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                  );
                }
                for (let idx = 0; idx < watchOptions.checkpoints.length; idx += 1) {
                  const cp = watchOptions.checkpoints[idx];
                  if (!cp || typeof cp !== "object" || typeof cp.at !== "string" || cp.at.trim().length === 0) {
                    fail(
                      "watch",
                      "ERR_NSH_REEL_INVALID_CHECKPOINT",
                      "watch",
                      selector,
                      `watch(${JSON.stringify(selector)}): checkpoint #${idx} requires a non-empty 'at' marker name at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                    );
                  }
                  if (!Array.isArray(cp.distinctFrom) || cp.distinctFrom.length === 0) {
                    fail(
                      "watch",
                      "ERR_NSH_REEL_INVALID_CHECKPOINT",
                      "watch",
                      selector,
                      `watch(${JSON.stringify(selector)}): checkpoint at ${JSON.stringify(cp.at)} has an empty or invalid 'distinctFrom' list; specify at least one comparison target at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                    );
                  }
                  for (const target of cp.distinctFrom) {
                    if (typeof target !== "string" || target.trim().length === 0) {
                      fail(
                        "watch",
                        "ERR_NSH_REEL_INVALID_CHECKPOINT",
                        "watch",
                        selector,
                        `watch(${JSON.stringify(selector)}): checkpoint at ${JSON.stringify(cp.at)} contains an empty target in 'distinctFrom' at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                      );
                    }
                  }
                  if (
                    cp.minMeanDelta !== undefined &&
                    (typeof cp.minMeanDelta !== "number" ||
                      !Number.isFinite(cp.minMeanDelta) ||
                      cp.minMeanDelta < 0 ||
                      cp.minMeanDelta > 255)
                  ) {
                    fail(
                      "watch",
                      "ERR_NSH_REEL_INVALID_CHECKPOINT",
                      "watch",
                      selector,
                      `watch(${JSON.stringify(selector)}): checkpoint at ${JSON.stringify(cp.at)} minMeanDelta (${String(cp.minMeanDelta)}) must be in 0..=255 at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                    );
                  }
                  if (
                    cp.minChangedRatio !== undefined &&
                    (typeof cp.minChangedRatio !== "number" ||
                      !Number.isFinite(cp.minChangedRatio) ||
                      cp.minChangedRatio < 0 ||
                      cp.minChangedRatio > 1)
                  ) {
                    fail(
                      "watch",
                      "ERR_NSH_REEL_INVALID_CHECKPOINT",
                      "watch",
                      selector,
                      `watch(${JSON.stringify(selector)}): checkpoint at ${JSON.stringify(cp.at)} minChangedRatio (${String(cp.minChangedRatio)}) must be in 0..=1 at reelMs=${reelMs}, appMs=${currentAppMs()}`,
                    );
                  }
                }
              }
            }

            const expectations = normalizeExpectations(watchOptions);
            const regionName =
              typeof watchOptions?.name === "string" && watchOptions.name.trim().length > 0
                ? watchOptions.name.trim()
                : selector;

            emit({
              type: "watch",
              name: regionName,
              selector,
              rawAppMs,
              appMs: currentAppMs(),
              reelMs,
              logicalBounds: {
                x: layout.x,
                y: layout.y,
                width: layout.width,
                height: layout.height,
                hidden: layout.hidden,
                clipped: layout.clipped,
              },
              inset,
              expectations,
            });
          },

          async press(selector: string, pressOptions?: PressOptions): Promise<void> {
            if (typeof selector !== "string" || selector.trim().length === 0) {
              fail(
                "selector",
                "ERR_NSH_REEL_TARGET_MISSING",
                "press",
                String(selector),
                `press: selector must be a non-empty string at reelMs=${reelMs}, appMs=${currentAppMs()}`,
              );
            }

            const count = app.count(selector);
            if (count === 0) {
              fail(
                "selector",
                "ERR_NSH_REEL_TARGET_MISSING",
                "press",
                selector,
                `press(${JSON.stringify(selector)}): no view matches selector at reelMs=${reelMs}, appMs=${currentAppMs()}`,
              );
            }
            if (count > 1) {
              fail(
                "selector",
                "ERR_NSH_REEL_TARGET_AMBIGUOUS",
                "press",
                selector,
                `press(${JSON.stringify(selector)}): selector matched ${count} views (expected 1) at reelMs=${reelMs}, appMs=${currentAppMs()}`,
              );
            }

            const layout = app.layout(selector);
            if (
              !layout ||
              layout.hidden ||
              !Number.isFinite(layout.x) ||
              !Number.isFinite(layout.y) ||
              !Number.isFinite(layout.width) ||
              !Number.isFinite(layout.height) ||
              layout.width <= 0 ||
              layout.height <= 0
            ) {
              fail(
                "selector",
                "ERR_NSH_REEL_TARGET_INVALID",
                "press",
                selector,
                `press(${JSON.stringify(selector)}): target is hidden or has invalid layout bounds ${JSON.stringify(layout)} at reelMs=${reelMs}, appMs=${currentAppMs()}`,
              );
            }

            if (!app.enabled(selector)) {
              fail(
                "selector",
                "ERR_NSH_REEL_TARGET_DISABLED",
                "press",
                selector,
                `press(${JSON.stringify(selector)}): target is disabled at reelMs=${reelMs}, appMs=${currentAppMs()}`,
              );
            }

            try {
              if (pressOptions !== undefined) {
                await app.press(selector, pressOptions);
              } else {
                await app.press(selector);
              }
            } catch (err) {
              const code = extractErrorCode(err) ?? "ERR_NSH_REEL_PRESS_FAILED";
              const msg = `press(${JSON.stringify(selector)}) failed at reelMs=${reelMs}, appMs=${currentAppMs()}: ${errorMessage(err)}`;
              emit({
                type: "error",
                category: "selector",
                code,
                operation: "press",
                selector,
                rawAppMs,
                appMs: currentAppMs(),
                reelMs,
                message: msg,
              });
              hasEmittedError = true;
              lastEmittedError = err;
              throw err;
            }

            const actionId = nextActionId++;
            hasRecordedActionOrSegment = true;
            lastActionId = actionId;
            lastActionRawAppMs = rawAppMs;

            const pos = pressOptions?.position ?? null;
            const clickLogical = {
              x: layout.x + (pos ? pos.x : layout.width / 2),
              y: layout.y + (pos ? pos.y : layout.height / 2),
            };

            emit({
              type: "action",
              actionId,
              kind: "press",
              selector,
              rawAppMs,
              appMs: currentAppMs(),
              reelMs,
              logicalBounds: {
                x: layout.x,
                y: layout.y,
                width: layout.width,
                height: layout.height,
              },
              clickLogical,
            });
          },

          async hold(durationMs: number): Promise<void> {
            validatePositiveDuration("hold", durationMs);
            const reelStartMs = reelMs;
            const reelEndMs = reelStartMs + durationMs;
            const rawAppStartMs = rawAppMs;
            const appStartMs = currentAppMs();
            const frameIndices = gridFramesInInterval(reelStartMs, reelEndMs, cfg.fps);

            const sampleId = await captureSample("hold", reelStartMs);
            reelMs = reelEndMs;
            hasRecordedActionOrSegment = true;

            emit({
              type: "segment",
              kind: "hold",
              durationMs,
              extraSamplesMs: [],
              reelStartMs,
              reelEndMs,
              rawAppStartMs,
              rawAppEndMs: rawAppMs,
              appStartMs,
              appEndMs: currentAppMs(),
              points: [
                {
                  offsetMs: 0,
                  sampleId,
                  kind: "hold",
                  frameIndices,
                },
              ],
            });
          },

          async capture(durationMs: number, captureOptions?: CaptureOptions): Promise<void> {
            validatePositiveDuration("capture", durationMs);

            const rawExtra = captureOptions?.samples ?? [];
            if (!Array.isArray(rawExtra)) {
              fail(
                "runtime",
                "ERR_NSH_REEL_INVALID_SAMPLE_OFFSET",
                "capture",
                null,
                `capture(${durationMs}): options.samples must be an array of numbers`,
              );
            }

            const extraSamplesMs: number[] = [];
            for (const s of rawExtra) {
              if (
                typeof s !== "number" ||
                !Number.isFinite(s) ||
                !Number.isSafeInteger(s) ||
                s < 0 ||
                s >= durationMs
              ) {
                fail(
                  "runtime",
                  "ERR_NSH_REEL_INVALID_SAMPLE_OFFSET",
                  "capture",
                  null,
                  `capture(${durationMs}): extra sample offset ${String(s)} must be an integer satisfying 0 <= s < ${durationMs} (reelMs=${reelMs}, appMs=${currentAppMs()})`,
                );
              }
              extraSamplesMs.push(s);
            }

            const reelStartMs = reelMs;
            const reelEndMs = reelStartMs + durationMs;
            const rawAppStartMs = rawAppMs;
            const appStartMs = currentAppMs();
            const gridFrames = gridFramesInInterval(reelStartMs, reelEndMs, cfg.fps);

            const pointMap = new Map<
              number,
              { offsetMs: number; kind: "grid" | "extra"; frameIndices: number[] }
            >();

            for (const frameIdx of gridFrames) {
              // Exact rational frame start is `frameIdx * 1000 / cfg.fps`.
              // Use floor division so the integer clock advance is strictly inside
              // `[0, durationMs)` and invariant to segment boundaries (never crossing
              // `reelEndMs` or borrowing the next segment's state).
              const clockReelMs = Math.floor((frameIdx * 1000) / cfg.fps);
              const offsetMs = clockReelMs - reelStartMs;
              const existing = pointMap.get(offsetMs);
              if (existing) {
                existing.frameIndices.push(frameIdx);
                existing.kind = "grid";
              } else {
                pointMap.set(offsetMs, {
                  offsetMs,
                  kind: "grid",
                  frameIndices: [frameIdx],
                });
              }
            }

            for (const extraOffset of extraSamplesMs) {
              const offsetMs = Math.max(0, Math.min(durationMs, extraOffset));
              if (!pointMap.has(offsetMs)) {
                pointMap.set(offsetMs, {
                  offsetMs,
                  kind: "extra",
                  frameIndices: [],
                });
              }
            }

            const sortedPoints = Array.from(pointMap.values()).sort(
              (a, b) => a.offsetMs - b.offsetMs,
            );
            const recordedPoints: SegmentPoint[] = [];

            for (const pt of sortedPoints) {
              const targetRawAppMs = rawAppStartMs + pt.offsetMs;
              const delta = targetRawAppMs - rawAppMs;
              if (delta > 0) {
                await clock.runFor(delta);
                rawAppMs = targetRawAppMs;
              }
              const sampleReelMs = reelStartMs + pt.offsetMs;
              const sampleId = await captureSample(pt.kind, sampleReelMs);
              recordedPoints.push({
                offsetMs: pt.offsetMs,
                sampleId,
                kind: pt.kind,
                frameIndices: pt.frameIndices,
              });
            }

            const targetEndRawAppMs = rawAppStartMs + durationMs;
            const endDelta = targetEndRawAppMs - rawAppMs;
            if (endDelta > 0) {
              await clock.runFor(endDelta);
              rawAppMs = targetEndRawAppMs;
            }

            reelMs = reelEndMs;
            hasRecordedActionOrSegment = true;

            emit({
              type: "segment",
              kind: "capture",
              durationMs,
              extraSamplesMs,
              reelStartMs,
              reelEndMs,
              rawAppStartMs,
              rawAppEndMs: rawAppMs,
              appStartMs,
              appEndMs: currentAppMs(),
              points: recordedPoints,
            });
          },

          mark(name: string): void {
            if (typeof name !== "string" || name.trim().length === 0) {
              fail(
                "runtime",
                "ERR_NSH_REEL_INVALID_MARK",
                "mark",
                null,
                `mark: marker name must be a non-empty string at reelMs=${reelMs}, appMs=${currentAppMs()}`,
              );
            }
            emit({
              type: "mark",
              name,
              rawAppMs,
              appMs: currentAppMs(),
              reelMs,
            });
          },
        };

        await registered.body({ shot, app, expect });

        if (reelMs <= 0) {
          fail(
            "runtime",
            "ERR_NSH_REEL_EMPTY_SHOT",
            "complete",
            null,
            "Shot produced 0 ms of reel output; call shot.hold(...) or shot.capture(...)",
          );
        }

        emit({
          type: "run_complete",
          totalSamples: nextSampleId,
          reelDurationMs: reelMs,
          rawAppDurationMs: rawAppMs,
          warmupMs,
          appDurationMs: currentAppMs(),
        });
      } catch (err) {
        if (!(hasEmittedError && err === lastEmittedError)) {
          const assertion = isAssertionError(err);
          const code =
            extractErrorCode(err) ??
            (assertion ? "ERR_NSH_REEL_ASSERTION_FAILED" : "ERR_NSH_REEL_RUNTIME_ERROR");
          emit({
            type: "error",
            category: assertion ? "assertion" : "runtime",
            code,
            operation: null,
            selector: null,
            rawAppMs,
            appMs: currentAppMs(),
            reelMs,
            message: errorMessage(err),
          });
          hasEmittedError = true;
          lastEmittedError = err;
        }
        throw err;
      }
    },
    timeoutMs,
  );
}
