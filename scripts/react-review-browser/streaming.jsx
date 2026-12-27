import React, { useState } from "react";
import { createRoot } from "react-dom/client";
import { ThemeProvider } from "@gravity-ui/uikit";
import "@gravity-ui/uikit/styles/styles.css";
import { RecordingReviewPlayer } from "../../sdks/react-review/dist/recording-player.js";
import "../../sdks/react-review/dist/recording-player.css";

const search = new URLSearchParams(location.search);
const theme = search.get("theme") === "dark" ? "dark" : "light";
const dataSources = [
  {
    id: "telemetry",
    label: "Device telemetry",
    data: {
      entries: [{ id: "recovered", at: 2200, title: "Network recovered", kind: "event", detail: "Connection restored" }],
      series: [{ id: "rtt", label: "Latency", points: [{ at: 3000, value: 95, title: "Latency 95 ms" }] }],
    },
  },
  {
    id: "contest",
    label: "Contest",
    loadOnOpen: true,
    load: async signal => {
      const response = await fetch("/contest-data", { signal });
      return response.json();
    },
  },
];

function App({ initial }) {
  const [data, setData] = useState(initial);
  async function refresh(position, signal) {
    const response = await fetch("/recordings?renewed=1", { signal });
    if (!response.ok) throw Object.assign(new Error("Access refused"), { status: response.status });
    const next = await response.json();
    signal?.throwIfAborted();
    setData(next);
    return next;
  }
  return <ThemeProvider theme={theme}>
    <RecordingReviewPlayer data={data} dataSources={dataSources} initialPosition={search.has("delay") ? 2200 : 250} onRefresh={refresh}
      onPosition={ms => document.body.dataset.position = String(ms)}
      onCreateNote={async note => {
        const response = await fetch("/notes", { method: "POST", body: JSON.stringify(note) });
        if (!response.ok) throw new Error("Save failed");
      }} />
  </ThemeProvider>;
}

const initial = await fetch("/recordings").then(response => response.json());
const root = document.getElementById("root");
root.style.cssText = "display:flex;min-height:0;height:calc(100dvh - 16px)";
createRoot(root).render(<App initial={initial} />);
