import { Animated, createAnimatedValue, mount, reduceMotion, signal, Text, View } from "nsh";

// Modeled on Native Shell's Gallery Form error shake: submitting an invalid
// email always turns the field border red and shows the error message, while
// gating the horizontal wobble on `!reduceMotion()`.
function App() {
  const error = signal(false);
  const shake = createAnimatedValue(0);

  const onSubmit = () => {
    error.set(true);
    if (!reduceMotion()) {
      shake.set(0);
      Animated.sequence(
        [9, -8, 6, -4, 2, 0].map((x) => Animated.timing(shake, { toValue: x, duration: 45 })),
      ).start();
    }
  };

  return (
    <View style={{ flex: 1, backgroundColor: "#f8fafc", padding: 24, justifyContent: "center", gap: 14 }}>
      <Text style={{ fontSize: 22, fontWeight: "600", color: "#0f172a" }}>Sign in</Text>
      <View style={{ gap: 4 }}>
        <Text style={{ fontSize: 13, fontWeight: "500", color: "#475569", paddingHorizontal: 14 }}>
          Email address
        </Text>
        <View
          testID="shake-zone"
          style={{ paddingHorizontal: 14, paddingVertical: 6 }}
        >
          <View
            testID="email-box"
            style={{
              backgroundColor: "#ffffff",
              borderWidth: 2,
              borderColor: error() ? "#dc2626" : "#cbd5e1",
              borderRadius: 8,
              paddingHorizontal: 12,
              paddingVertical: 10,
              transform: [{ translateX: shake }],
            }}
          >
            <Text style={{ fontSize: 15, color: "#334155" }}>invalid-email</Text>
          </View>
        </View>
        <View style={{ minHeight: 20, paddingHorizontal: 14, justifyContent: "center" }}>
          <If when={error()}>
            <Text testID="error-text" style={{ fontSize: 13, fontWeight: "500", color: "#dc2626" }}>
              Please enter a valid email
            </Text>
          </If>
        </View>
      </View>
      <View
        role="button"
        testID="submit"
        onPress={onSubmit}
        style={{
          marginHorizontal: 14,
          backgroundColor: "#193846",
          alignItems: "center",
          paddingVertical: 12,
          borderRadius: 8,
        }}
      >
        <Text style={{ fontSize: 15, fontWeight: "600", color: "#ffffff" }}>Submit</Text>
      </View>
    </View>
  );
}

mount(() => <App />);
