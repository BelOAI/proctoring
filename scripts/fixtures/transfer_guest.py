#!/usr/bin/env python3
"""Exercise the installed transfer service on two boots of one disposable VM."""

import hashlib
import json
import os
import pwd
import signal
import socket
import sqlite3
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path
from uuid import UUID, uuid4


FIXTURE = Path("/fixture")
BOOT_ID = FIXTURE / "boot-id"
SPOOL = Path("/var/lib/proctoring-transfer")
SOCKET = "/run/proctoring-transfer/transfer.sock"
SEND, QUEUED, CONFIRMED = b"\x00", b"\x01", b"\x02"
ACCOUNTS = ("alice", "bob")


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def handoff(offer, media=None, probe=False):
    header = json.dumps(offer, separators=(",", ":")).encode()
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(20)
        while True:
            try:
                sock.connect(SOCKET)
                break
            except (FileNotFoundError, ConnectionRefusedError):
                time.sleep(0.25)
        sock.sendall(len(header).to_bytes(4, "big") + header)
        with sock.makefile("rb") as stream:
            status = stream.read(1)
            if probe:
                return status
            if media is not None:
                require(status == SEND, "Expected a fresh handoff")
                sock.sendall(media)
                status = stream.read(1)
            # A lookup must never repopulate a queue lost during reboot.
            require(status != SEND, "Daemon lost the queued offer")
            if status == QUEUED:
                return None
            require(status == CONFIRMED, "Daemon rejected or dropped the handoff")
            length = int.from_bytes(stream.read(4), "big")
            require(0 < length <= 8192, "Invalid receipt length")
            receipt = stream.read(length)
            require(len(receipt) == length, "Truncated receipt")
            result = json.loads(receipt)
            require(isinstance(result, dict), "Invalid receipt")
            return result


def check_spool(offer, receipt=None):
    database = (SPOOL / "transfers.sqlite3").as_uri() + "?mode=ro"
    with closing(sqlite3.connect(database, uri=True)) as db:
        db.row_factory = sqlite3.Row
        require(db.execute("SELECT count(*) FROM transfers").fetchone()[0] == len(ACCOUNTS),
                "Wrong total queue length")
        rows = db.execute("SELECT * FROM transfers WHERE session=?", (offer["session"],)).fetchall()
        require(len(rows) == 1, "Expected exactly one transfer per session")
        row = rows[0]
        api = db.execute("SELECT api FROM destination WHERE singleton=1").fetchone()
        require(api and api[0] == offer["api_base"], "Wrong pinned destination")
    reg = offer["registration"]
    stored = json.loads(row["registration"])
    require(row["session"] == offer["session"] and row["deadline"] == offer["deadline"],
            "Wrong queued session or deadline")
    require(row["size"] == reg["size_bytes"] and
            all(stored[key] == reg[key] for key in ("object_id", "size_bytes", "sha256")),
            "Queued registration mismatch")
    require(not any(SPOOL.glob("*.part")), "Partial media left in queue")
    if receipt is None:
        require(row["credential"] == offer["token"] and row["receipt"] is None,
                "Missing pending transfer credential or premature receipt")
        copy = SPOOL / (row["id"] + ".mp4")
        require(len(list(SPOOL.glob("*.mp4"))) == len(ACCOUNTS), "Missing or duplicate queued media")
        require(copy.stat().st_size == reg["size_bytes"] and
                hashlib.sha256(copy.read_bytes()).hexdigest() == reg["sha256"],
                "Queued media size or digest mismatch")
    else:
        require(row["credential"] is None, "Verified credential was retained")
        require(json.loads(row["receipt"]) == receipt, "Stored receipt mismatch")
        # The worker commits the receipt immediately before removing its copy.
        while any(SPOOL.glob("*.mp4")):
            time.sleep(0.1)


