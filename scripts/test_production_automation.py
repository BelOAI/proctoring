"""Cross-check trusted collection dispatch and immutable service image selection."""
from copy import deepcopy
import unittest
from pathlib import Path
from unittest.mock import patch

from scripts.production import collect, gate, hosted_smoke
from test_production_gate import sample


class AutomationTest(unittest.TestCase):
    def test_auto_collection_is_bound_to_successful_start(self):
        sha = "a" * 40
        run = dict(id=123, run_attempt=2, head_repository=dict(full_name=gate.REPO), head_branch="main",
                   head_sha=sha, event="workflow_dispatch", conclusion="success", path=gate.WORKFLOW,
                   display_title="start qualification by @operator")
        event = dict(action="completed", repository=dict(full_name=gate.REPO), workflow_run=run)
        candidate, _ = sample()
        spec = {k:v for k,v in candidate.items() if k not in ("server", "desktop")}
        with patch.object(gate, "completed_run", return_value=run), patch.object(collect, "pages", return_value=[]), \
                patch.object(gate, "artifact", return_value=spec), patch.object(gate, "resolve", return_value=candidate), \
                patch.object(gate, "request_origin") as verify:
            inputs = collect.collection_inputs(event, sha)
            self.assertEqual(inputs["request"], "123-2")
            self.assertEqual(inputs["operation"], "collect")
            self.assertEqual(inputs["candidate"], gate.encode(spec).decode())
            verify.assert_called_once_with(candidate, "123-2")
            for change in (dict(display_title="collect qualification by @operator"), dict(head_branch="dev"),
                           dict(head_sha="1"*40), dict(path="other.yml"), dict(run_attempt=1),
                           dict(conclusion="failure"), dict(head_repository=dict(full_name="elsewhere/repo"))):
                altered = deepcopy(event)
                altered["workflow_run"].update(change)
                with self.assertRaises(ValueError):
                    collect.collection_inputs(altered, sha)
            verify.side_effect = ValueError("bad receipts")
            with self.assertRaisesRegex(ValueError, "bad receipts"):
                collect.collection_inputs(event, sha)

    def test_production_rejects_probe_tags_and_wrong_labels(self):
        record = sample()[0]["server"]
        sha, images = record["source_sha"], record["images"]
        output = Path("unused.json")
        with patch.object(hosted_smoke, "WORK", Path("not-a-real-report-path")), \
                patch.object(hosted_smoke.subprocess, "run") as run, \
                patch.object(hosted_smoke.subprocess, "check_output", return_value="other"):
            with self.assertRaisesRegex(ValueError, "Unexpected service image"):
                hosted_smoke.run_smoke(sha, images, output, probe=True)
            with self.assertRaisesRegex(ValueError, "Unexpected service image"):
                hosted_smoke.run_smoke(sha, dict(images,server="latest"), output, probe=False)
            run.assert_not_called()
            with self.assertRaisesRegex(ValueError, "source mismatch"):
                hosted_smoke.run_smoke(sha, images, output, probe=False)
            run.assert_called_once()
