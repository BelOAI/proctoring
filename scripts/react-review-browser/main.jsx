import React, { useEffect, useState } from "react";
import { createRoot } from "react-dom/client";
import { ReviewWorkspace, groupPlaybackObjects } from "/opt/proctoring-review/dist/index.js";

function App() {
  const [fixture, setFixture] = useState(null);
  useEffect(() => { fetch("/fixture").then(response => response.json()).then(setFixture); }, []);
  if (!fixture) return <p>Loading fixture…</p>;
  return <ReviewWorkspace
    durationMs={fixture.duration_ms}
    sources={groupPlaybackObjects(fixture.playback_items, fixture.coverage)}
    items={[]}
    onCreateNote={(atMs, text, annotationId, endedAtMs) => fetch("/api/annotations", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ annotation_id: annotationId, at_ms: atMs, ended_at_ms: endedAtMs ?? null, text }),
    }).then(async response => {
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      return response.json();
    })}
  />;
}

createRoot(document.getElementById("root")).render(<App />);
