import React from "react";
import { createRoot } from "react-dom/client";
import App from "./App";
import { I18nProvider } from "./i18n";
import "./style.css";

function renderApp() {
  createRoot(document.getElementById("root")!).render(
    <React.StrictMode><I18nProvider><App /></I18nProvider></React.StrictMode>,
  );
}

if (import.meta.env.VITE_TAURI_WDIO === "1") {
  void import("@wdio/tauri-plugin").then(renderApp);
} else {
  renderApp();
}
