import React, { useState } from "react";
import { createRoot } from "react-dom/client";
import { ReviewPage } from "../ReviewPage.js";
import type { CoverageRange, PlaybackItem, ReviewAnnotation } from "@beloai/proctoring-sdk";
import "./style.css";

type ReviewData = { objects: PlaybackItem[]; coverage: CoverageRange[]; annotations: ReviewAnnotation[] };

function App() {
  const [password, setPassword] = useState("");
  const [sessionId, setSessionId] = useState("");
  const [data, setData] = useState<ReviewData>();
  const [message, setMessage] = useState("");

  async function login(event: React.FormEvent) {
    event.preventDefault();
    const response = await fetch("/api/login", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ password }) });
    setMessage(response.ok ? "Reviewer signed in for this local demo." : "Sign in failed.");
  }
  async function load(event: React.FormEvent) {
    event.preventDefault();
    const response = await fetch(`/api/review/${encodeURIComponent(sessionId)}`);
    if (!response.ok) { setMessage(`Review request failed (${response.status}).`); return; }
    setData(await response.json() as ReviewData);
    setMessage("");
  }
  async function saveNote(atMs: number, text: string, annotationId: string, endedAtMs?: number) {
    const response = await fetch(`/api/review/${encodeURIComponent(sessionId)}/annotations`, {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ annotation_id: annotationId, at_ms: atMs, ended_at_ms: endedAtMs ?? null, text }),
    });
    if (!response.ok) throw new Error(`Saving note failed (${response.status})`);
    const refreshed = await fetch(`/api/review/${encodeURIComponent(sessionId)}`);
    if (!refreshed.ok) throw new Error("Note was saved, but review refresh failed");
    setData(await refreshed.json() as ReviewData);
  }
  return <main>
    <header><p className="eyebrow">PROCTORING TOOLKIT · HOST APP</p><h1>Review a session</h1><p>The API token stays on this server. This local demo accepts only the configured session.</p></header>
    <form onSubmit={login} className="login"><label>Local demo reviewer password<input type="password" value={password} onChange={(e) => setPassword(e.target.value)} autoComplete="current-password" /></label><button>Sign in</button></form>
    <form onSubmit={load} className="session"><label>Authorized session UUID<input value={sessionId} onChange={(e) => setSessionId(e.target.value)} placeholder="Session UUID" /></label><button>Load review</button></form>
    {message && <p role="status">{message}</p>}
    {data && <ReviewPage data={data} onCreateNote={saveNote} />}
  </main>;
}

createRoot(document.getElementById("root")!).render(<App />);
