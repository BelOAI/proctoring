# Managed Proctoring on Linux x86-64

The optional transfer service runs on systemd hosts. For automated recording also install the control and graphical recorder units below. It transfers finalized fragments accepted over a local Unix socket after the participant exits. Recording, consent, events and final submission remain in the desktop app. Keep the original account, journal and media until the client has reconciled all receipts.

## Fresh installation

Use the service archive from the same verified release as the desktop app. Verify its SHA-256 against the authenticated release checksum list. Extract to an empty directory. Inspect `transfer-build.json` for the commit, binary and unit digests. The prebuilt executable targets x86-64 Linux with glibc 2.35 or newer. Check the target system's service manager and runtime before rollout.

Run these commands from the extracted directory on a clean workstation. Set `DESKTOP_USER` to the trusted local desktop account. Edit the example to use the **exact** public HTTPS `api_base` from the installation profile, including `/v1`. Do not put a user credential in this file.

```sh
cp transfer.env.example transfer.env
"${EDITOR:-vi}" transfer.env
sudo groupadd --system proctoring-upload
sudo useradd --system --gid proctoring-upload --no-create-home --shell /usr/sbin/nologin proctoring-transfer
sudo install -D -m 0755 proctoring-transferd /usr/local/libexec/proctoring-transferd
sudo install -D -m 0644 proctoring-transfer.service /etc/systemd/system/proctoring-transfer.service
sudo install -D -m 0600 transfer.env /etc/proctoring/transfer.env
sudo usermod -aG proctoring-upload "${DESKTOP_USER:?set DESKTOP_USER to a trusted local login}"
sudo systemctl daemon-reload
sudo systemctl enable --now proctoring-transfer.service
systemctl is-active proctoring-transfer.service
```

Sign out and back in for group membership to take effect. Set `managed_linux` to `true` when provisioning that workstation's client. Ordinary DEB, RPM, AppImage and portable installations default to direct uploads. Installing this service alone does not change their behavior.

## Operations

The service account owns the private queue in `/var/lib/proctoring-transfer`. Only the service and upload group can connect to `/run/proctoring-transfer/transfer.sock`. Group members can consume the shared quota. Use a dedicated machine or trusted login cohort for each installation. The default quota is 20 GiB. Allow for a second copy of pending files in addition to the participant's local queue.

Inspect service health with `systemctl status proctoring-transfer` and `sudo journalctl -u proctoring-transfer`. If a handoff fails, retain the participant's files and restore the service. The client retries. A queued response confirms handoff only. The client needs a verified server receipt before it can complete submission.

For upgrades, reconcile pending uploads first. Keep the previous executable and unit. Stop the service, install the verified replacement binary and unit, reload systemd, then start the service. Retain the environment, identity and state directory. Restore the prior binary and unit only with a compatible queue schema. The initial API is pinned in the queue. Never repoint another organizer's queue or discard outstanding transfers during a rollback.

## Managed recording over SSH

Use this profile on registered workstations only. Keep control units, machine credentials and the recorder out of public VM images. The external registration script belongs to the organizer. It registers a confidential OAuth client for each machine at the device identity provider, then writes one file. There is no human login to the proctoring API in this mode.

Install a matching, provisioned desktop package with `managed_linux: true` at `/usr/bin/proctoring-desktop`. The desktop and the transfer service must target the same HTTPS API. Use the installed package for the actual OS and library versions. An older DEB may depend on different FFmpeg libraries. The control helper requires Python 3.10+, systemd-logind and a local seat0 session.

### Machine authorization file

The registration script writes `/etc/proctoring/machine.json` as root. Use UTF-8 JSON, at most 16 KiB, with unique keys. Use a root-owned directory that other users cannot write. The file must be a regular file owned by root, with a single hard link, mode 0600 or 0400 and no symlink. Do not put any secret in the installer, SSH command line, environment, cloud-init log or image. Each command reads the current file. Replace it atomically to rotate the secret and revoke the previous registration at the provider.

```json
{
  "version": 1,
  "desktop_user": "contest",
  "api_base": "https://api.example.org/v1",
  "issuer": "https://devices.example.org",
  "client_id": "lab-a-017",
  "client_secret": "EXAMPLE-ONLY",
  "audience": "recorders",
  "entitlement_id": "round-1"
}
```

