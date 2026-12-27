# Connect an identity provider

Proctoring Toolkit trusts a signed access token from your OpenID Connect (OIDC)
provider. Your platform remains responsible for eligibility, consent,
reviewer assignment, and deciding which grant each principal receives.

## Configure the API and native client

Set the API's `OIDC_ISSUER`, `OIDC_AUDIENCE`, and `OIDC_JWKS_URL` to match the
provider's issuer, the audience in its access tokens, and its published key
set. The default claim path is `ext.proctoring`; configure the same path in the
[installation configuration](../record/repack.md) if you change it. The API defaults to RS256. Set `OIDC_ALLOWED_ALGORITHMS` explicitly if your provider uses RS384 or RS512.

Register the desktop as a **public native application** with Authorization
Code and PKCE S256, the `openid` scope, no token endpoint client secret, and
this exact redirect URI:

```text
proctoring://oauth/callback
```

For portable clients, register an additional IPv4 loopback redirect
`http://127.0.0.1:{port}/oauth/callback` with a dynamic port. The desktop
binds only to the loopback address. Keep the path fixed.

The desktop reads the issuer's discovery document and opens the system browser.
The browser redirects back to the installed application after sign-in. A host
web app should use a separate OIDC client for its own login; do not reuse a
desktop client secret or place a bearer token in a URL.

## Issue one role grant per token

Construct grants from the authenticated subject and your current authorization
store, then have the provider sign the access token. The example returns one
role-specific claim at a time; it does not create or sign a JWT.

<<< ../../examples/docs/integrate/claims.ts{ts}

Typical roles are:

| Principal | Entitlement kind | Typical scopes | Where the token belongs |
| --- | --- | --- | --- |
| Participant | `participant` | `session:create`, `session:write`, `evidence:write` | The desktop uses it for admission. |
| Reviewer | `reviewer` | `review:read`, optionally `review:annotate` | The host backend uses it to load review data. |
| Projection worker | `service` | `projection:read` | The host backend uses it to consume changes. |

Grant each principal only the scopes and collection or session assignment it
needs. A `null` reviewer `session_id` grants collection-level review. Keep
participant identity fields in your platform; use an opaque `host_reference`
for correlation. The API checks the issuer, audience, signature, expiry,
subject, key ID, and claim shape. It does not decide whether your policy should
have granted access.

For the field rules and deadline constraints, see [claims and scopes](../reference/claims-and-scopes.md).

Use the [pinned SDK downloads](../reference/downloads.md#install-the-sdks) to
install the TypeScript, React, or Python package for the documented release.

## Managed Linux workstations

For a registered machine, enable a separate trusted device issuer. The external registration script writes a private `/etc/proctoring/machine.json` file. Only the system broker reads the confidential client secret. The machine uses a signed `machine` grant without browser sign-in. See the [machine file, provider settings, boot check and SSH commands](https://github.com/BelOAI/proctoring/blob/main/deploy/linux/README.md#managed-recording-over-ssh). The systemd archive includes the guide and sample file.
