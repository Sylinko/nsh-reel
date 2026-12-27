// Adapted from Native Shell's clock-pause fixture, Copyright 2026 Longbridge.
// https://github.com/longbridge/nsh/blob/v0.11.1/examples/gallery/tests/fixtures/clock-pause.tsx
// Apache-2.0 (see ../LICENSE-APACHE).
// Sylinko removed the Window wrapper, restyled the controls, and added a test ID to the bar.

import { Animated, cleanup, createAnimatedValue, Easing, effect, mount, signal, Text, View } from "nsh";

// Start runs a 300 ms fade alongside a requestAnimationFrame ticker.
function App() {
  const started = signal(false);
  const frames = signal(0);
  const frameAt = signal(-1);
  const ended = signal(-1);
  const opacity = createAnimatedValue(0);
  let from = 0;
  const since = () => Math.round(performance.now() - from);

  effect(() => {
    if (!started()) return;
    let id = 0;
    const tick = () => {
      frames.set(frames() + 1);
      frameAt.set(since());
      id = requestAnimationFrame(tick);
    };
    id = requestAnimationFrame(tick);
    cleanup(() => cancelAnimationFrame(id));
  });

  return (
    <View style={{ flex: 1, backgroundColor: "#ffffff", padding: 16, gap: 10 }}>
      <View
        role="button"
        testID="start"
        style={{
          alignSelf: "flex-start",
          backgroundColor: "#193846",
          paddingHorizontal: 14,
          paddingVertical: 8,
          borderRadius: 6,
        }}
        onPress={() => {
          if (started()) return;
          from = performance.now();
          started.set(true);
          Animated.timing(opacity, { toValue: 1, duration: 300, easing: Easing.linear }).start(({ finished }) => {
            if (finished) ended.set(since());
          });
        }}
      >
        <Text style={{ fontSize: 14, fontWeight: "600", color: "#ffffff" }}>Start</Text>
      </View>
      <View testID="bar" style={{ width: 120, height: 24, opacity, backgroundColor: "#2d7ff9" }} />
      <Text style={{ fontSize: 14, color: "#1e293b" }}>{`Frames ${frames()}`}</Text>
      <Text style={{ fontSize: 14, color: "#1e293b" }}>{`Frame at ${frameAt()} ms`}</Text>
      <Text style={{ fontSize: 14, color: "#1e293b" }}>{`Ended ${ended() < 0 ? "running" : `${ended()} ms`}`}</Text>
    </View>
  );
}

mount(() => <App />);
