import type {
  App,
  AppHost,
  AppWindow,
  ColorScheme,
  expect,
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
   * `before:` and `after:` never look past another press. Capture a sample between consecutive presses.
   *
   * Bare `"start"` / `"end"` is reported as `ambiguous_evidence` (`NeedsReview`) if the shot also
   * declares a marker with that name; use `"mark:<name>"` or `"frame:start"` / `"frame:end"` to disambiguate.
   */
  distinctFrom: string[];
  /** Minimum mean per-channel RGB delta (0–255, default 6). */
  minMeanDelta?: number;
  /** Minimum fraction of changed pixels (0–1, default 0.02). */
  minChangedRatio?: number;
}

export interface MotionExpectations {
  /** Require at least one visible change between output frames. */
  mustChange?: boolean;
  /** Minimum number of changed output frames. */
  minChanges?: number;
  /** Maximum pause between changes, in app milliseconds. */
  maxStallMs?: number;
  /** Require this many stable app milliseconds after the last change, including extra samples. */
  settleTailMs?: number;
  /** Minimum channel difference for a pixel to count as changed (default 2). */
  pixelTolerance?: number;
  /** Fraction of changed pixels required for a region change (default 0.005). */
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

/** Inspect the app without changing its state or advancing the clock. */
export type ShotApp = Readonly<Pick<App,
  | "count" | "enabled" | "shows" | "texts" | "value"
  | "spanStyle" | "viewStyle" | "nativeProps" | "nativeCommands"
  | "layout" | "layoutTree" | "accessibility" | "storage"
  | "picks" | "workCounts" | "audio" | "dialogs" | "menu"
  | "windowIds" | "quit" | "openedUrls" | "requests"
  | "clipboard" | "clipboardItem"
> & {
  window(id: string): Readonly<Pick<AppWindow, "id" | "state">>;
  host: Readonly<Pick<AppHost, "calls" | "posts">>;
}>;

export interface ShotContext {
  shot: Shot;
  /** Use shot.press(), shot.advance() and shot.capture() for interactions and timing. */
  app: ShotApp;
  expect: typeof expect;
}

export type ShotBody = (ctx: ShotContext) => Promise<void> | void;

declare global {
  /** Declare one shot per .reel.ts file. */
  function defineShot(name: string, options: ShotOptions, body: ShotBody): void;
}
