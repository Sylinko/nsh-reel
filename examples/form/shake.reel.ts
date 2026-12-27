defineShot("Form validation shake", { entry: "./App.tsx", width: 390, height: 300 }, async ({ shot, app, expect }) => {
  await shot.advance(100);
  await shot.watch("id:shake-zone");
  await shot.hold(200);
  await shot.press("id:submit");
  expect(app.texts()).toContain("Please enter a valid email");
  await shot.capture(100);
  shot.mark("shake-mid");
  await shot.capture(250);
  await shot.hold(250);
});
