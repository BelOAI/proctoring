# Install the desktop app

The desktop app records a participant's permitted sources and submits the
resulting evidence to the organizer's Proctoring deployment. Use the
[downloads page](../reference/downloads.md) to choose a package compatible with
your operating system and toolkit release. For the isolated synthetic demo,
follow [First session](../start/first-session.md).

## Before you install

Ask your organizer for the Proctoring app configured for their deployment.
Public evaluation packages may have no issuer or API configuration and cannot
start a session until an organizer [builds a configured client](build-desktop.md). Installed clients use
your default browser for sign-in and return through the `proctoring://` link
handler. Install and launch the app in the same user account that will sign in.

### Portable candidates

Extract the Windows ZIP with its `resources/portable` marker beside the
executable. Windows needs the WebView2 runtime. On Linux, use the supplied
launcher or run the AppImage. Portable sign-in uses a temporary listener on
`127.0.0.1` and skips protocol registration. Configure the native OIDC client
for a loopback redirect at `http://127.0.0.1:{port}/oauth/callback` with a
dynamic port. The authorization request and token exchange use the same port.
If the client exits during browser sign-in, start a new sign-in attempt.

Keep the same OS account and credential store until submission finishes.
The portable package keeps the journal and unconfirmed media in the user's
app data. Moving the executable alone does not move evidence. Portable
clients disable the installer update flow. Replace the package after the
session and verify the organizer's checksum before launching it.

The desktop app currently targets Windows 10/11 x64, macOS 13 or later on Intel
or Apple Silicon, and Linux x64 with glibc 2.35 or later on X11 or Wayland.
These are implementation targets. Device and package qualification varies by
release. Check the [release compatibility notes](../reference/downloads.md)
before choosing a device.

## Install by operating system

### Windows

Run the organizer-provided NSIS installer and follow its prompts. Windows may
show a SmartScreen warning for unsigned evaluation packages. Install only a
package provided and verified by your organizer. Launch the app once to
register its custom sign-in link handler. If the browser cannot return to the
app, close the browser tab and start sign-in again from the installed app.

Allow camera and microphone access in Windows Privacy settings if you intend
to select those sources. Device availability can also be restricted by your
organization's system policy.

### macOS

Open the organizer-provided DMG, drag the app into Applications, eject the
image, then open the installed app. Unsigned evaluation packages may trigger a
Gatekeeper warning. Verify the package with your organizer before proceeding.

When macOS prompts, allow Screen Recording, microphone, and camera access for
the app as needed. If a permission was denied, change it in System Settings >
Privacy & Security and restart capture. System audio is available only from the
selected ScreenCaptureKit display stream.

### Linux

Install the organizer-provided package for your distribution. The current
published package formats are listed on the [downloads page](../reference/downloads.md).
Run the app inside a graphical desktop session with an available Secret
Service keyring. On Wayland, respond to the ScreenCast portal prompt and keep
the selected displays available. PipeWire and desktop portal configuration
control available camera and microphone devices. On X11, select the intended
displays and devices from the source list.

If no source appears, use **Settings** > **Diagnostics** > **Technical details**
to inspect reported device or permission blockers. Use **Refresh devices** in
**Session** after connecting a device or changing permissions.

## Sign in

On the **Sign in** screen, select **Continue in browser** and complete the organizer's login. The browser returns the authorization response to the installed app.
If you opened a saved session, keep the app open while it restores credentials
from the OS keyring. If the credential store is locked, unlock it and reopen
the session. See [Record and submit](record-and-submit.md) for the participant
journey.

## Updates

Open **Settings** and select **Check for updates** when the organizer says an
update is available. Only signed update builds can update this way. The app
asks before installing. Finish recording and other session activity first.
Unsigned evaluation builds report that signed updates are unavailable. Follow
your organizer's instructions for replacing those packages.
