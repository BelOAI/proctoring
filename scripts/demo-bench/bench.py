#!/usr/bin/env python3
"""Run the real Proctoring/Hydra demo in an existing or disposable Kind cluster."""

import argparse
import contextlib
import hashlib
import json
import os
import platform
import secrets
import shutil
import socket
import sqlite3
import subprocess
import tarfile
import tempfile
import time
import urllib.request
import uuid
from pathlib import Path
from string import Template


HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
NAME = "proctoring-bench"
LOCAL = "kind-beloai-local"
API = "http://127.0.0.1:18080"
ISSUER = "http://127.0.0.1:14444"
LOGIN = "http://127.0.0.1:18082"
IMAGE = "proctoring-bench-api:workspace"
SERVICES = [("hydra", "14444:4444", ISSUER + "/.well-known/openid-configuration"),
            ("identity", "18082:8082", LOGIN + "/healthz"),
            ("proctoring-api", "18080:8080", API + "/readyz")]


def run(*command, **kwargs):
    return subprocess.run(command, check=True, text=True, **kwargs)


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as file:
        while chunk := file.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


class Bench:
    def __init__(self, context):
        if not context.startswith("kind-"):
            raise ValueError("The demo can only run against an explicit Kind context.")
        self.context = context
        self.namespace = NAME
        self.db_namespace = "beloai-local" if context == LOCAL else NAME

    def kubectl(self, *args, namespace=None, **kwargs):
        return run("kubectl", "--context", self.context, "-n", namespace or self.namespace,
                   *args, **kwargs).stdout

    def apply(self, content):
        self.kubectl("apply", "-f", "-", input=content)

    def secret(self, name, generate):
        existing = self.kubectl("get", "secret", name, "--ignore-not-found", "-o", "json",
                                capture_output=True)
        if existing:
            import base64
            return {key: base64.b64decode(value).decode()
                    for key, value in json.loads(existing)["data"].items()}
        values = generate()
        # Use create so disposable DB passwords are only stored in Secret.data,
        # outside a kubectl last-applied-configuration annotation.
        self.kubectl("create", "-f", "-", input=json.dumps({
            "apiVersion": "v1", "kind": "Secret", "metadata": {"name": name},
            "type": "Opaque", "stringData": values,
        }))
        return values

    def ready(self, *deployments):
        for name in deployments:
            generation = self.kubectl("get", name, "-o", "jsonpath={.metadata.generation}", capture_output=True)
            self.kubectl("wait", name, "--timeout=480s",
                         f"--for=jsonpath={{.status.observedGeneration}}={generation}")
            self.kubectl("wait", name, "--timeout=480s", "--for=jsonpath={.status.updatedReplicas}=1")
            self.kubectl("wait", "--for=condition=Available", name, "--timeout=480s")

    def sql(self, statement, database="postgres"):
        return self.kubectl(
            "--request-timeout=35s", "exec", "-i", "statefulset/postgres", "--", "sh", "-ec",
            'exec psql -X -qAt -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$1"', "psql",
            database, namespace=self.db_namespace, input=statement, capture_output=True,
        )

    def initialize_database(self):
        db_host = f"postgres.{self.db_namespace}.svc.cluster.local"
        dbs = {"hydra": ("proctoring_demo_hydra", "proctoring_demo_hydra"),
               "migration": ("proctoring_demo_owner", "proctoring_demo"),
               "proctoring-api": ("proctoring_demo_api", "proctoring_demo")}
        urls = {}
        setup = []
        for name, (user, database) in dbs.items():
            password = self.secret("database-" + name, lambda: {"password": secrets.token_hex(24)})["password"]
            if len(password) != 48 or any(char not in "0123456789abcdef" for char in password):
                raise ValueError("Unexpected demo database secret format.")
            setup.append(rf"""
                SELECT 'CREATE ROLE {user} LOGIN'
                WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '{user}') \gexec
                ALTER ROLE {user} PASSWORD '{password}';
                """)
            if name != "proctoring-api":
                setup.append(rf"""
                    SELECT 'CREATE DATABASE {database} OWNER {user}'
                    WHERE NOT EXISTS (SELECT FROM pg_database WHERE datname = '{database}') \gexec
                    REVOKE CONNECT ON DATABASE {database} FROM PUBLIC;
                    """)
            urls[name] = f"postgres://{user}:{password}@{db_host}:5432/{database}?sslmode=disable"
        self.sql("\n".join(setup))
        self.sql("""
            GRANT CONNECT ON DATABASE proctoring_demo TO proctoring_demo_api;
            GRANT USAGE ON SCHEMA public TO proctoring_demo_api;
            ALTER DEFAULT PRIVILEGES FOR ROLE proctoring_demo_owner IN SCHEMA public
              GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO proctoring_demo_api;
            ALTER DEFAULT PRIVILEGES FOR ROLE proctoring_demo_owner IN SCHEMA public
              GRANT USAGE, SELECT ON SEQUENCES TO proctoring_demo_api;
            """, "proctoring_demo")
        self.secret("hydra", lambda: {"DSN": urls["hydra"], "SECRETS_SYSTEM": secrets.token_hex(32)})
        self.secret("migration", lambda: {"DATABASE_URL": urls["migration"]})
        self.secret("proctoring-api", lambda: {
            "DATABASE_URL": urls["proctoring-api"], "SESSION_CREDENTIAL_PEPPER": secrets.token_hex(32),
            "ANALYSIS_WORKER_SECRET": secrets.token_hex(32), "LIVEKIT_API_SECRET": secrets.token_hex(32),
            "S3_ACCESS_KEY_ID": "demo", "S3_SECRET_ACCESS_KEY": secrets.token_hex(24),
        })
        self.secret("identity", lambda: {"DEMO_PASSWORD": secrets.token_urlsafe(24)})

    def up(self, services_only, supplied_image, build, host_build):
        if self.context != LOCAL:
            clusters = run("kind", "get", "clusters", capture_output=True).stdout.splitlines()
            if self.context[5:] not in clusters:
                run("kind", "create", "cluster", "--name", self.context[5:], "--wait", "120s")

        self.apply(json.dumps({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": NAME}}))
        if self.context != LOCAL:
            self.secret("postgres", lambda: {"POSTGRES_USER": "postgres",
                                             "POSTGRES_PASSWORD": secrets.token_hex(24)})
            self.apply((HERE / "postgres.yaml").read_text())
        self.kubectl("rollout", "status", "statefulset/postgres", "--timeout=180s",
                     namespace=self.db_namespace)
        self.initialize_database()
        fixtures = {name: (HERE / name).read_text() for name in ("identity.py", "relay.py")}
        fixture_hash = hashlib.sha256(json.dumps(fixtures).encode()).hexdigest()[:16]
        self.apply(json.dumps({"apiVersion": "v1", "kind": "ConfigMap",
                               "metadata": {"name": "fixtures"}, "data": fixtures}))
        self.apply(Template((HERE / "services.yaml").read_text()).substitute(fixture_hash=fixture_hash))
        if services_only:
            self.ready("deployment/hydra", "deployment/identity", "deployment/storage")
            return

        if build:
            build_server(supplied_image, host_build)
        digest = run("docker", "image", "inspect", supplied_image, "--format", "{{.Id}}",
                     capture_output=True).stdout.strip().removeprefix("sha256:")[:16]
        image = f"proctoring-bench-api:{digest}"
        run("docker", "tag", supplied_image, image)
        load_image(self.context[5:], image)
        name = f"migrate-{digest[:8]}-{secrets.token_hex(4)}"
        self.apply(json.dumps({
            "apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": name},
            "spec": {"backoffLimit": 3, "ttlSecondsAfterFinished": 3600, "template": {"spec": {
                "restartPolicy": "Never", "automountServiceAccountToken": False,
                "containers": [{"name": "migrate", "image": image, "imagePullPolicy": "Never",
                                "args": ["migrate"], "envFrom": [{"secretRef": {"name": "migration"}}],
                                "resources": {"requests": {"memory": "32Mi", "cpu": "25m"},
                                              "limits": {"memory": "384Mi"}}}],
            }}},
        }))
        self.kubectl("wait", "--for=condition=complete", f"job/{name}", "--timeout=300s")
        self.ready("deployment/hydra", "deployment/identity")
        issuer = self.discovered_issuer()
        self.apply(Template((HERE / "api.yaml").read_text()).substitute(
            fixture_hash=fixture_hash, image=image, issuer=issuer))
        self.ready("deployment/proctoring-api", "deployment/storage")
        if self.context == LOCAL:
            self.kubectl("rollout", "status", "deployment/hydra", "--timeout=120s",
                         namespace=self.db_namespace)

    def discovered_issuer(self):
        discovery = self.kubectl("exec", "deployment/identity", "--", "python", "-c",
                                 "import urllib.request; print(urllib.request.urlopen("
                                 "'http://hydra:4444/.well-known/openid-configuration').read().decode())",
                                 capture_output=True)
        issuer = json.loads(discovery)["issuer"]
        if issuer not in (ISSUER, ISSUER + "/"):
            raise ValueError("Hydra discovery did not advertise the bench loopback issuer.")
        return issuer

    def inspect(self, session):
        session = uuid.UUID(session)
        return self.sql(f"""
            SELECT json_build_object(
              'observedAt', clock_timestamp(),
              'session', (SELECT json_build_object('id', id, 'status', status,
                             'hostReference', host_reference, 'collectionId', collection_id) FROM sessions WHERE id = '{session}'),
              'objects', COALESCE((SELECT json_agg(json_build_object(
                'id', object_id, 'source', source_id, 'sha256', sha256, 'size', size_bytes,
                'verifiedAt', verified_at, 'mediaStatus', media_validation_status) ORDER BY source_id, segment_index)
                FROM evidence_objects WHERE session_id = '{session}' AND state = 'verified'), '[]'),
              'manifest', (SELECT to_jsonb(m) FROM session_manifests m WHERE session_id = '{session}')
            );
            """, "proctoring_demo").strip()

    def test(self, app, report, build_app):
        password = self.secret("identity", lambda: {})["DEMO_PASSWORD"]
        report.mkdir(parents=True, exist_ok=True)
        with (report / "bench-pods.txt").open("w") as output:
            self.kubectl("get", "pods", "-o", "wide", stdout=output)
        if self.context == LOCAL:
            with (report / "shared-hydra.txt").open("w") as output:
                self.kubectl("get", "deployment/hydra", "-o", "wide",
                             namespace=self.db_namespace, stdout=output)
        with tempfile.TemporaryDirectory(prefix="proctoring-demo-") as directory:
            state = Path(directory)
            media_fixture(state)
            env = dict(os.environ, VITE_TAURI_WDIO="1", PROCTORING_OIDC_ISSUER=self.discovered_issuer(),
                       PROCTORING_OIDC_CLIENT_ID=NAME, PROCTORING_OIDC_AUDIENCE=NAME,
                       PROCTORING_API_BASE=API + "/v1", PROCTORING_KEYRING_SERVICE="dev.proctoring.demo-bench",
                       PROCTORING_DEMO_KEYRING_SERVICE=f"dev.proctoring.demo-bench.{uuid.uuid4().hex}",
                       PROCTORING_DEMO_STATE=str(state), PROCTORING_DEMO_REPORT=str(report),
                       PROCTORING_DEMO_CONTEXT=self.context, PROCTORING_DEMO_PASSWORD=password)
            if build_app:
                run("bash", str(HERE / "install.sh"), str(state), env=env, cwd=REPO)
                app = (state / "installed-executable").read_text().strip()
            if not app:
                raise ValueError("Pass --build-app or --app /path/to/installed/qualification/executable.")
            env["PROCTORING_WDIO_APPLICATION"] = str(Path(app).resolve())
            app_digest = sha256(Path(app))
            deployments = json.loads(self.kubectl("get", "deployments", "-o", "json", capture_output=True))
            (report / "build.json").write_text(json.dumps({
                "source": run("git", "rev-parse", "HEAD", cwd=REPO, capture_output=True).stdout.strip(),
                "dirtyWorkspace": bool(run("git", "status", "--porcelain", cwd=REPO, capture_output=True).stdout),
                "appSha256": app_digest, "kubeContext": self.context,
                "images": {item["metadata"]["name"]: [c["image"] for c in
                           item["spec"]["template"]["spec"]["containers"]] for item in deployments["items"]},
            }, indent=2) + "\n")
            # The first recording deliberately starts with no listener on the
            # storage port. Reserve the bench ports against accidental reuse.
            for port in (14444, 18080, 18082, 19090):
                with socket.socket() as probe:
                    probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                    try:
                        probe.bind(("127.0.0.1", port))
                    except OSError:
                        raise RuntimeError(f"The demo loopback port {port} is already in use.") from None
            with contextlib.ExitStack() as stack:
                for service, ports, health in SERVICES:
                    log = stack.enter_context((report / f"{service}-forward.log").open("w"))
                    process = subprocess.Popen(
                        ["kubectl", "--context", self.context, "-n", NAME, "port-forward",
                         "--address", "127.0.0.1", "service/" + service, ports],
                        stdout=log, stderr=subprocess.STDOUT,
                    )
                    stack.callback(stop, process)
                    wait_for(health, process)
                run("npx", "wdio", "run", "wdio.installed-e2e.conf.mjs", "--spec",
                    "./test/installed-e2e/demo-bench.spec.mjs", cwd=REPO / "desktop", env=env)


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def load_image(cluster, image):
    nodes = run("kind", "get", "nodes", "--name", cluster, capture_output=True).stdout.splitlines()
    if not nodes:
        raise RuntimeError(f"No nodes found for Kind cluster {cluster}.")
    target = run("docker", "image", "inspect", image, "--format", "{{.Os}}/{{.Architecture}}",
                 capture_output=True).stdout.strip()
    destinations = []
    for node in nodes:
        images = run("docker", "exec", node, "ctr", "-n", "k8s.io", "images", "list", "-q",
                     capture_output=True).stdout.splitlines()
        if not {image, f"docker.io/library/{image}", f"docker.io/{image}"}.intersection(images):
            destinations.append(node)
    if not destinations:
        return

    # Use the node's ctr, which understands that node's containerd version.
    with tempfile.TemporaryFile() as archive:
        run("docker", "save", image, stdout=archive)
        for node in destinations:
            contents = run("docker", "exec", node, "ctr", "-n", "k8s.io", "content", "list", "-q",
                           capture_output=True).stdout.splitlines()
            with missing_image_layers(archive, set(contents)) as layers:
                run("docker", "exec", "-i", node, "ctr", "-n", "k8s.io", "images", "import",
                    "--platform", target, "--no-unpack", "-", stdin=layers)


@contextlib.contextmanager
def missing_image_layers(archive, existing):
    archive.seek(0)
    with tarfile.open(fileobj=archive) as source:
        names = set(source.getnames())
        cached = {f"blobs/sha256/{digest[7:]}" for digest in existing if digest.startswith("sha256:")}
        if {"oci-layout", "index.json"} <= names and cached.intersection(names):
            # OCI import resolves the omitted blobs from containerd's content store.
            with tempfile.TemporaryFile() as filtered:
                with tarfile.open(fileobj=filtered, mode="w") as destination:
                    for member in source:
                        if member.name not in cached and member.name != "manifest.json":
                            destination.addfile(member, source.extractfile(member) if member.isfile() else None)
                filtered.seek(0)
                yield filtered
        else:
            archive.seek(0)
            yield archive


def build_server(image, host_build):
    dockerfile = REPO / "services/server/Dockerfile"
    if not host_build:
        run("docker", "build", "-t", image, "-f", str(dockerfile), str(REPO))
        return
    architecture = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64"}[platform.machine()]
    target = architecture + "-unknown-linux-gnu"
    build_root = REPO / "target"
    env = dict(os.environ, CARGO_TARGET_DIR=str(build_root), CARGO_PROFILE_DEV_DEBUG="0",
               CARGO_PROFILE_DEV_STRIP="debuginfo", CARGO_INCREMENTAL="0")
    run("cargo", "zigbuild", "--locked", "--target", target + ".2.36", "-p", "proctoring-server",
        "-j", "5", cwd=REPO, env=env)
    with tempfile.TemporaryDirectory(prefix="proctoring-api-image-") as directory:
        shutil.copy2(build_root / target / "debug/proctoring-server", directory)
        run("docker", "build", "--platform", f"linux/{'arm64' if architecture == 'aarch64' else 'amd64'}",
            "--target", "host-built", "-t", image, "-f", str(dockerfile), directory)


def wait_for(url, process):
    for _ in range(35):
        if process.poll() is not None:
            raise RuntimeError(f"Port-forward exited while waiting for {url}")
        try:
            with urllib.request.urlopen(url, timeout=2):
                return
        except OSError:
            time.sleep(1)
    raise RuntimeError(f"Port-forward did not become ready: {url}")


def media_fixture(state):
    for name, source in [("display", "testsrc2"), ("camera", "smptebars")]:
        run("ffmpeg", "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i",
            f"{source}=size=320x180:rate=30", "-t", "3", "-c:v", "libx264", "-threads", "1",
            "-pix_fmt", "yuv420p", "-preset", "veryfast", "-g", "30", "-bf", "0",
            "-movflags", "+frag_keyframe+empty_moov+default_base_moof", str(state / f"{name}.mp4"))
    run("ffmpeg", "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i",
        "sine=frequency=440:sample_rate=48000", "-t", "3", "-c:a", "aac",
        "-movflags", "+frag_keyframe+empty_moov+default_base_moof", str(state / "microphone.mp4"))


def inspect_journal(state, session):
    path = state.resolve() / "proctoring.sqlite3"
    with contextlib.closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        db.row_factory = sqlite3.Row
        rows = db.execute("""
            SELECT object_id AS id, source_id AS source, size_bytes AS size, sha256, state,
                   upload_attempts, last_error IS NOT NULL AS had_upload_error, confirmed_at,
                   relative_path FROM local_segments WHERE session_id = ? ORDER BY source_id, segment_index
            """, (session,)).fetchall()
        objects = []
        for row in rows:
            item = dict(row)
            if item["state"] == "confirmed":
                media = path.parent / "evidence" / item["relative_path"]
                item["fileSize"] = media.stat().st_size
                item["fileSha256"] = sha256(media)
            del item["relative_path"]
            objects.append(item)
        manifest = db.execute("SELECT * FROM local_manifests WHERE session_id = ?", (session,)).fetchone()
        queued = db.execute("SELECT 1 FROM local_submission_requests WHERE session_id = ?", (session,)).fetchone()
    return {"objects": objects, "manifest": dict(manifest) if manifest else None, "queued": bool(queued)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--context", default=LOCAL)
    commands = parser.add_subparsers(dest="command", required=True)
    up = commands.add_parser("up")
    up.add_argument("--services-only", action="store_true")
    commands.add_parser("inspect").add_argument("session")
    journal = commands.add_parser("journal")
    journal.add_argument("state", type=Path)
    journal.add_argument("session")
    test = commands.add_parser("test")
    journey = commands.add_parser("run")
    journey.add_argument("--compact", action="store_true",
                         help="right-size the workloads of kind-beloai-local before deployment")
    for command in (up, journey):
        build = command.add_mutually_exclusive_group()
        build.add_argument("--image-ready", action="store_true")
        build.add_argument("--host-build", action="store_true",
                           help="cross-compile on the host with cargo-zigbuild and package the Linux binary")
        command.add_argument("--image", default=IMAGE)
    for command in (test, journey):
        app = command.add_mutually_exclusive_group(required=True)
        app.add_argument("--app")
        app.add_argument("--build-app", action="store_true")
        command.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    bench = Bench(args.context)
    if args.command == "up":
        bench.up(args.services_only, args.image, not args.image_ready, args.host_build)
    elif args.command == "inspect":
        print(bench.inspect(args.session))
    elif args.command == "journal":
        print(json.dumps(inspect_journal(args.state, str(uuid.UUID(args.session)))))
    elif args.command == "test":
        bench.test(args.app, args.report.resolve(), args.build_app)
    elif args.command == "run":
        report = args.report.resolve()
        report.mkdir(parents=True, exist_ok=True)
        if args.compact:
            if args.context != LOCAL:
                parser.error("--compact applies only to kind-beloai-local")
            from compact import compact
            compact(report / "compact-original-requests.json")
        bench.up(False, args.image, not args.image_ready, args.host_build)
        bench.test(args.app, report, args.build_app)


if __name__ == "__main__":
    main()
