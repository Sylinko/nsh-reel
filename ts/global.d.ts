import type {
  CaptureOptions,
  DistinctCheckpoint,
  MotionExpectations,
  PressOptions,
  RegionInset,
  Shot,
  ShotContext,
  ShotOptions,
  WatchOptions,
} from "./index";

declare global {
  /**
   * Declares a single `nsh-reel` shot for the current `.reel.ts` scene file.
   */
  function defineShot(
    name: string,
    options: ShotOptions,
    body: (ctx: ShotContext) => Promise<void> | void,
  ): void;
}

export type {
  CaptureOptions,
  DistinctCheckpoint,
  MotionExpectations,
  PressOptions,
  RegionInset,
  Shot,
  ShotContext,
  ShotOptions,
  WatchOptions,
};