def participant(account, boot):
    require(os.geteuid() == pwd.getpwnam(account).pw_uid != 0, "Participant must be unprivileged")
    other = next(name for name in ACCOUNTS if name != account)
    for path in (FIXTURE / f"{other}.json", FIXTURE / f"{other}.mp4", SPOOL / "transfers.sqlite3"):
        try:
            path.read_bytes()
        except PermissionError:
            continue
        raise SystemExit("Another account's queue or local file was readable")
    offer = json.loads((FIXTURE / f"{account}.json").read_bytes())
    require(handoff(dict(offer, deadline=int(time.time()) - 1), probe=True) == b"\x03",
            "Expired handoff accepted")
    if boot == "1":
        media = (FIXTURE / f"{account}.mp4").read_bytes()
        require(handoff(offer, media) is None, "Offline upload was confirmed")
        require(handoff(offer) is None, "Offline retry was confirmed")
    else:
        while (receipt := handoff(offer)) is None:
            time.sleep(0.5)
        reg = offer["registration"]
        require(receipt["state"] == "verified" and
                all(receipt[key] == reg[key] for key in ("object_id", "size_bytes", "sha256")),
                "Verified receipt does not match the original media")
        integrity = receipt["integrity_verification"]
        checksum = integrity["storage_checksum"]
        require(integrity["object_size"] == integrity["whole_object_sha256"] == "provider_verified"
                and checksum["method"] == "provider_sha256_full_object"
                and checksum["value"] == reg["sha256"],
                "Storage provider did not confirm the direct upload size and digest")
        require(handoff(offer) == receipt, "Receipt changed on retry")
        # Even with the other object's public metadata, the caller cannot
        # retrieve its receipt using a different transfer capability.
        foreign = json.load(sys.stdin)
        foreign["token"] = offer["token"]
        require(handoff(foreign, probe=True) in (SEND, b"\x03"), "Cross-account receipt returned")
        print(json.dumps(receipt))


def main():
    boot = "2" if BOOT_ID.exists() else "1"
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(130)
    if len(sys.argv) == 2:
        participant(sys.argv[1], boot)
        return
    current = UUID(Path("/proc/sys/kernel/random/boot_id").read_text().strip())
    if boot == "2":
        require(UUID(BOOT_ID.read_text().strip()) != current, "Kernel did not reboot")
    # An authorized control invocation before graphical login must fail closed.
    result = subprocess.run([sys.executable, "/usr/local/bin/proctoringctl", "start", str(uuid4())],
                            capture_output=True, timeout=30)
    require(result.returncode == 1 and json.loads(result.stdout) == {"ok": False, "error": "not_ready"},
            "Pre-login broker did not deny start")
    offers = [json.loads((FIXTURE / f"{name}.json").read_bytes()) for name in ACCOUNTS]
    receipts = []
    for index, account in enumerate(ACCOUNTS):
        user = pwd.getpwnam(account)
        metadata = {key: val for key, val in offers[1-index].items() if key != "token"}
        result = subprocess.run([sys.executable, __file__, account], user=user.pw_uid, group=user.pw_gid,
                                extra_groups=os.getgrouplist(account, user.pw_gid), timeout=100,
                                input=json.dumps(metadata), text=True, stdout=subprocess.PIPE, check=True)
        receipts.append(json.loads(result.stdout) if boot == "2" else None)
    # Wait for the listener to finish discarding the final incomplete probe.
    require(handoff(offers[0]) == receipts[0], "Unexpected state after isolation probe")
    for offer, receipt in zip(offers, receipts):
        check_spool(offer, receipt)
    if boot == "1":
        BOOT_ID.write_text(str(current))
        os.sync()
    print(f"PROCTORING_BOOT_{boot}_OK", flush=True)


def timeout(signum, frame):
    raise SystemExit("Timed out waiting for transfer service or reconciliation")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        # Serial console output is collected by CI. Never echo offer contents.
        raise SystemExit(f"Transfer guest failed ({type(exc).__name__})") from None
