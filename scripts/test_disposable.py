"""起動前のidentity・archive・Compose対象境界。実製品起動の代替ではない。"""

import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import disposable


class DisposableBoundaryTests(unittest.TestCase):
    def test_archive_identifies_service_from_content_not_result_order(self):
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / "image.tar"
            config = b'{"architecture":"amd64"}'
            with tarfile.open(archive, "w") as tar:
                for name, data in {
                    "config.json": config,
                    "manifest.json": json.dumps([{
                        "Config": "config.json", "RepoTags": ["yoi-runtime:latest"],
                    }]).encode(),
                }.items():
                    info = tarfile.TarInfo(name)
                    info.size = len(data)
                    tar.addfile(info, io.BytesIO(data))
            self.assertEqual(disposable.archive_image(archive), (
                "runtime", "sha256:" + hashlib.sha256(config).hexdigest(),
            ))

    def test_state_refuses_arbitrary_project_or_moved_file(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "state.json"
            path.write_text(json.dumps({"project": "production"}))
            with self.assertRaisesRegex(ValueError, "identity"):
                disposable.load(path)
            path.write_text(json.dumps({"project": "yoi-disposable-" + "a" * 32}))
            with self.assertRaisesRegex(ValueError, "owned"):
                disposable.load(path)

    def test_compose_uses_explicit_files_and_ignores_ambient_target_overrides(self):
        state = {"project": "yoi-disposable-" + "a" * 32,
                 "images": {s: "sha256:" + "b" * 64 for s in disposable.SERVICES}}
        with patch.dict(os.environ, {"COMPOSE_FILE": "production.yaml",
                                     "YOI_DISPOSABLE_PROJECT": "production"}), \
                patch.object(disposable, "run", return_value="") as command:
            disposable.compose(Path("/owned/state.json"), state, ["stop"])
            argv = command.call_args.args[0]
            env = command.call_args.kwargs["env"]
            self.assertNotIn("COMPOSE_FILE", env)
            self.assertEqual(env["YOI_DISPOSABLE_PROJECT"], state["project"])
            self.assertEqual(argv[argv.index("--file") + 1], disposable.ROOT / "compose.yaml")
            self.assertEqual(argv[argv.index("--env-file") + 1], Path("/owned/empty.env"))

    def test_failed_start_retains_owned_identity_without_automatic_cleanup(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            manifest = base / "images.json"
            manifest.write_text(json.dumps({"source": "9feb02827175b61ae8a6e27b72850e8d1b730019", "images": {
                s: "sha256:" + "c" * 64 for s in disposable.SERVICES
            }}))
            with patch.object(disposable, "STATES", base / "states"), \
                    patch.object(disposable, "run", return_value=""), \
                    patch.object(disposable, "compose", side_effect=subprocess.CalledProcessError(1, "docker")) as command:
                with self.assertRaises(subprocess.CalledProcessError):
                    disposable.start(manifest)
                states = list((base / "states").glob("*/state.json"))
                self.assertEqual(len(states), 1)
                state = json.loads(states[0].read_text())
                self.assertTrue(state["project"].startswith("yoi-disposable-"))
                self.assertEqual(command.call_args.args[2], ["up", "--detach", "webui"])

    def test_environment_operations_reject_concurrent_ownership(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "state.json"
            with disposable.environment_lock(path):
                with self.assertRaisesRegex(RuntimeError, "another operation"):
                    with disposable.environment_lock(path):
                        self.fail("a second operation must not acquire ownership")

    def test_destroyed_and_unconfirmed_environments_cannot_be_restarted(self):
        for state in ({"destroyed": True}, {}):
            with patch.object(disposable, "compose") as command:
                with self.assertRaises(ValueError):
                    disposable.up(Path("/owned/state.json"), state)
                command.assert_not_called()


if __name__ == "__main__":
    unittest.main()
