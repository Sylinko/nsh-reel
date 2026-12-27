defineShot("Fade in", { entry: "./App.tsx", width: 360, height: 240 }, async ({ shot }) => {
  await shot.watch("id:bar", {
    name: "blue-bar",
    inset: { top: 4, right: 4, bottom: 4, left: 4 },
    mustChange: true,
    minChanges: 3,
  });
  await shot.hold(100);
  await shot.press("id:start");
  await shot.capture(300);
  await shot.hold(200);
});
