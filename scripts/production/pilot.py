"""Check signed-pilot measurements after the protected runner verifies their origin."""
import re

TARGETS = {
    "windows-x64": {"windows-nsis-x64"},
    "macos-arm64": {"macos-dmg-arm64"},
    "macos-x64": {"macos-dmg-x64"},
    "linux-x64": {"linux-appimage", "linux-deb-ubuntu-22.04", "linux-deb-ubuntu-24.04", "linux-rpm"},
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def record(data, key):
    value = data.get(key)
    require(isinstance(value, dict), f"Missing {key} record")
    return value


def digest(data, key, size=64):
    value = data.get(key)
    require(isinstance(value, str) and re.fullmatch(r"[0-9a-f]{%d}" % size, value)
            and value != "0" * size, f"Invalid {key} digest")
    return value


def version(data, key):
    value = data.get(key)
    require(isinstance(value, str) and re.fullmatch(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)", value),
            f"Invalid {key} release version")
    return tuple(map(int, value.split(".")))


def passed(data, *checks):
    for check in checks:
        require(data.get(check) is True, f"Missing or unsuccessful {check} check")


def validate_platform(platform, data, source, installer):
    build = record(data, "build")
    repack = record(data, "provisioning")
    signing = record(data, "signing")
    clean = record(data, "clean_install")
    update = record(data, "update")
    rollback = record(data, "rollback")

    # Follow the original toolkit's universal executable into the provisioned
    # package, then use the signing record to link the exact final bytes.
    require(build.get("source_sha") == repack.get("source_sha") == source, "Build revision mismatch")
    require(repack.get("target") in TARGETS[platform], "Wrong provisioning target")
    current = version(build, "version")
    require(version(repack, "version") == current, "Provisioning version mismatch")
    require(digest(build, "sha256") == digest(repack, "input_sha256"), "Wrong repack input")
    base = digest(build, "base_executable")
    require(base == digest(repack, "base_executable"), "Wrong base executable")
    require(digest(repack, "provisioned_executable") != base, "Unprovisioned executable")
    config = digest(repack, "configuration")
    unsigned = digest(repack, "unsigned_sha256")
    require(unsigned == digest(signing, "input_sha256"), "Wrong unsigned package")
    require(digest(signing, "output_sha256") == installer, "Unexpected signed installer")
    digest(signing, "signer_sha256")
    passed(signing, "signature_verified")
    if platform.startswith("macos-"):
        passed(signing, "notarization_verified")
    require(digest(clean, "package_sha256") == installer, "Wrong clean install package")
    require(version(clean, "version") == current, "Wrong clean install version")
    passed(clean, "fresh_profile", "os_trusted", "launched")
    executable = digest(clean, "executable_sha256")
    # OS signing may change executable bytes. It cannot make the universal,
    # unprovisioned client a valid installation of this configuration.
    require(executable != base, "Installed the unprovisioned base executable")

    # The updater package can differ from the installer (e.g. an app archive
    # versus a DMG). Confirm that both launches ran the same signed client.
    digest(update, "feed_sha256")
    digest(update, "key_sha256")
    update_package = digest(update, "package_sha256")
    require(update_package == digest(update, "download_sha256"),
            "Update download differs from approved package")
    require(version(update, "from_version") < current == version(update, "restarted_version"),
            "The update did not launch the intended newer version")
    require(digest(update, "executable_sha256") == executable, "Wrong client after restart")
    passed(update, "trusted_feed", "signature_verified", "restarted", "foreign_signature_rejected",
           "altered_payload_rejected", "substituted_version_rejected", "downgrade_rejected")
    queue = digest(update, "queue_before_sha256")
    require(queue == digest(update, "queue_after_sha256"), "Update lost pending recordings")
    require(type(update.get("queued_segments")) is int and update["queued_segments"] > 0,
            "Missing pending recording")

    # Keep automatic downgrades disabled even when exercising a manually
    # approved older installer. A newer signed recovery release is also valid.
    restored = version(rollback, "restarted_version")
    mode = rollback.get("mode")
    require((mode == "trusted_installer" and restored < current)
            or (mode == "forward_recovery" and restored > current), "Invalid rollback direction")
    require(version(rollback, "from_version") == current
            and version(rollback, "approved_version") == restored, "Wrong rollback version")
    recovery = digest(rollback, "approved_sha256")
    require(recovery not in (installer, update_package) and recovery == digest(rollback, "installed_sha256"),
            "Wrong recovery package")
    require(digest(rollback, "queue_after_sha256") == queue, "Rollback lost pending recordings")
    passed(rollback, "signature_verified", "os_trusted", "restarted", "schema_compatible")
    for step in (clean, update, rollback):
        require(digest(step, "configuration") == config, "Installation profile changed")
    return current


def validate(data):
    """Raise ValueError for missing, conflicting or failed measurements."""
    require(isinstance(data, dict), "Expected signed pilot measurements")
    source = digest(data, "source_sha", 40)
    installers = record(data, "installers")
    platforms = record(data, "platforms")
    require(set(installers) == set(platforms) == set(TARGETS), "Incomplete pilot platform inventory")
    digests = {platform: digest(installers, platform) for platform in TARGETS}
    require(len(set(digests.values())) == len(TARGETS), "Installer reused across architectures")
    versions = set()
    for platform, installer in digests.items():
        try:
            versions.add(validate_platform(platform, record(platforms, platform), source, installer))
        except (TypeError, ValueError) as error:
            raise ValueError(f"{platform}: {error}") from error
    require(len(versions) == 1, "Pilot versions differ across platforms")
