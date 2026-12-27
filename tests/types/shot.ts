// Checked with `nsh check tests/types/shot.ts`, never recorded.
defineShot("Shot API", { entry: "./App.tsx" }, async ({ app, shot, expect }) => {
  const texts: string[] = app.texts();
  expect(texts).toContain("Start");
  expect(app.window("main").state()?.contentBounds.size.width).toBe(390);
  await shot.press("id:start", { position: { x: 4, y: 5 } });
  await shot.capture(100, { samples: [16] });

  // @ts-expect-error Input must create a recorded action.
  await app.press("id:start");
  // @ts-expect-error A long press would advance the clock behind Reel's back.
  await app.longPress("id:start");
  // @ts-expect-error Only shot methods may advance the app clock.
  await app.clock?.runFor(50);
  // @ts-expect-error Nested query objects must not expose native handles.
  await app.window("main").pressClose();
  // @ts-expect-error A host query cannot send events.
  await app.host.send("event");
  // @ts-expect-error Sample offsets are numbers.
  await shot.capture(100, { samples: ["16"] });
});
