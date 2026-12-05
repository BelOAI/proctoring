import React, { useEffect, useState } from "react";
import { createRoot } from "react-dom/client";
import { ReviewWorkspace, groupPlaybackObjects } from "../../sdks/react-review/src/index.tsx";

function App() {
  const [fixture, setFixture] = useState(null);
  const [items, setItems] = useState([]);
  useEffect(() => { fetch("/fixture").then(response => response.json()).then(value => {
    setFixture(value);
    setItems(value.annotations.map(note => ({
      id: note.annotation_id, type: "note", atMs: note.at_ms,
      endMs: note.ended_at_ms ?? undefined, title: note.text,
    })));
  }); }, []);
  if (!fixture) return <p>Loading synthetic review…</p>;
  return <ReviewWorkspace
    durationMs={fixture.duration_ms}
    sources={groupPlaybackObjects(fixture.playback_items, fixture.coverage)}
    items={items}
    onCreateNote={(atMs, text, annotationId, endedAtMs) => fetch("/api/annotations", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ annotation_id: annotationId, at_ms: atMs, ended_at_ms: endedAtMs ?? null, text }),
    }).then(async response => {
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const note = await response.json();
      setItems(current => [...current, {
        id: note.annotation_id, type: "note", atMs: note.at_ms,
        endMs: note.ended_at_ms ?? undefined, title: note.text,
      }]);
    })}
  />;
}

createRoot(document.getElementById("root")).render(<App />);
