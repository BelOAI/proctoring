import unittest

from pydantic import ValidationError

from proctoring_sdk import DevicePolicy, SessionCapabilities


class DevicePolicyTests(unittest.TestCase):
    def test_omitted_and_partial_device_settings(self):
        capabilities = {
            "session_id": "session",
            "allowed_operations": ["session:write"],
            "capture_policy_version": 1,
            "recording_deadline": 1,
            "upload_deadline": 2,
            "retention_deadline": 3,
            "live_media_policy": {"version": 1, "allowed_sources": ["screen_share"]},
        }
        self.assertEqual(SessionCapabilities(**capabilities).device_policy, DevicePolicy(
            require_camera=True, require_microphone=True, strict=True,
        ))
        relaxed = SessionCapabilities(**capabilities, device_policy={"require_camera": False})
        self.assertFalse(relaxed.device_policy.require_camera)
        self.assertTrue(relaxed.device_policy.require_microphone)
        self.assertTrue(relaxed.device_policy.strict)

    def test_unsupported_settings_do_not_relax_capture(self):
        for value in [{"strict": "false"}, {"require_camera": 0}, {"require_mic": False}, None]:
            with self.subTest(value=value), self.assertRaises(ValidationError):
                DevicePolicy.model_validate(value)
