"""Small tests of the systemd broker run by the ordinary Linux scripts job."""
import importlib.util
import io
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import uuid

ROOT = Path(__file__).resolve().parents[1] / "deploy/linux"
SPEC = importlib.util.spec_from_file_location("broker", ROOT / "proctoringctl.py")
ctl = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ctl)
OP = str(uuid.uuid4())
CONFIG = dict(json.loads((ROOT / "machine.example.json").read_text()), client_secret="synthetic:+")


class ControlTests(unittest.TestCase):
    def test_config_is_closed_and_private(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "auth.json"
            with self.assertRaisesRegex(ctl.Failure, "missing_config"):
                ctl.load_config(path)
            path.write_text(json.dumps(CONFIG))
            path.chmod(0o644)
            with self.assertRaisesRegex(ctl.Failure, "unsafe_config"):
                ctl.load_config(path)
            path.chmod(0o600)
            with patch.object(ctl.os, "fstat", return_value=SimpleNamespace(
                    st_uid=0, st_mode=0o100600, st_nlink=1)):
                self.assertEqual(ctl.load_config(path), CONFIG)
                for bad in [dict(version=True), dict(other="secret"), dict(client_secret=""),
                            dict(issuer="http://example.org"), dict(api_base="https://user@example.org/v1")]:
                    path.write_text(json.dumps(dict(CONFIG, **bad)))
                    with self.assertRaisesRegex(ctl.Failure, "invalid_config"):
                        ctl.load_config(path)
                path.write_text('{"version":1,' + json.dumps(CONFIG)[1:])
                with self.assertRaisesRegex(ctl.Failure, "invalid_config"):
                    ctl.load_config(path)
            link = path.with_suffix(".link")
            link.symlink_to(path)
            with self.assertRaises(ctl.Failure):
                ctl.load_config(link)

    def test_command_cannot_supply_authority_or_shell(self):
        for args in [["start"], ["stop", "latest"], ["start", OP, "--issuer"], ["sh"], ["start", "; id"]]:
            with self.assertRaises(ctl.Failure):
                ctl.command(args)
        with self.assertRaises(ctl.Failure):
            ctl.read(io.BytesIO(b"x" * 257), 256)

    def test_refuse_before_login_locked_and_remote(self):
        props = "User=1000\nRemote=no\nActive=yes\nType=wayland\nSeat=seat0\nClass=user\nLockedHint=no"
        with patch.object(ctl, "loginctl", side_effect=["a1", props]):
            self.assertEqual(ctl.seat(True), ("a1", 1000))
        for records in [[""], ["a1", props.replace("LockedHint=no", "LockedHint=yes")],
                        ["a1", props.replace("Remote=no", "Remote=yes")], ["a1", props.replace("wayland", "tty")]]:
            with patch.object(ctl, "loginctl", side_effect=records), patch.object(ctl, "admit") as admit:
                with self.assertRaisesRegex(ctl.Failure, "not_ready"):
                    ctl.dispatch(["start", OP])
                admit.assert_not_called()

    def test_discovery_binding_and_token_separation(self):
        meta = dict(issuer=CONFIG["issuer"], token_endpoint="https://devices.example.org/token")
        with patch.object(ctl, "https", return_value=dict(meta, issuer="wrong")) as fetch:
            with self.assertRaisesRegex(ctl.Failure, "discovery_failed"):
                ctl.admit(CONFIG, OP)
            self.assertEqual(fetch.call_count, 1)
        for check in (True, False):
            with patch.object(ctl, "https", side_effect=[meta, dict(access_token="jwt", token_type="Bearer"), {}]) as fetch:
                ctl.admit(CONFIG, OP, check)
                _, token, api = fetch.call_args_list
                self.assertTrue(token.kwargs["Authorization"].startswith("Basic "))
                self.assertIn(b"grant_type=client_credentials", token.args[2])
                self.assertEqual(api.kwargs["Authorization"], "Bearer jwt")
                self.assertEqual(api.kwargs["X-Proctoring-Machine"], "check" if check else "1")
                self.assertEqual(json.loads(api.args[2])["idempotency_key"], OP)

    def test_preflight_does_not_need_a_login(self):
        profile = dict(api_base=CONFIG["api_base"], version="1.2.3", installation_id="fixture")
        with (patch.object(ctl, "load_config", return_value=CONFIG),
              patch.object(ctl.subprocess, "check_output", return_value=json.dumps(profile)),
              patch.object(ctl, "seat") as seat, patch.object(ctl, "transfer") as transfer,
              patch.object(ctl, "admit") as admit, patch.object(ctl.pwd, "getpwnam"),
              patch.object(ctl.os, "stat", return_value=SimpleNamespace(st_gid=999)),
              patch.object(ctl.os, "getgrouplist", return_value=[999])):
            result = ctl.dispatch(["check"])
            self.assertTrue(result["ok"])
            self.assertEqual(result["boot_id"], Path("/proc/sys/kernel/random/boot_id").read_text().strip())
            transfer.assert_called_once_with(CONFIG["api_base"], "1.2.3")
            self.assertTrue(admit.call_args.kwargs["check"])
            seat.assert_not_called()

    def test_replay_and_session_switch(self):
        ready = dict(ok=True, api_base=CONFIG["api_base"], active=True, operation_id=OP)
        with (patch.object(ctl, "load_config", return_value=CONFIG),
              patch.object(ctl.pwd, "getpwuid", return_value=SimpleNamespace(pw_name=CONFIG["desktop_user"])),
              patch.object(ctl, "seat", return_value=("a", 1000)) as seat,
              patch.object(ctl, "desktop", return_value=ready) as desktop,
              patch.object(ctl, "admit", return_value={"credential": "session-only"}) as admit):
            self.assertEqual(ctl.dispatch(["start", OP]), ready)
            with self.assertRaisesRegex(ctl.Failure, "busy"):
                ctl.dispatch(["start", str(uuid.uuid4())])
            admit.assert_not_called()
            ready["active"] = False
            ctl.dispatch(["start", OP])
            sent = desktop.call_args.args[1]
            self.assertEqual(sent["admission"], {"credential": "session-only"})
            self.assertNotIn(CONFIG["client_secret"], str(sent))
            seat.side_effect = [("a", 1000), ("b", 1000)]
            with self.assertRaisesRegex(ctl.Failure, "not_ready"):
                ctl.dispatch(["start", OP])
            self.assertEqual(desktop.call_args.args[1]["command"], "status")