All fields above are required. The sample secret is rejected. `desktop_user` selects the dedicated local graphical account and grants no API rights. Set `api_base` to the exact provisioned HTTPS URL ending in `/v1`. Set `issuer` to the exact device issuer. Use the registered client ID and unique secret, the machine API audience and the ID of the signed machine entitlement. The optional `scope` string is sent unchanged to the token endpoint. No other fields are accepted.

For example, the existing registration script can pipe its final JSON into this root-owned installation step. Run with shell tracing disabled and pass secrets only through standard input.

```sh
set -eu
install -d -o root -g root -m 0755 /etc/proctoring
umask 077
tmp=$(mktemp /etc/proctoring/.machine.XXXXXXXX)
trap 'rm -f "$tmp"' EXIT
cat > "$tmp"
test -s "$tmp"
mv -fT "$tmp" /etc/proctoring/machine.json
```

### Configure the device issuer

On the API, set `MACHINE_OIDC_ISSUER`, `MACHINE_OIDC_AUDIENCE` and `MACHINE_OIDC_JWKS_URL` together. Helm supports `machineOidc.enabled`, `machineOidc.issuer`, `machineOidc.audience` and `machineOidc.jwksUrl`. The feature defaults to off. Use a separate issuer from the ordinary desktop login. The existing algorithms and claim path apply to both issuers. Their signing key caches are independent.

