import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";

describe("installed Tauri virtual qualification", function () {
  it("starts the installed app and runs the production client journal path", async function () {
    const body = await $("body").getText();
    assert.match(body, /Proctoring/i, "installed app window should render the Proctoring interface");

    const durationSeconds = Number(process.env.PROCTORING_E2E_DURATION_SECONDS || 30);
    const intervalSeconds = Number(process.env.PROCTORING_E2E_INTERVAL_SECONDS || 5);
    const sourceSha = process.env.GITHUB_SHA || "installed-e2e-local";
    await browser.setTimeout({ script: durationSeconds * 1000 + 150_000 });
    const report = await browser.tauri.execute(
      ({ core }, duration, interval, sha) => core.invoke(
        "ci_run_virtual_qualification",
        { durationSeconds: duration, intervalSeconds: interval, sourceSha: sha },
      ),
      durationSeconds,
      intervalSeconds,
      sourceSha,
    );

    const reportPath = process.env.PROCTORING_E2E_REPORT;
    if (reportPath) {
      await mkdir(path.dirname(reportPath), { recursive: true });
      await writeFile(reportPath, `${JSON.stringify(report, null, 2)}\n`, "utf8");
    }

    assert.equal(report.qualification_scope, "virtualized-ci-only");
    assert.equal(report.source_sha, sourceSha);
    assert.equal(report.status, "passed");
    assert.equal(report.source_records.length, 7, "all seven virtual sources should be sampled");
    assert.ok(report.source_records.every((source) => source.status === "sampled"));
    assert.ok(report.segments.length > 0, "the installed client should persist media segments");
    assert.ok(report.receipts.length >= 2, "at least two storage receipts should be confirmed");
    assert.ok(report.confirmed_before_stop >= 2, "two receipts must be confirmed before capture stop");
    assert.equal(report.failure_scenarios.length, 9, "all required failure scenarios should be exercised");
    assert.ok(report.failure_scenarios.every((scenario) => scenario.status === "executed"));
    assert.ok(report.manifest && report.manifest.status, "the installed client should finalize its manifest");
    assert.ok(report.playback && report.playback.status, "the installed client should verify playback");

  });
});
