import React, { useState } from "react";
import { createRoot } from "react-dom/client";
import { ThemeProvider } from "@gravity-ui/uikit";
import "@gravity-ui/uikit/styles/styles.css";
import { RecordingReviewPlayer } from "../../sdks/react-review/dist/recording-player.js";
import "../../sdks/react-review/dist/recording-player.css";

function App({ initial }) {
  const [data, setData] = useState(initial);
  async function refresh() {
    const response = await fetch("/recordings?renewed=1");
    const next = await response.json();
    setData(next);
    return next;
  }
  return <ThemeProvider theme="light">
    <RecordingReviewPlayer data={data} initialPosition={250} onRefresh={refresh}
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
