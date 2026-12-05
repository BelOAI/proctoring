# API and SDK reference

Use the versioned [release artifacts](releases.md) for SDK installs. The public API uses the `/v1` prefix.

| Reference | Browse | Download |
| --- | --- | --- |
| Toolkit HTTP API | [Rendered reference](/generated/http-api.html) | [OpenAPI YAML](openapi.yaml) |
| Private Hydra entitlement service | [Rendered reference](/generated/platform-entitlements.html) | [OpenAPI YAML](platform-entitlements.openapi.yaml) |

## Install the SDKs

From your application directory with Node.js and npm, install the two matching tarballs.

```sh
npm install \
  https://github.com/BelOAI/proctoring/releases/download/v0.1.4/beloai-proctoring-sdk-0.1.4.tgz \
  https://github.com/BelOAI/proctoring/releases/download/v0.1.4/beloai-proctoring-review-0.1.4.tgz
```

For Python 3.11+, run this inside a virtual environment.

```sh
python -m pip install \
  https://github.com/BelOAI/proctoring/releases/download/v0.1.4/beloai_proctoring_sdk-0.1.4-py3-none-any.whl
```

Use an origin such as `https://proctoring.example.com` with the SDKs. They append `/v1`. The desktop’s `PROCTORING_API_BASE` includes `/v1`.

- [TypeScript SDK](../sdks/typescript/README.md)
- [Python SDK](../sdks/python/README.md)
- [React Review](../sdks/react-review/README.md)
- [OIDC claims and scopes](oidc-claims.md)
- [Server configuration and environment](deploying.md#deployment-reference)
