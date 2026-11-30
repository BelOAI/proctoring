import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const repo = resolve(root, "../..");
const outputDir = mkdtempSync(resolve(tmpdir(), "proctoring-openapi-"));
const generated = resolve(outputDir, "openapi.ts");
const committed = resolve(root, "src/generated/openapi.ts");

try {
  execFileSync(resolve(root, "node_modules/.bin/openapi-typescript"), [
    resolve(repo, "docs/openapi.yaml"),
    "--output",
    generated,
  ], { cwd: root, stdio: "inherit" });

  if (readFileSync(generated, "utf8") !== readFileSync(committed, "utf8")) {
    console.error("Generated OpenAPI types are stale. Run `npm run contract:generate` in sdks/typescript.");
    process.exitCode = 1;
  }
} finally {
  rmSync(outputDir, { recursive: true, force: true });
}