The broker uses HTTPS discovery at `issuer/.well-known/openid-configuration`, checks the issuer exactly and uses the advertised HTTPS token endpoint. It uses [OAuth client credentials](https://www.rfc-editor.org/rfc/rfc6749.html#section-4.4) with `client_secret_basic`, `audience` and optional `scope`. It accepts a Bearer access token. Configure the provider to sign a JWT with a stable device `sub`, `iss`, `aud`, `exp`, a key ID and this claim at the configured path (default `ext.proctoring`). Replace the sample timestamps for each event. Set a fixed recording deadline in the future, an upload deadline exactly seven days later and a retention deadline at or after that. Preserve these values across retries of the same operation.

```json
{
  "schema_version": 1,
  "entitlements": [{
    "id": "round-1",
    "kind": "machine",
    "collection_id": "0d4cedf5-8c0d-46b6-9101-c77bb5bdb571",
    "session_id": null,
    "host_reference": "lab-a-017",
    "scopes": ["session:create", "session:write", "evidence:write"],
    "capture_policy_version": 1,
    "recording_deadline": 1900000000,
    "upload_deadline": 1900604800,
    "retention_deadline": 1901209600
  }]
}
```

Use a device identifier in the optional `host_reference`. The server namespaces the device subject as `machine:` plus the hexadecimal SHA-256 of the issuer, a zero byte and the subject. Reserve this prefix when enabling machine trust. Only admission accepts the machine issuer. The broker sets `X-Proctoring-Machine: 1` on `POST /v1/sessions/admit`. Only the resulting session credential is passed to the desktop. Normal user sign-in keeps its own issuer, journal and keyring namespace.

### Install the command path

Run after installing the transfer service and provisioning the registered workstation. Replace the example local accounts. Grant control only to a restricted SSH automation account. Do not give the desktop account control-group access. No new TCP port is opened.

```sh
sudo groupadd --system proctoring-control
sudo usermod -aG proctoring-control automation
sudo install -D -m 0755 proctoringctl.py /usr/local/bin/proctoringctl
sudo install -m 0644 proctoring-control.socket proctoring-control@.service proctoring-preflight.service /etc/systemd/system/
sudo install -D -m 0644 proctoring-recorder.service /etc/systemd/user/proctoring-recorder.service
sudo systemctl daemon-reload
sudo systemctl enable --now proctoring-control.socket
```

Enable the user unit only for the selected desktop account. Run the following in that account's user manager, then start a fresh graphical session. For unattended provisioning before first login, create the equivalent symlink in its `~/.config/systemd/user/graphical-session.target.wants/` directory.

```sh
systemctl --user daemon-reload
systemctl --user enable proctoring-recorder.service
```

The user manager needs the graphical session environment, PipeWire and an unlocked Secret Service collection even with automatic OS login. The desktop shows recording status and a local stop control. On Wayland, grant all monitors during preparation. The desktop asks the portal for a reusable grant and stores the renewed token in the OS keyring when available. Revocation, a changed display set or portal limitations can require a new dialog. Camera access also uses the portal on X11. Rehearse the actual start and stop after login. The system service cannot grant permissions on behalf of the desktop.

### Boot check and command contract

On every boot the organizer's login gate should run `systemctl start proctoring-preflight.service` or call `proctoringctl check` directly for JSON. Keep support SSH and networking independent of this result. Do not cache success across boots. On failure keep the login gate closed and retry from the external controller. The optional oneshot unit installs no login or network restrictions.

```json
{"schema_version":1,"boot_id":"1d725635-6258-40df-b85c-3792aae8d327","version":"0.1.7","installation_id":"lab-a","ok":true,"error":null}
```

Require exit code 0, schema 1, `ok=true`, the assigned release version and installation ID, and the current `/proc/sys/kernel/random/boot_id`. A missing field, stale ID, timeout or missing reply fails the check. The probe checks machine file permissions, the provisioned desktop profile, local upload group, transfer version, API destination, queue capacity, machine authentication, database connectivity and current signed grant. The API returns 204 for `X-Proctoring-Machine: check` without creating a session. Hardware and interactive permissions are tested after graphical login.

Reconnect SSH after changing groups. Keep the operation UUID in the orchestrator across network retries. Each command writes one JSON line. Failure returns a nonzero exit status and an `error` code. The following example uses jq on the controller.

```sh
set -eu
host=automation@workstation.example.org
ssh -T "$host" proctoringctl check
ssh -T "$host" proctoringctl status
operation=$(uuidgen | tr A-F a-f)
started=$(ssh -T "$host" proctoringctl start "$operation")
recording=$(printf '%s' "$started" | jq -er '.recording_id')
session=$(printf '%s' "$started" | jq -er '.session_id')
ssh -T "$host" proctoringctl status "$session"
# At the end of the round
ssh -T "$host" proctoringctl stop "$recording"
ssh -T "$host" proctoringctl submit "$session"
ssh -T "$host" proctoringctl status "$session"
```

- `start UUIDv4` requires the configured account in an active unlocked local X11 or Wayland session. If it is absent, `not_ready` is immediate and nothing is scheduled. Retry explicitly. Start captures all displays, available cameras and microphones and the default system audio monitor if present. Organizer policy remains authoritative. Camera and microphone are required and strict by default. Mandatory live viewing follows the signed policy.
- `status` reports recorder state and IDs. Poll until `state=recording`, `active=true` and `sampled_sources=expected_sources>0` to confirm initial media from all sources. This is initial sample coverage, not continuous health. A repeated start with the active operation ID returns the current recording. A different concurrent operation returns `busy`. After a crash or a stop, repeating the operation explicitly resumes the admitted session with a new recording ID while permitted. SSH disconnect alone does not stop recording.
- `stop RECORDING_UUID` drains the matching native recording and finalizes segments. A stale ID cannot stop a newer recording. Inspect `capture_error`. Pending accepted segments continue uploading independently.
- `submit SESSION_UUID` queues final submission after stop. Keep the graphical client running for journal synchronization and the server receipt. Poll `status SESSION_UUID` for `session_state=completed`. Retain the machine account, keyring and evidence until confirmation. After reboot reopen the managed client under the same account to reconcile pending work.
- `missing_config`, `invalid_config` and `unsafe_config` require repairing the file. `installation_mismatch`, `desktop_unavailable`, `upload_access_denied` and `transfer_unavailable` require checking the installed packages, group membership and destination. For `discovery_failed`, `authentication_failed` or `admission_failed`, check provider configuration, network, clock and grants. For `local_admission_failed`, check the unlocked keyring and journal. For `camera_unavailable`, `audio_unavailable` or `capture_failed`, check desktop permissions, devices and policy. Never log tokens or the machine file.
