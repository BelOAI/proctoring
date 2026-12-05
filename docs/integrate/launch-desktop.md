# Launch the desktop recorder

The desktop owns capture and durable upload recovery. A host application checks
the participant's eligibility, then opens the installed app with the selected
entitlement ID. The ID is a signed grant selector, not a credential.

```html
<a href="proctoring://launch?entitlement_id=assignment-opaque-id">Start recording</a>
```

Build the link with `URLSearchParams` so IDs are encoded correctly. The example
helper is:

<<< ../../examples/docs/integrate/launch.ts{ts}

The participant signs in through the system browser. After the redirect, the
desktop submits admission using the participant grant and a durable UUID
idempotency key. A timeout can happen after the server has admitted the
participant but before the desktop receives its response. Retrying with the
same UUID returns the same session credential; generating a new key can create
a second admission.

Do not add tokens, session credentials, names, or other private values to the
deep link. The desktop stores its session credential in the operating system's
credential store. If your own client performs admission, protect that
credential using the same standard and persist the request UUID before its
first call.

The desktop link does not replace installation or provider registration.
Configure the public native client and callback URI as described in [connect an
identity provider](connect-identity-provider.md), then follow the [desktop
installation guide](../record/install-desktop.md).

For a test deployment, use the [recording walkthrough](../record/record-and-submit.md).
Then try the [runnable host review app](embed-review.md#run-the-example-against-a-test-deployment) to load that session as a reviewer.
