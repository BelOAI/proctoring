"""Right-size the existing local Kind workloads without changing their limits."""

import json
import subprocess
import sys
from pathlib import Path


SHARED = "beloai-local"
ENVOY = "envoy-gateway-system"
WORKLOADS = [
    (SHARED, "statefulset/postgres", "postgres", "192Mi"),
    (SHARED, "deployment/kratos", "kratos", "96Mi"),
    (SHARED, "deployment/web", "web", "160Mi"),
    (SHARED, "deployment/platform-proctoring-projection", "projection", "144Mi"),
    (SHARED, "deployment/documents-worker", "documents-worker", "192Mi"),
    (SHARED, "deployment/beloai-local-beloai-stack-proctoring-media", "livekit", "160Mi"),
    (SHARED, "deployment/beloai-local-beloai-stack-proctoring-media-redis", "redis", "48Mi"),
    (SHARED, "deployment/beloai-seaweedfs-all-in-one", "seaweedfs", "192Mi"),
    (SHARED, "deployment/valkey", "valkey", "32Mi"),
    (SHARED, "deployment/mailpit", "mailpit", "32Mi"),
    (SHARED, "deployment/user-docs", "user-docs", "32Mi"),
    (SHARED, "deployment/hydra", "hydra", "96Mi"),
]


def kubectl(namespace, *args):
    return subprocess.check_output(
        ["kubectl", "--context", "kind-beloai-local", "-n", namespace, *args],
        text=True,
    )


def save(report, values, key, previous):
    values.setdefault(key, previous)
    report.write_text(json.dumps(values, indent=2) + "\n")


def rollout(namespace, workload, timeout="120s"):
    print(kubectl(namespace, "rollout", "status", workload, f"--timeout={timeout}").strip(), flush=True)


def compact_gateway(report, saved):
    name = "deployment/envoy-gateway"
    obj = json.loads(kubectl(ENVOY, "get", name, "-o", "json"))
    spec = obj["spec"]
    previous = next(c for c in spec["template"]["spec"]["containers"] if c["name"] == "envoy-gateway")
    memory = previous["resources"]["requests"]["memory"]
    if memory != "112Mi":
        save(report, saved, f"{ENVOY}/{name}/envoy-gateway", memory)
        temporary = {"spec": {"strategy": {"rollingUpdate": {"maxSurge": 0, "maxUnavailable": 1}}}}
        kubectl(ENVOY, "patch", name, "--type=merge", "-p", json.dumps(temporary))
        kubectl(ENVOY, "set", "resources", name, "-c", "envoy-gateway", "--requests=memory=112Mi")
        rollout(ENVOY, name, "240s")
        kubectl(ENVOY, "patch", name, "--type=merge",
                "-p", json.dumps({"spec": {"strategy": spec["strategy"]}}))

    proxy = "envoyproxy/local-nodeports"
    spec = json.loads(kubectl(ENVOY, "get", proxy, "-o", "json"))["spec"]
    deployment = spec["provider"]["kubernetes"]["envoyDeployment"]
    override = deployment["patch"]["value"]["spec"]
    envoy = next(c for c in override["template"]["spec"]["containers"] if c["name"] == "envoy")
    requests = envoy.setdefault("resources", {}).setdefault("requests", {})
    if requests.get("memory") == "160Mi":
        return
    save(report, saved, f"{ENVOY}/{proxy}/envoy", requests.get("memory"))
    requests["memory"] = "160Mi"
    strategy = override.get("strategy")
    override["strategy"] = {"rollingUpdate": {"maxSurge": 0, "maxUnavailable": 1}}
    patch = {"spec": {"provider": {"kubernetes": {"envoyDeployment": deployment}}}}
    kubectl(ENVOY, "patch", proxy, "--type=merge", "-p", json.dumps(patch))
    selector = "gateway.envoyproxy.io/owning-gateway-name=shared"
    names = kubectl(ENVOY, "get", "deployments", "-l", selector, "-o", "name").splitlines()
    if len(names) != 1:
        raise RuntimeError("Expected one shared Envoy deployment in the local cluster.")
    # Wait for the controller to publish the change before waiting for its rollout.
    kubectl(ENVOY, "wait", names[0], "--timeout=120s",
            "--for=jsonpath={.spec.strategy.rollingUpdate.maxSurge}=0")
    rollout(ENVOY, names[0], "480s")
    override["strategy"] = strategy
    kubectl(ENVOY, "patch", proxy, "--type=merge", "-p", json.dumps(patch))


def compact(report):
    saved = json.loads(report.read_text()) if report.exists() else {}
    pending = []
    for namespace, workload, container, request in WORKLOADS:
        spec = json.loads(kubectl(namespace, "get", workload, "-o", "json"))["spec"]
        item = next(c for c in spec["template"]["spec"]["containers"] if c["name"] == container)
        previous = item["resources"]["requests"]["memory"]
        if previous != request:
            save(report, saved, f"{namespace}/{workload}/{container}", previous)
            print(kubectl(namespace, "set", "resources", workload, "-c", container,
                          f"--requests=memory={request}").strip(), flush=True)
        try:
            rollout(namespace, workload, "15s")
        except subprocess.CalledProcessError:
            # A previously pending workload can claim the departing pod's
            # reservation. Continue making room before waiting on readiness.
            pending.append((namespace, workload))

    # Envoy Gateway owns its generated data plane Deployment.
    compact_gateway(report, saved)
    for namespace, workload in pending:
        rollout(namespace, workload)


if __name__ == "__main__":
    compact(Path(sys.argv[1]))
