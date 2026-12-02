const application = process.env.PROCTORING_WDIO_APPLICATION;
if (!application) {
  throw new Error("PROCTORING_WDIO_APPLICATION must point to the installed Tauri executable");
}

export const config = {
  runner: "local",
  specs: ["./test/installed-e2e/**/*.spec.mjs"],
  maxInstances: 1,
  services: [["@wdio/tauri-service", { driverProvider: "embedded" }]],
  capabilities: [{
    browserName: "tauri",
    "tauri:options": { application },
  }],
  framework: "mocha",
  reporters: ["spec"],
  mochaOpts: {
    ui: "bdd",
    timeout: Number(process.env.PROCTORING_E2E_DURATION_SECONDS || 15) * 1000 + 120_000,
  },
  logLevel: "info",
  connectionRetryTimeout: 120_000,
  connectionRetryCount: 1,
};
