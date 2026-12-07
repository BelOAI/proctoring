# Record and submit a session

Use the organizer-provided app and sign in with the account assigned to the
session. The participant app records locally, uploads finalized evidence in the
background, and submits a manifest after the server confirms every evidence
object.

## Sign in and open the assigned session

1. Open Proctoring and select **Continue in browser** on the **Sign in** screen.
2. Complete authentication in your browser and allow it to reopen Proctoring.
3. Check that Proctoring opens **Set up recording** for your assigned session.

![Proctoring sign-in screen with a Continue in browser button](/images/browser-sign-in.png)

*The installed desktop app opens the organizer's identity provider in your browser.*

If the organizer provides a launch link, it may open the correct session directly. The app keeps credentials
in the OS keyring. If admission is temporarily unavailable after sign-in, use
the retry action in Proctoring so the pending admission is reused.

If no session opens, check **Settings** > **Diagnostics** > **Technical details**
for configuration or authorization blockers. An unconfigured evaluation build
must be replaced by the organizer's configured app.

## Choose sources and permissions

1. In **Session**, review **Recording sources**.
2. Choose the displays, cameras, microphones, and system audio permitted by
   your session. If you connect a device, select **Refresh devices**.
3. Grant access if your operating system prompts you. On Wayland, select the
   required displays in the ScreenCast dialog. On macOS, allow the requested
   screen, camera, or microphone access in **System Settings**.
4. Check that each intended source appears before continuing. See [installation
   and permissions](install-desktop.md#install-by-operating-system) for details.

![Set up recording with a demo display, camera, and microphone](/images/capture-sources.png)

*After the browser returns to Proctoring, the app lists the permitted recording sources.*

The session policy determines which sources can be selected. If live viewing is
authorized for the session, the app may also show **Allow live viewing**. This
allows authorized proctors to request the permitted sources. It does not start
a live connection by itself. Follow the organizer's instructions before
allowing it.

## Start and stop recording

1. Select **Start recording**. Keep Proctoring open while the recorder starts.
2. Look at the recording preview and capture status. If an expected source is
   unavailable, check the device and permissions with your organizer.
3. Select **Stop recording**, then confirm **Stop recording** in the dialog.
4. Check that **Finish your session** appears. Leave the app open so pending
   evidence can continue uploading.

## Upload and submit

Check **Evidence uploads** for pending and confirmed bytes. Uploads can continue
while recording and after it stops. Select **Retry uploads** if a transfer
failed after connectivity returns. Keep the app open when possible. Pending
evidence stays on the device and retries on its durable schedule.

![Evidence uploads waiting to retry and a Retry uploads button](/images/upload-recovery.png)

*A queued submission waits for the remaining uploads. The app keeps the evidence while storage is unavailable.*

Select **Submit session**, then confirm in the dialog. The submission request is
saved and resumes after you reopen Proctoring. It completes only after all
segments have server-confirmed upload receipts and the manifest is submitted.
Wait for **Session submitted** / **Submission confirmed** and the server receipt
before using **Clean up local files**. Do not remove local evidence while it is
pending or while the receipt is missing.

If the organizer has assigned a reviewer, they can begin reviewing verified
segments before the full session is submitted. Pending segments remain marked
pending until upload and media validation finish.

![Session submitted screen showing Submission confirmed](/images/submission-receipt.png)

*The confirmation appears after the server accepts the session manifest.*

If the app or computer closes unexpectedly, reopen Proctoring and use **History**
to select the saved session. The app attempts to reconcile finalized files and
resume uploads. Interrupted capture is recorded as unavailable coverage where
possible. Ambiguous files are preserved for recovery. See [upload recovery and
receipts](../reference/evidence-and-media.md#resolve-interrupted-evidence).

## When something goes wrong

- **No displays or devices:** check OS privacy settings and desktop portal
  prompts, connect the device, then select **Refresh devices**.
- **Sign-in returns to the browser:** finish the flow in the original tab or
  select **Reopen browser** in Proctoring. If the callback was canceled, start
  sign-in again.
- **Uploads are pending:** check network access to the Proctoring API and
  evidence storage, then select **Retry uploads**. The queue remains on the
  device until confirmed or the upload deadline passes.
- **Submission is waiting:** keep the local files and app available. The
  submission request resumes when all uploads have receipts.
- **Need support:** open **Settings** > **Diagnostics** > **Technical details**.
  Share the platform and error text with the organizer, but never send access
  tokens or signed playback/upload URLs.

Give the session ID to the organizer's reviewer when asked. See [Review a
recording](review-recording.md).
