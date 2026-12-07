import { copyFileSync, mkdirSync } from "node:fs";
import { resolve } from "node:path";

const root = resolve(import.meta.dirname, "..");
const output = resolve(root, "dist");
mkdirSync(output, { recursive: true });
copyFileSync(resolve(root, "src/style.css"), resolve(output, "style.css"));
copyFileSync(resolve(root, "src/assets.d.ts"), resolve(output, "assets.d.ts"));
copyFileSync(resolve(root, "src/recording-player.css"), resolve(output, "recording-player.css"));
