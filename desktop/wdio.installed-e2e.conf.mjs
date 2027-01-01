const application = process.env.PROCTORING_WDIO_APPLICATION;
if (!application) {
  throw new Error("PROCTORING_WDIO_APPLICATION must point to the installed Tauri executable");
}

const qualificationTimeout = Number(process.env.PROCTORING_E2E_DURATION_SECONDS || 30) * 1000 + 180_000;

export const config = {
  runner: "local",
  injectGlobals: true,
  specs: ["./test/installed-e2e/**/*.spec.mjs"],
  maxInstances: 1,
  services: [["@wdio/tauri-service", { driverProvider: "embedded" }]],
  capabilities: [{
    browserName: "tauri",
    "wdio:enforceWebDriverClassic": true,
    "tauri:options": { application },
    "wdio:tauriServiceOptions": { captureBackendLogs: true },
  }],
  framework: "mocha",
  reporters: ["spec"],
  mochaOpts: {
    ui: "bdd",
    timeout: qualificationTimeout + 30_000,
  },
  logLevel: process.env.PROCTORING_DEMO_STATE ? "error" : "info",
  connectionRetryTimeout: qualificationTimeout,
  connectionRetryCount: 1,
};
