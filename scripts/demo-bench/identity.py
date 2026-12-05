"""Local browser login and consent for the demo's real Hydra server."""

import hmac
import html
import json
import os
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Lock


ADMIN = "http://hydra:4445"
CLIENT = "proctoring-bench"
REVIEW_CLIENT = "proctoring-bench-reviewer"
SUBJECT = "proctoring-demo-participant"
REVIEW_SUBJECT = "proctoring-demo-reviewer"
REDIRECT = "proctoring://oauth/callback"
PASSWORD = os.environ["DEMO_PASSWORD"]
review_context = None
review_context_lock = Lock()


def admin(path, method="GET", data=None, **params):
    url = f"{ADMIN}/admin/{path}"
    if params:
        url += "?" + urllib.parse.urlencode(params)
    request = urllib.request.Request(
        url, json.dumps(data).encode() if data is not None else None,
        {"Content-Type": "application/json"}, method=method,
    )
    with urllib.request.urlopen(request, timeout=5) as response:
        return json.load(response)


def register_client():
    for client_id, name in ((CLIENT, "Proctoring demo participant"),
                            (REVIEW_CLIENT, "Proctoring demo reviewer")):
        settings = {
            "client_id": client_id, "client_name": name,
            "grant_types": ["authorization_code"], "response_types": ["code"],
            "redirect_uris": [REDIRECT], "scope": "openid", "audience": [CLIENT],
            "token_endpoint_auth_method": "none", "access_token_strategy": "jwt",
        }
        for _ in range(60):
            try:
                try:
                    admin("clients/" + client_id, "PUT", settings)
                except urllib.error.HTTPError as error:
                    if error.code != 404:
                        raise
                    admin("clients", "POST", settings)
                break
            except OSError:
                time.sleep(1)
        else:
            raise RuntimeError(f"Hydra demo client registration did not complete: {client_id}")


def entitlement():
    identity = str(uuid.uuid4())
    deadline = int(time.time()) + 900
    return {
        "schema_version": 1,
        "entitlements": [{
            "id": identity, "kind": "participant", "host_reference": identity,
            "session_id": None, "collection_id": str(uuid.uuid4()),
            "scopes": ["session:create", "session:write", "evidence:write"],
            "capture_policy_version": 1, "recording_deadline": deadline,
            "upload_deadline": deadline + 7 * 86400,
            "retention_deadline": deadline + 8 * 86400,
        }],
    }


def reviewer_entitlement(context):
    deadline = int(time.time()) + 900
    return {
        "schema_version": 1,
        "entitlements": [{
            "id": str(uuid.uuid4()), "kind": "reviewer", "host_reference": None,
            "session_id": context["session_id"], "collection_id": context["collection_id"],
            "scopes": ["review:read", "review:annotate"], "capture_policy_version": 1,
            "recording_deadline": deadline, "upload_deadline": deadline + 7 * 86400,
            "retention_deadline": deadline + 8 * 86400,
        }],
    }


class Login(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass  # Request URLs can contain OAuth challenges.

    def page(self, body, status=200):
        data = ("<!doctype html><html lang=en><meta charset=utf-8>"
                "<title>Proctoring demo</title><main>" + body + "</main>").encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Referrer-Policy", "no-referrer")
        self.end_headers()
        self.wfile.write(data)

    def send_redirect(self, result):
        self.send_response(303)
        self.send_header("Location", result["redirect_to"])
        self.send_header("Cache-Control", "no-store")
        self.end_headers()

    def flow(self, path, fields, submit):
        global review_context
        if path not in ("/login", "/consent"):
            return self.page("Unknown demo route.", 404)
        kind = path[1:]
        challenge = fields[f"{kind}_challenge"][0]
        params = {f"{kind}_challenge": challenge}
        record = admin(f"oauth2/auth/requests/{kind}", **params)
        is_reviewer = record["client"]["client_id"] == REVIEW_CLIENT
        if record["client"]["client_id"] not in (CLIENT, REVIEW_CLIENT):
            return self.page("This client is outside the demo.", 403)
        expected_subject = REVIEW_SUBJECT if is_reviewer else SUBJECT
        if kind == "consent" and record.get("subject") != expected_subject:
            return self.page("The demo identity did not match.", 403)
        if kind == "consent" and is_reviewer:
            with review_context_lock:
                if review_context is None:
                    return self.page("No session-scoped reviewer grant is waiting.", 403)
        if not submit:
            subject = ('<label>Demo password <input name=password type=password required></label>'
                       if kind == "login" else "<p>Allow this demo recording session.</p>")
            return self.page(
                f'<h1>Proctoring demo</h1><form method=post action="{path}">'
                f'<input type=hidden name={kind}_challenge value="{html.escape(challenge)}">'
                f'{subject}<button>{"Sign in" if kind == "login" else "Allow session"}</button></form>',
            )
        if kind == "login":
            if not hmac.compare_digest(fields.get("password", [""])[0].encode(), PASSWORD.encode()):
                return self.page("Check the demo password and try again.", 403)
            payload = {"subject": expected_subject, "remember": False}
        else:
            if record.get("requested_scope") != ["openid"] or record.get("requested_access_token_audience") != [CLIENT]:
                return self.page("The demo authorization scope or audience did not match.", 403)
            if is_reviewer:
                with review_context_lock:
                    context = review_context
                    review_context = None
                if context is None:
                    return self.page("No session-scoped reviewer grant is waiting.", 403)
                claim = reviewer_entitlement(context)
            else:
                claim = entitlement()
            payload = {
                "grant_scope": ["openid"], "grant_access_token_audience": [CLIENT],
                "remember": False, "session": {"access_token": {"proctoring": claim}},
            }
        self.send_redirect(admin(f"oauth2/auth/requests/{kind}/accept", "PUT", payload, **params))

    def do_GET(self):
        parsed = urllib.parse.urlsplit(self.path)
        if parsed.path == "/healthz":
            return self.page("ready")
        try:
            self.flow(parsed.path, urllib.parse.parse_qs(parsed.query), False)
        except (KeyError, ValueError, OSError):
            self.page("This browser request is invalid or expired. Start sign-in again.", 400)

    def do_POST(self):
        global review_context
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= 16384:
                return self.page("Invalid request size.", 400)
            body = self.rfile.read(size).decode()
            if urllib.parse.urlsplit(self.path).path == "/review-context":
                value = json.loads(body)
                if not hmac.compare_digest(str(value.get("password", "")).encode(), PASSWORD.encode()):
                    return self.page("Demo reviewer setup denied.", 403)
                context = {key: str(uuid.UUID(value[key])) for key in ("session_id", "collection_id")}
                with review_context_lock:
                    if review_context is not None:
                        return self.page("A reviewer grant is already pending.", 409)
                    review_context = context
                return self.page("Reviewer is scoped to this synthetic session.")
            fields = urllib.parse.parse_qs(body)
            self.flow(urllib.parse.urlsplit(self.path).path, fields, True)
        except (KeyError, ValueError, OSError):
            self.page("This browser request is invalid or expired. Start sign-in again.", 400)


if __name__ == "__main__":
    register_client()
    ThreadingHTTPServer(("0.0.0.0", 8082), Login).serve_forever()
