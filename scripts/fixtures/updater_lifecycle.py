"""Exercise the Linux updater's ELF replacement and recovery on a private HTTPS feed."""
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import ssl
import subprocess
import sys
import tarfile
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[2]
NATIVE = ROOT / "desktop" / "src-tauri"
VERSIONS = ("1.0.0", "1.1.0", "1.1.1")


def digest(file):
    with file.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def encoded(file):
    return base64.b64encode(file.read_bytes()).decode("ascii")


def build(root):
    packages = {}
    for version in VERSIONS:
        subprocess.run([
            "cargo", "build", "--locked", "--manifest-path", NATIVE / "Cargo.toml",
            "--bin", "proctoring-desktop", "--features", "ci-updater-qualification",
        ], env=dict(os.environ, PROCTORING_FIXTURE_VERSION=version), check=True)
        packages[version] = root / f"desktop-{version}"
        shutil.copy2(NATIVE / "target/debug/proctoring-desktop", packages[version])
    if len({digest(file) for file in packages.values()}) != len(VERSIONS):
        raise ValueError("Expected distinct client binaries")
    return packages


def credentials(root):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, stderr=subprocess.PIPE)

    openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-nodes", "-days", "1", "-subj", "/CN=Disposable CI root", "-keyout", "ca.key",
            "-out", "ca.crt", "-addext", "basicConstraints=critical,CA:TRUE")
    openssl("req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-nodes", "-subj", "/CN=127.0.0.1", "-keyout", "feed.key", "-out", "feed.csr")
    (root / "ext").write_text("subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n")
    openssl("x509", "-req", "-in", "feed.csr", "-CA", "ca.crt", "-CAkey", "ca.key",
            "-CAcreateserial", "-days", "1", "-extfile", "ext", "-out", "feed.crt")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / "feed.crt", root / "feed.key")
    for key in ("trusted", "foreign"):
        subprocess.run(["minisign", "-G", "-W", "-p", f"{key}.pub", "-s", f"{key}.key"],
                       cwd=root, check=True, stdout=subprocess.DEVNULL)
    return context


def sign(root, package, version, key="trusted"):
    signature = root / "package.sig"
    subprocess.run(["minisign", "-S", "-s", root / f"{key}.key", "-m", package,
                    "-x", signature, "-t", f"file:{package.name}\tversion:{version}"], check=True)
    return encoded(signature)


class Feed(BaseHTTPRequestHandler):
    def do_GET(self):
        server = self.server
        server.requests.append(self.path)
        if self.path == server.endpoint:
            content = json.dumps(server.offer).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(content)))
            self.end_headers()
            self.wfile.write(content)
        elif self.path == "/download":
            self.send_response(200)
            self.send_header("Content-Length", str(server.package.stat().st_size))
            self.end_headers()
            with server.package.open("rb") as src:
                if server.interrupt:
                    self.wfile.write(src.read(65536))
                    self.close_connection = True
                else:
                    shutil.copyfileobj(src, self.wfile)
        else:
            self.send_error(404)


def qualify(root, packages, server):
    installed = root / "installed"
    installed.mkdir()
    (installed / "src-tauri").mkdir()
    client = installed / "proctoring-desktop"
    original, newer, recovery = VERSIONS
    shutil.copy2(packages[original], client)
    origin = f"https://127.0.0.1:{server.server_port}"
    template = origin + "/{channel}/{{target}}/{{arch}}/{{current_version}}"
    subprocess.run([sys.executable, ROOT / "desktop/scripts/generate-updater-config.py", "staging"],
                   env=dict(os.environ, PROCTORING_UPDATER_PUBLIC_KEY=encoded(root / "trusted.pub"),
                            PROCTORING_UPDATE_ENDPOINT_TEMPLATE=template), cwd=installed, check=True)

    def probe(command, version, expected):
        result = subprocess.run([client, "--ci-updater-lifecycle", command], cwd=installed,
                                env=dict(os.environ, SSL_CERT_FILE=str(root / "ca.crt")),
                                stdout=subprocess.PIPE, check=True, timeout=90)
        info = json.loads(result.stdout)
        if info["status"] != expected or info["version"] != version or digest(client) != hashes[version]:
            raise ValueError(f"Unexpected {command} result for {version}: {info}")
        return info["recording"]

    hashes = {version: digest(package) for version, package in packages.items()}
    queued = probe("seed", original, "seed")
    cases = []
    # A signed archive with no application exercises restoration after the
    # original executable has already moved aside inside Update::install.
    broken = root / "broken.tar.gz"
    with tarfile.open(broken, "w:gz") as archive:
        archive.add(root / "trusted.pub", arcname="readme.txt")
    current = original
    for case, offered, expected in [
        ("invalid-feed", newer, "invalid-feed"),
        ("truncated-download", newer, "interrupted"),
        ("foreign-key", newer, "untrusted"),
        ("substituted-version", newer, "substituted"),
        ("upgrade", newer, "relaunched"),
        ("downgrade", original, "no-offer"),
        ("broken-install", recovery, "restored"),
        ("forward-recovery", recovery, "relaunched"),
    ]:
        server.requests = []
        server.endpoint = f"/staging/linux/x86_64/{current}"
        server.interrupt = case == "truncated-download"
        server.package = broken if case == "broken-install" else packages[offered]
        signature = sign(root, server.package, offered, "foreign" if case == "foreign-key" else "trusted")
        server.offer = {
            "url": origin + "/download", "signature": signature,
            "version": "1.2.0" if case == "substituted-version" else offered,
        }
        if case == "invalid-feed":
            del server.offer["url"]
        after = offered if expected == "relaunched" else current
        if probe("update", after, expected) != queued or probe("inspect", after, "inspect") != queued:
            raise ValueError(f"{case} lost or changed queued evidence")
        requests = [server.endpoint] + ([] if case in ("invalid-feed", "downgrade") else ["/download"])
        if server.requests != requests:
            raise ValueError(f"{case} unexpected feed requests {server.requests}")
        print(f"{case} passed, {after} retained the original queue", flush=True)
        cases.append({"case": case, "from": current, "to": after, "result": expected,
                      "payload_sha256": digest(server.package), "installed_sha256": digest(client)})
        current = after
    return {"platform": "linux-x64", "source_sha": os.environ["GITHUB_SHA"],
            "scope": "disposable-headless-desktop-elf", "packages": hashes,
            "queued_media_sha256": queued["sha256"], "cases": cases}


def main():
    os.umask(0o077)
    temp = Path(os.environ["RUNNER_TEMP"])
    with tempfile.TemporaryDirectory(dir=temp) as directory:
        root = Path(directory)
        packages = build(root)
        with ThreadingHTTPServer(("127.0.0.1", 0), Feed) as server:
            server.socket = credentials(root).wrap_socket(server.socket, server_side=True)
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
            try:
                report = qualify(root, packages, server)
            finally:
                server.shutdown()
                worker.join()
    (temp / "updater-lifecycle.json").write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
