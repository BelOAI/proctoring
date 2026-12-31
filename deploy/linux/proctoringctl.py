#!/usr/bin/python3 -I
"""One local command per systemd connection. Only the broker reads machine secrets."""
import base64
import http.client
from pathlib import Path
import json
import os
import pwd
import socket
import stat
import struct
import subprocess
import sys
import urllib.parse as url
import uuid

CONTROL = "/run/proctoring-control.sock"
CONFIG = "/etc/proctoring/machine.json"
DESKTOP = "/usr/bin/proctoring-desktop"
LIMIT = 131072


class Failure(Exception):
    """Only constant error codes may cross the operator socket."""


def unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate field")
    return obj


def endpoint(value):
    parsed = url.urlsplit(value)
    if (not value.isascii() or any(ord(c) <= 32 or ord(c) == 127 for c in value)
            or not value.startswith("https://") or not parsed.hostname or parsed.port == 0 or parsed.netloc.endswith(":")
            or parsed.username is not None or parsed.fragment or parsed.query
            or any(c in value for c in "\\%?#") or any(s in (".", "..") for s in parsed.path.split("/"))):
        raise ValueError("invalid HTTPS endpoint")
    return parsed


def load_config(path=CONFIG):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as file:
            info = os.fstat(file.fileno())
            if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0
                    or stat.S_IMODE(info.st_mode) not in (0o400, 0o600) or info.st_nlink != 1):
                raise Failure("unsafe_config")
            raw = file.read(16385)
        if len(raw) > 16384:
            raise ValueError()
        data = json.loads(raw, object_pairs_hook=unique)
        required = {"version", "desktop_user", "api_base", "issuer", "client_id",
                    "client_secret", "audience", "entitlement_id"}
        if (not isinstance(data, dict) or set(data) - required - {"scope"} or required - set(data)
                or type(data["version"]) is not int or data["version"] != 1):
            raise ValueError()
        for key in set(data) - {"version"}:
            value = data[key]
            if not isinstance(value, str) or not value.strip() or not value.isprintable() or len(value) > 2048:
                raise ValueError()
        endpoint(data["issuer"])
        if not endpoint(data["api_base"]).path.endswith("/v1") or data["client_secret"] == "EXAMPLE-ONLY":
            raise ValueError()
        return data
    except FileNotFoundError:
        raise Failure("missing_config") from None
    except (OSError, ValueError, TypeError, RecursionError):
        raise Failure("invalid_config") from None


def https(address, error, body=None, **headers):
    # No redirects, environment proxies, cookies or network-selected API addresses.
    try:
        target = endpoint(address)
        conn = http.client.HTTPSConnection(target.hostname, target.port, timeout=12)
        try:
            conn.request("GET" if body is None else "POST", target.path or "/", body, headers)
            response = conn.getresponse()
            if headers.get("X-Proctoring-Machine") == "check":
                if response.status != 204:
                    raise Failure(error)
                return {}
            if response.status not in (200, 201):
                raise Failure(error)
            raw = response.read(LIMIT + 1)
        finally:
            conn.close()
        if len(raw) > LIMIT:
            raise ValueError()
        result = json.loads(raw, object_pairs_hook=unique)
        if not isinstance(result, dict):
            raise ValueError()
        return result
    except (ValueError, OSError, http.client.HTTPException, RecursionError):
        raise Failure(error) from None


def admit(config, operation, check=False):
    issuer = config["issuer"]
    meta = https(issuer.rstrip("/") + "/.well-known/openid-configuration", "discovery_failed")
    token_url = meta.get("token_endpoint")
    if meta.get("issuer") != issuer or not isinstance(token_url, str):
        raise Failure("discovery_failed")
    form = {"grant_type": "client_credentials", "audience": config["audience"]}
    if "scope" in config:
        form["scope"] = config["scope"]
    basic = ":".join(url.quote_plus(config[k], safe="") for k in ("client_id", "client_secret"))
    token = https(token_url, "authentication_failed", url.urlencode(form).encode(), **{
        "Content-Type": "application/x-www-form-urlencoded",
        "Authorization": "Basic " + base64.b64encode(basic.encode()).decode()})
    jwt = token.get("access_token")
    if (not isinstance(jwt, str) or not jwt or not jwt.isascii() or not jwt.isprintable()
            or str(token.get("token_type")).lower() != "bearer"):
        raise Failure("authentication_failed")
    body = {"entitlement_id": config["entitlement_id"], "idempotency_key": operation}
    return https(config["api_base"] + "/sessions/admit", "admission_failed",
                 json.dumps(body).encode(), **{"Content-Type": "application/json",
                 "X-Proctoring-Machine": "check" if check else "1", "X-Proctoring-Live-Policy": "1",
                 "Authorization": "Bearer " + jwt})


def loginctl(*args):
    return subprocess.check_output(["/usr/bin/loginctl", *args], text=True,
                                   stderr=subprocess.DEVNULL, timeout=4).strip()


def seat(start):
    try:
        sid = loginctl("show-seat", "seat0", "-p", "ActiveSession", "--value")
        if not sid or not sid.isalnum():
            raise Failure("not_ready")
        props = dict(line.split("=", 1) for line in loginctl("show-session", sid).splitlines())
        uid = int(props["User"])
        if (uid == 0 or props["Remote"] != "no" or props["Active"] != "yes"
                or props["Class"] != "user" or props["Type"] not in ("x11", "wayland")
                or props["Seat"] != "seat0" or (start and props.get("LockedHint") != "no")):
            raise Failure("not_ready")
        return sid, uid
    except (KeyError, ValueError, OSError, subprocess.SubprocessError):
        raise Failure("not_ready") from None


