import { defineHostConfig } from "@pocketjs/framework/host-config";
import { resolve } from "node:path";

const profile = process.env.WINNERBOARD_PREVIEW;
if (profile !== undefined && profile !== "phone" && profile !== "tablet" && profile !== "desktop") {
  throw new Error("WINNERBOARD_PREVIEW must be phone, tablet or desktop");
}

export default defineHostConfig({
  host: resolve(import.meta.dir, "../../crates/pocket-host/pocket.host.json"),
  app: {
    id: "dev.winnerboard.shell",
    title: "WinnerBoard",
    version: "0.1.0",
    framework: "solid",
    entry: profile ? "src/preview.ts" : "src/main.tsx",
    output: "shell",
    viewport: profile ? {
      fixed: { logical: profile === "phone" ? [390, 700] : profile === "tablet" ? [900, 900] : [1024, 640], presentation: "native" },
    } : {
      dynamic: { default: [1024, 640], min: [320, 240], max: [1024, 1024] },
    },
    features: ["display.viewport.live", "input.pointer", "input.touch", "text.glyphs.baked"],
  },
});
