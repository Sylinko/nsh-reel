defineShot("Evening light", { entry: "./App.tsx", width: 390, height: 418 }, async ({ shot }) => {
  await shot.advance(100);
  await shot.watch("id:landscape", {
    checkpoints: [
      {
        at: "midpoint",
        distinctFrom: ["before:id:toggle", "end"],
        minMeanDelta: 6.0,
        minChangedRatio: 0.02,
      },
    ],
  });
  await shot.hold(500);
  await shot.press("id:toggle");
  await shot.capture(800, { samples: [16] });
  shot.mark("midpoint");
  await shot.capture(850);
  await shot.hold(500);
});