def command(args):
    if args == ["check"]:
        return {"command": "check"}
    if args == ["status"]:
        return {"command": "status"}
    if (isinstance(args, list) and len(args) == 2 and args[0] in ("start", "stop", "submit", "status")
            and isinstance(args[1], str)):
        try:
            identifier = uuid.UUID(args[1])
            if str(identifier) == args[1] and identifier.version == 4:
                return {"command": args[0], "id": args[1]}
        except ValueError:
            pass
    raise Failure("invalid_command")


def read(stream, limit):
    raw = stream.readline(limit + 1)
    if len(raw) > limit or not raw.endswith(b"\n"):
        raise Failure("invalid_message")
    try:
        return json.loads(raw, object_pairs_hook=unique)
    except (ValueError, RecursionError):
        raise Failure("invalid_message") from None


def encode(value):
    return json.dumps(value, separators=(",", ":"), allow_nan=False).encode() + b"\n"


def desktop(uid, request):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(5)
        try:
            sock.connect(f"/run/user/{uid}/proctoring-recorder.sock")
            pid, peer, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            if peer != uid or not os.path.samefile(f"/proc/{pid}/exe", DESKTOP):
                raise Failure("not_ready")
        except OSError:
            raise Failure("not_ready") from None
        sock.settimeout(600)
        sock.sendall(encode(request))
        with sock.makefile("rb") as stream:
            result = read(stream, 4096)
        if not isinstance(result, dict) or type(result.get("ok")) is not bool:
            raise Failure("invalid_message")
        return result


def transfer(api, version):
    try:
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(5)
            sock.connect("/run/proctoring-transfer/transfer.sock")
            raw = encode({"check": api})
            sock.sendall(len(raw).to_bytes(4, "big") + raw)
            with sock.makefile("rb") as stream:
                header = stream.read(4)
                length = int.from_bytes(header, "big")
                if len(header) != 4 or not 0 < length <= 512:
                    raise Failure("transfer_unavailable")
                payload = stream.read(length)
                if len(payload) != length or json.loads(payload, object_pairs_hook=unique) != {"version": version}:
                    raise Failure("transfer_unavailable")
    except (ValueError, OSError):
        raise Failure("transfer_unavailable") from None


def preflight():
    result = {"schema_version": 1, "ok": False, "version": None,
              "boot_id": Path("/proc/sys/kernel/random/boot_id").read_text().strip()}
    try:
        config = load_config()
        try:
            profile = json.loads(subprocess.check_output(
                [DESKTOP, "--machine-profile"], timeout=5, stderr=subprocess.DEVNULL,
                env={"PATH": "/usr/bin:/bin"}))
            result.update(version=profile["version"], installation_id=profile["installation_id"])
            if profile["api_base"] != config["api_base"]:
                raise Failure("installation_mismatch")
        except (OSError, KeyError, ValueError, subprocess.SubprocessError):
            raise Failure("desktop_unavailable") from None
        try:
            account = pwd.getpwnam(config["desktop_user"])
            if not account.pw_uid or os.stat("/run/proctoring-transfer/transfer.sock").st_gid not in os.getgrouplist(
                    account.pw_name, account.pw_gid):
                raise Failure("upload_access_denied")
        except KeyError:
            raise Failure("unknown_desktop_user") from None
        except OSError:
            raise Failure("transfer_unavailable") from None
        transfer(config["api_base"], result["version"])
        admit(config, str(uuid.uuid4()), check=True)
        result.update(ok=True, error=None)
    except Failure as exc:
        result.update(error=str(exc))
    return result


def dispatch(args):
    request = command(args)
    if request["command"] == "check":
        return preflight()
    start = request["command"] == "start"
    session, uid = seat(start)
    if start:
        config = load_config()
        if pwd.getpwuid(uid).pw_name != config["desktop_user"]:
            raise Failure("not_ready")
        ready = desktop(uid, {"command": "status"})
        if not ready["ok"]:
            return ready
        if ready.get("api_base") != config["api_base"]:
            raise Failure("installation_mismatch")
        if ready.get("active"):
            if ready.get("operation_id") == request["id"]:
                return ready
            raise Failure("busy")
        request["api_base"] = config["api_base"]
        request["admission"] = admit(config, request["id"])
        if seat(True) != (session, uid):
            raise Failure("not_ready")
    return desktop(uid, request)


def main(args):
    try:
        if args == ["--serve"] and os.geteuid() == 0:
            with socket.socket(fileno=0) as client:
                client.settimeout(5)
                with client.makefile("rb") as stream:
                    return dispatch(read(stream, 256))
        command(args)
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(730)
            sock.connect(CONTROL)
            sock.sendall(encode(args))
            with sock.makefile("rb") as stream:
                return read(stream, 4096)
    except Failure as exc:
        return {"ok": False, "error": str(exc)}
    except PermissionError:
        return {"ok": False, "error": "forbidden"}
    except Exception:
        return {"ok": False, "error": "control_unavailable"}


if __name__ == "__main__":
    reply = main(sys.argv[1:])
    sys.stdout.buffer.write(encode(reply))
    sys.exit(0 if reply["ok"] or sys.argv[1:] == ["--serve"] else 1)
