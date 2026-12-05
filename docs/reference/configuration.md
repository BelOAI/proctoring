# Configuration reference

| What you configure | Source |
| --- | --- |
| API replicas, probes, resource limits, ingress, metrics, migrations, and optional components | [Helm chart values](../../deploy/chart/values.yaml) |
| OIDC issuer, audience, JWKS address, claim path, and allowed algorithms | Chart `oidc` values and [claims and scopes](claims-and-scopes.md) |
| PostgreSQL, session pepper, object storage, and LiveKit credentials | Runtime Secret created in [deploy with Helm](../operate/deploy-with-helm.md) |
| Build-time desktop issuer, client ID, and API base | [Configure the desktop build](../record/build-desktop.md#configure-the-build) |
| Model files and per-replica worker storage | [Set up the analysis worker](../operate/set-up-analysis-worker.md) |
| Trusted Hydra consent configuration and eligibility projection | [Set up the entitlement service](../operate/set-up-entitlement-service.md) |

The API defaults to `/healthz` and `/readyz` for liveness and readiness. When enabling metrics, configure the chart's metrics Secret and ServiceMonitor to match your Prometheus setup. Keep database backup and pepper restoration in the same recovery procedure.
