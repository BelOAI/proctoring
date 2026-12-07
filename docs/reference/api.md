# API and SDK reference

The server exposes session admission, evidence, change-feed, and review operations at `/v1`. The optional entitlement service uses a separate private API for the trusted Hydra consent hook.

The OpenAPI link and generated reference follow the current source checkout.
This checkout may contain unreleased `/v1` changes; use them only with a server,
chart, and SDK release that includes the same contract. The pinned published
release remains listed in [release downloads](downloads.md).

| API | Browse | Download |
| --- | --- | --- |
| Proctoring Toolkit API | [HTTP API reference](/generated/http-api.html) | [Toolkit OpenAPI specification](../openapi.yaml) |
| Hydra entitlement service | [Entitlement service API reference](/generated/platform-entitlements.html) | [Entitlement OpenAPI specification](../platform-entitlements.openapi.yaml) |

Use the API origin, such as `https://proctoring.example.com`, when initializing the TypeScript or Python SDK. Each SDK adds the `/v1` prefix. Set the desktop variable `PROCTORING_API_BASE` to the full prefix, such as `https://proctoring.example.com/v1`.

- [Install the SDKs](downloads.md#install-the-sdks)
- [Set up access tokens](claims-and-scopes.md)
- [Connect the React review workspace](../integrate/embed-review.md)
