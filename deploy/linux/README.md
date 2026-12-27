# Managed evidence transfers on Linux x86-64

The optional service runs on systemd hosts. It transfers finalized fragments accepted over a local Unix socket after the participant exits. Recording, consent, events and final submission remain in the desktop app. Keep the original account, journal and media until the client has reconciled all receipts.

## Fresh installation

Use the service archive from the same verified release as the desktop app. Verify its SHA-256 against the authenticated release checksum list. Extract to an empty directory. Inspect `transfer-build.json` for the commit, binary and unit digests. The prebuilt executable targets x86-64 Linux with glibc 2.35 or newer. Check the target system's service manager and runtime before rollout.

Run these commands from the extracted directory on a clean workstation. Set `PARTICIPANT` to a trusted local login. Edit the example to use the **exact** public HTTPS `api_base` from the installation profile, including `/v1`. Do not put a user credential in this file.

```sh
cp transfer.env.example transfer.env
"${EDITOR:-vi}" transfer.env
sudo groupadd --system proctoring-upload
sudo useradd --system --gid proctoring-upload --no-create-home --shell /usr/sbin/nologin proctoring-transfer
sudo install -D -m 0755 proctoring-transferd /usr/local/libexec/proctoring-transferd
sudo install -D -m 0644 proctoring-transfer.service /etc/systemd/system/proctoring-transfer.service
sudo install -D -m 0600 transfer.env /etc/proctoring/transfer.env
sudo usermod -aG proctoring-upload "${PARTICIPANT:?set PARTICIPANT to a trusted local login}"
sudo systemctl daemon-reload
sudo systemctl enable --now proctoring-transfer.service
systemctl is-active proctoring-transfer.service
```

Sign out and back in for group membership to take effect. Set `managed_linux` to `true` when provisioning that workstation's client. Ordinary DEB, RPM, AppImage and portable installations default to direct uploads. Installing this service alone does not change their behavior.

## Operations

The service account owns the private queue in `/var/lib/proctoring-transfer`. Only the service and upload group can connect to `/run/proctoring-transfer/transfer.sock`. Group members can consume the shared quota. Use a dedicated machine or trusted login cohort for each installation. The default quota is 20 GiB. Allow for a second copy of pending files in addition to the participant's local queue.

Inspect service health with `systemctl status proctoring-transfer` and `sudo journalctl -u proctoring-transfer`. If a handoff fails, retain the participant's files and restore the service. The client retries. A queued response confirms handoff only. The client needs a verified server receipt before it can complete submission.

For upgrades, reconcile pending uploads first. Keep the previous executable and unit. Stop the service, install the verified replacement binary and unit, reload systemd, then start the service. Retain the environment, identity and state directory. Restore the prior binary and unit only with a compatible queue schema. The initial API is pinned in the queue. Never repoint another organizer's queue or discard outstanding transfers during a rollback.
