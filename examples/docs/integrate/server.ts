import { createHmac, timingSafeEqual } from "node:crypto";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { readFile, stat } from "node:fs/promises";
import { extname, join, normalize } from "node:path";
import { fileURLToPath } from "node:url";
import { loadReview } from "./review.js";
import { createProctoringClient } from "@beloai/proctoring-sdk";

const appDir = fileURLToPath(new URL(".", import.meta.url));
const staticDir = join(appDir, "../dist");
const cookieName = "host_review_session";
const maxBodyBytes = 8192;

type Config = { apiOrigin: string; reviewerToken: string; reviewerPassword: string; cookieSecret: string; sessionId: string };

export function createHostServer(config: Config, distDir = staticDir) {
  if (!/^[0-9a-f-]{36}$/i.test(config.sessionId)) throw new Error("DEMO_SESSION_ID must be a UUID");
  const apiUrl = new URL(config.apiOrigin);
  if (apiUrl.protocol !== "https:" && !(apiUrl.protocol === "http:" && ["127.0.0.1", "localhost", "::1"].includes(apiUrl.hostname))) {
    throw new Error("API origin must use HTTPS, except for loopback development");
  }
  const key = Buffer.from(config.cookieSecret);
  if (key.length < 32) throw new Error("DEMO_COOKIE_SECRET must contain at least 32 bytes");

  function signedCookie() {
    const payload = Buffer.from(JSON.stringify({ sub: "local-reviewer", exp: Math.floor(Date.now() / 1000) + 3600 })).toString("base64url");
    const signature = createHmac("sha256", key).update(payload).digest("base64url");
    return `${payload}.${signature}`;
  }
  function authorized(req: IncomingMessage) {
    const raw = req.headers.cookie?.split(";").map((part) => part.trim()).find((part) => part.startsWith(`${cookieName}=`))?.slice(cookieName.length + 1);
    if (!raw) return false;
    const [payload, signature] = raw.split(".");
    if (!payload || !signature) return false;
    const expected = createHmac("sha256", key).update(payload).digest();
    let actual: Buffer;
    try { actual = Buffer.from(signature, "base64url"); } catch { return false; }
    if (actual.length !== expected.length || !timingSafeEqual(actual, expected)) return false;
    try { return JSON.parse(Buffer.from(payload, "base64url").toString()).exp > Date.now() / 1000; } catch { return false; }
  }
  function sameOrigin(req: IncomingMessage) {
    const origin = req.headers.origin;
    if (!origin) return true;
    return origin === `http://${req.headers.host}`;
  }
  async function readJson(req: IncomingMessage) {
    const chunks: Buffer[] = [];
    let size = 0;
    for await (const chunk of req) {
      size += chunk.length;
      if (size > maxBodyBytes) throw new Error("request body too large");
      chunks.push(chunk);
    }
    return JSON.parse(Buffer.concat(chunks).toString("utf8"));
  }
  function json(res: ServerResponse, status: number, body: unknown) {
    res.writeHead(status, { "content-type": "application/json; charset=utf-8", "cache-control": "no-store" });
    res.end(JSON.stringify(body));
  }
  async function serveStatic(path: string, res: ServerResponse) {
    const requested = path === "/" ? "index.html" : decodeURIComponent(path).replace(/^\/+/, "");
    const file = normalize(join(distDir, requested));
    if (!file.startsWith(`${normalize(distDir)}/`)) { res.writeHead(404).end(); return; }
    try {
      if (!(await stat(file)).isFile()) throw new Error("not a file");
      const mime = extname(file) === ".js" ? "text/javascript" : extname(file) === ".css" ? "text/css" : "text/html";
      res.writeHead(200, { "content-type": `${mime}; charset=utf-8`, "cache-control": "no-store" });
      res.end(await readFile(file));
    } catch { res.writeHead(404).end(); }
  }

  return createServer(async (req, res) => {
    const url = new URL(req.url ?? "/", `http://${req.headers.host ?? "127.0.0.1"}`);
    if (req.method === "POST" && url.pathname === "/api/login") {
      if (!sameOrigin(req)) return json(res, 403, { error: "origin_forbidden" });
      try {
        const body = await readJson(req);
        const expected = Buffer.from(config.reviewerPassword);
        const actual = Buffer.from(String(body.password ?? ""));
        if (actual.length !== expected.length || !timingSafeEqual(actual, expected)) return json(res, 401, { error: "login_failed" });
        res.writeHead(204, { "set-cookie": `${cookieName}=${signedCookie()}; HttpOnly; SameSite=Strict; Path=/; Max-Age=3600`, "cache-control": "no-store" });
        return res.end();
      } catch { return json(res, 400, { error: "invalid_request" }); }
    }
    const pathMatch = url.pathname.match(/^\/api\/review\/([^/]+)(?:\/annotations)?$/);
    if (pathMatch) {
      if (!authorized(req)) return json(res, 401, { error: "reviewer_login_required" });
      if (pathMatch[1] !== config.sessionId) return json(res, 404, { error: "session_not_found" });
      if (req.method === "GET" && !url.pathname.endsWith("/annotations")) {
        try { return json(res, 200, await loadReview(config.apiOrigin, config.reviewerToken, config.sessionId)); }
        catch { return json(res, 502, { error: "review_load_failed" }); }
      }
      if (req.method === "POST" && url.pathname.endsWith("/annotations")) {
        if (!sameOrigin(req)) return json(res, 403, { error: "origin_forbidden" });
        try {
          const body = await readJson(req);
          if (typeof body.annotation_id !== "string" || typeof body.at_ms !== "number" || typeof body.text !== "string" || !body.text.trim() || body.text.length > 2000 || (body.ended_at_ms !== null && typeof body.ended_at_ms !== "number")) {
            return json(res, 400, { error: "invalid_annotation" });
          }
          const saved = await createProctoringClient(config.apiOrigin, async () => config.reviewerToken)
            .createAnnotation(config.sessionId, { annotation_id: body.annotation_id, at_ms: body.at_ms, ended_at_ms: body.ended_at_ms, text: body.text });
          return json(res, 201, saved);
        } catch { return json(res, 502, { error: "annotation_save_failed" }); }
      }
      return json(res, 405, { error: "method_not_allowed" });
    }
    if (req.method === "GET") return serveStatic(url.pathname, res);
    return json(res, 404, { error: "not_found" });
  });
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const config: Config = {
    apiOrigin: process.env.PROCTORING_API_ORIGIN ?? "",
    reviewerToken: process.env.PROCTORING_REVIEWER_TOKEN ?? "",
    reviewerPassword: process.env.DEMO_REVIEWER_PASSWORD ?? "",
    cookieSecret: process.env.DEMO_COOKIE_SECRET ?? "",
    sessionId: process.env.DEMO_SESSION_ID ?? "",
  };
  if (Object.values(config).some((value) => !value)) throw new Error("Set API origin, reviewer token, demo password, cookie secret, and allowed session UUID");
  const server = createHostServer(config);
  server.listen(4173, "127.0.0.1", () => console.log("Local-only demo at http://127.0.0.1:4173"));
}
