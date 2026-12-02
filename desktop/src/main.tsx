import React from "react";
import { createRoot } from "react-dom/client";
import App from "./App";
import "./style.css";
import "./capture.css";
import "./update.css";

if (import.meta.env.VITE_TAURI_WDIO === "1") {
  await import("@wdio/tauri-plugin");
}

createRoot(document.getElementById("root")!).render(
  <React.StrictMode><App /></React.StrictMode>,
);
