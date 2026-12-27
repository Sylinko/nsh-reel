import { Image, mount, signal, Text, View } from "nsh";
import bay from "./bay.svg";

function App() {
  const dusk = signal(false);
  return (
    <View style={{ flex: 1, padding: 22, gap: 18, backgroundColor: "#f8f5ed", justifyContent: "center" }}>
      <Text style={{ fontWeight: "600", fontSize: 23, color: "#192d39" }}>Evening light</Text>
      <View
        testID="landscape"
        style={{
          height: 218, overflow: "hidden", borderRadius: 12,
          filter: dusk() ? "brightness(0.24) saturate(0.18)" : "brightness(1) saturate(1)",
          transitionProperty: "filter", transitionDuration: 1600, transitionTimingFunction: "linear",
        }}
      >
        <Image src={bay} style={{ width: "100%", height: "100%", objectFit: "cover" }} />
      </View>
      <View
        role="button"
        testID="toggle"
        onPress={() => dusk.update((v) => !v)}
        style={{ backgroundColor: "#193846", alignItems: "center", padding: 13, borderRadius: 9 }}
      >
        <Text style={{ fontSize: 16, fontWeight: "600", color: "white" }}>Toggle dusk</Text>
      </View>
    </View>
  );
}

mount(() => <App />);
