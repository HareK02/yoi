"""identity・archive・Compose対象境界。Docker境界のみmockし、実製品起動の代替にはしない。"""

import hashlib
import io
import json
from pathlib import Path
import shlex
import subprocess
import sys
import tarfile
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import disposable


PROVIDER = {"host": "unix:///run/disposable-test.sock", "daemon_id": "a" * 64}


def state_fixture():
    return {"project": "yoi-disposable-" + "a" * 32, "source": "ceff",
            "provider": dict(PROVIDER), "started": True,
            "images": {s: "sha256:" + "b" * 64 for s in disposable.SERVICES}}


def docker_reply(argv, **kwargs):
    if argv[5:] == ["info", "--format", "{{.ID}}"]:
        return PROVIDER["daemon_id"] + "\n"
    if "port" in argv:
        return "127.0.0.1:49152\n"
    return ""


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
        state = state_fixture()
        ambient = {"COMPOSE_FILE": "production.yaml", "YOI_DISPOSABLE_PROJECT": "production",
                   "DOCKER_HOST": "tcp://remote:2375", "DOCKER_CONTEXT": "production",
                   "DOCKER_CONFIG": "/changed/config", "DOCKER_TLS_VERIFY": "1"}
        with patch.object(disposable.os, "environ", ambient), \
                patch.object(disposable, "run", side_effect=docker_reply) as command:
            disposable.compose(Path("/owned/state.json"), state, ["stop"])
            for call in command.call_args_list:
                argv, env = call.args[0], call.kwargs["env"]
                self.assertEqual(argv[3:5], ["--host", PROVIDER["host"]])
                self.assertFalse(any(k.startswith("DOCKER_") for k in env))
                self.assertNotIn("COMPOSE_FILE", env)
                self.assertEqual(env["YOI_DISPOSABLE_PROJECT"], state["project"])
            argv = command.call_args_list[1].args[0]
            self.assertEqual(argv[argv.index("--file") + 1], disposable.ROOT / "compose.yaml")
            self.assertEqual(argv[argv.index("--env-file") + 1], Path("/owned/empty.env"))

    def test_capture_resolves_current_context_once_and_does_not_copy_config(self):
        for environment in ({"DOCKER_CONFIG": "/authorized/config"},
                            {"DOCKER_CONFIG": "/authorized/config", "DOCKER_CONTEXT": "local",
                             "DOCKER_HOST": "tcp://ignored:2375"}):
            with self.subTest(environment=environment):
                def reply(argv, **kwargs):
                    if "context" in argv:
                        self.assertEqual(argv[2], Path("/authorized/config"))
                        if "show" in argv:
                            return "local\n"
                        self.assertEqual(argv[-1], "local")
                        return json.dumps([{"Endpoints": {"docker": {"Host": PROVIDER["host"],
                                                                       "SkipTLSVerify": False}},
                                            "TLSMaterial": {}}])
                    self.assertEqual(list(Path(argv[2]).iterdir()), [])
                    return docker_reply(argv, **kwargs)
                with patch.object(disposable, "run", side_effect=reply) as command:
                    provider = disposable.capture_provider(environment)
                    self.assertEqual(provider, PROVIDER)
                # 後続処理はcontextを再解決せず、保存したendpointを使う。
                with patch.object(disposable.os, "environ", {"DOCKER_CONTEXT": "changed"}), \
                        patch.object(disposable, "run", side_effect=docker_reply) as command:
                    disposable.docker(provider, ["ps"])
                    self.assertTrue(all(c.args[0][3:5] == ["--host", PROVIDER["host"]]
                                        for c in command.call_args_list))

    def test_capture_explicit_host_avoids_context_discovery(self):
        with patch.object(disposable, "run", side_effect=docker_reply) as command:
            self.assertEqual(disposable.capture_provider({"DOCKER_HOST": PROVIDER["host"]}), PROVIDER)
            self.assertEqual(len(command.call_args_list), 1)
            self.assertNotIn("context", command.call_args.args[0])

    def test_remote_and_tls_providers_are_rejected_without_daemon_commands(self):
        for environment in ({"DOCKER_HOST": "tcp://localhost:2375"},
                            {"DOCKER_HOST": "ssh://remote"},
                            {"DOCKER_HOST": PROVIDER["host"], "DOCKER_TLS_VERIFY": "1"},
                            {"DOCKER_CERT_PATH": "/private/certs"}):
            with self.subTest(environment=environment), patch.object(disposable, "run") as command:
                with self.assertRaises(ValueError):
                    disposable.capture_provider(environment)
                command.assert_not_called()
        for endpoint, material in (("tcp://remote:2376", {}), (PROVIDER["host"], {"docker": ["ca.pem"]})):
            with patch.object(disposable, "run", return_value=json.dumps([{
                    "Endpoints": {"docker": {"Host": endpoint}}, "TLSMaterial": material}])) as command:
                with self.assertRaises(ValueError):
                    disposable.capture_provider({"DOCKER_CONTEXT": "selected"})
                self.assertTrue(all("context" in c.args[0] for c in command.call_args_list))

    def test_missing_binding_and_wrong_or_unknown_daemon_block_all_operations(self):
        for operation in ("up", "status", "logs", "stop", "destroy", "setup", "connect", "connect-status"):
            for binding, identity in ((None, "a" * 64), (PROVIDER, "b" * 64),
                                      (PROVIDER, ""), (PROVIDER, "<no value>"), (PROVIDER, "null"),
                                      ({"host": PROVIDER["host"], "daemon_id": ""}, "a" * 64),
                                      ({"host": PROVIDER["host"]}, "a" * 64)):
                with self.subTest(operation=operation, binding=binding, identity=identity):
                    state = state_fixture()
                    state["provider"] = binding
                    with patch.object(disposable, "run", return_value=identity) as command, \
                            patch.object(sys, "stdout", io.StringIO()):
                        with self.assertRaises((ValueError, RuntimeError)):
                            disposable.operate(SimpleNamespace(command=operation, handle="test", workspace="test"),
                                               Path("/owned/state.json"), state)
                        self.assertTrue(all(c.args[0][5:] == ["info", "--format", "{{.ID}}"]
                                            for c in command.call_args_list))
                        self.assertNotIn("destroyed", state)

    def test_daemon_lookup_timeout_does_not_send_mutation(self):
        with patch.object(disposable, "run", side_effect=subprocess.TimeoutExpired("docker info", 30)) as command:
            with self.assertRaises(subprocess.TimeoutExpired):
                disposable.docker(PROVIDER, ["compose", "down", "--volumes"])
            self.assertEqual(command.call_count, 1)
            self.assertEqual(command.call_args.args[0][5:], ["info", "--format", "{{.ID}}"])

    def test_build_load_and_inspection_use_one_pinned_provider(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "images.json"
            def reply(argv, **kwargs):
                if argv[0] == "git":
                    return "ceff\n"
                if argv[0] == "nix":
                    return json.dumps([{"outputs": {"out": s}} for s in disposable.SERVICES])
                return docker_reply(argv, **kwargs)
            with patch.object(disposable, "capture_provider", return_value=dict(PROVIDER)), \
                    patch.object(disposable, "archive_image", side_effect=lambda s: (s, "sha256:" + "b" * 64)), \
                    patch.object(disposable, "run", side_effect=reply) as command, \
                    patch.object(sys, "stdout", io.StringIO()):
                disposable.build(output)
            self.assertEqual(set(json.loads(output.read_text())["images"]), set(disposable.SERVICES))
            docker_commands = [c.args[0] for c in command.call_args_list if c.args[0][0] == "docker"]
            self.assertEqual(sum("load" in argv for argv in docker_commands), 3)
            self.assertTrue(all(argv[3:5] == ["--host", PROVIDER["host"]] for argv in docker_commands))

    def test_build_cli_timeout_applies_only_to_nix_build(self):
        for options, expected in (([], 1800), (["--timeout-seconds", "1"], 1),
                                  (["--timeout-seconds", "2345"], 2345),
                                  (["--timeout-seconds", "3600"], 3600)):
            with self.subTest(options=options), tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "images.json"
                def reply(argv, **kwargs):
                    if argv[0] == "git":
                        return "ceff\n"
                    if argv[:2] == ["nix", "build"]:
                        return json.dumps([{"outputs": {"out": s}} for s in disposable.SERVICES])
                    return docker_reply(argv, **kwargs)
                with patch.object(sys, "argv", ["disposable.py", "build", "--output", str(output), *options]), \
                        patch.object(disposable, "capture_provider", return_value=dict(PROVIDER)), \
                        patch.object(disposable, "archive_image", side_effect=lambda s: (s, "sha256:" + "b" * 64)), \
                        patch.object(disposable, "run", side_effect=reply) as command, \
                        patch.object(sys, "stdout", io.StringIO()):
                    disposable.main()
                nix_calls = [c for c in command.call_args_list if c.args[0][:2] == ["nix", "build"]]
                self.assertEqual(len(nix_calls), 1)
                self.assertEqual(nix_calls[0].kwargs["timeout"], expected)
                for call in command.call_args_list:
                    argv = call.args[0]
                    if argv[0] == "git":
                        self.assertNotIn("timeout", call.kwargs)
                    elif argv[0] == "docker":
                        self.assertEqual(call.kwargs["timeout"],
                                         180 if "load" in argv else 30 if "info" in argv else 120)
                self.assertEqual(set(json.loads(output.read_text())["images"]), set(disposable.SERVICES))

    def test_build_cli_rejects_invalid_timeout_before_commands(self):
        for value in ("0", "-1", "3601", "999999999999", "1.5", "inf", "none", "abc", ""):
            with self.subTest(value=value), \
                    patch.object(sys, "argv", ["disposable.py", "build", "--timeout-seconds", value]), \
                    patch.object(sys, "stderr", io.StringIO()), \
                    patch.object(disposable, "capture_provider") as provider, \
                    patch.object(disposable, "run") as command:
                with self.assertRaises(SystemExit) as exit:
                    disposable.main()
                self.assertEqual(exit.exception.code, 2)
                provider.assert_not_called()
                command.assert_not_called()

    def test_build_timeout_does_not_retry_or_load_images(self):
        def reply(argv, **kwargs):
            if argv[0] == "git":
                return "ceff\n"
            raise subprocess.TimeoutExpired(argv, kwargs["timeout"])
        with patch.object(sys, "argv", ["disposable.py", "build", "--timeout-seconds", "3600"]), \
                patch.object(disposable, "capture_provider", return_value=dict(PROVIDER)), \
                patch.object(disposable, "run", side_effect=reply) as command, \
                patch.object(disposable, "save") as save:
            with self.assertRaises(subprocess.TimeoutExpired) as error:
                disposable.main()
            self.assertEqual(error.exception.timeout, 3600)
            self.assertEqual(sum(c.args[0][0] == "nix" for c in command.call_args_list), 1)
            self.assertFalse(any(c.args[0][0] == "docker" for c in command.call_args_list))
            save.assert_not_called()

    def test_build_help_explains_finite_cold_build_override_and_no_retry(self):
        output = io.StringIO()
        with patch.object(sys, "argv", ["disposable.py", "build", "--help"]), \
                patch.object(sys, "stdout", output):
            with self.assertRaises(SystemExit) as exit:
                disposable.main()
        self.assertEqual(exit.exception.code, 0)
        text = " ".join(output.getvalue().split())
        for expected in ("--timeout-seconds INT", "1..3600", "既定1800", "cold build",
                         "1800秒を超え得る", "--timeout-seconds 3600", "自動retryはしない"):
            self.assertIn(expected, text)

    def test_failed_start_retains_provider_identity_without_automatic_cleanup(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            manifest = base / "images.json"
            manifest.write_text(json.dumps(state_fixture()))
            def fail_up(argv, **kwargs):
                if "compose" in argv:
                    raise subprocess.CalledProcessError(1, "docker")
                return docker_reply(argv, **kwargs)
            with patch.object(disposable, "STATES", base / "states"), \
                    patch.object(disposable, "capture_provider", return_value=dict(PROVIDER)), \
                    patch.object(disposable, "run", side_effect=fail_up) as command, \
                    patch.object(sys, "stdout", io.StringIO()):
                with self.assertRaises(subprocess.CalledProcessError):
                    disposable.start(manifest)
                states = list((base / "states").glob("*/state.json"))
                self.assertEqual(len(states), 1)
                state = json.loads(states[0].read_text())
                self.assertEqual(state["provider"], PROVIDER)
                self.assertNotIn("started", state)
                self.assertFalse(any("down" in c.args[0] for c in command.call_args_list))

    def test_destroy_requires_certain_cleanup_on_the_same_daemon(self):
        for failure in ("down-timeout", "list-timeout", "remaining", "changed-after-down", None):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "state.json"
                state = state_fixture()
                disposable.save(path, state)
                down_seen = False
                def reply(argv, **kwargs):
                    nonlocal down_seen
                    if "down" in argv:
                        down_seen = True
                        if failure == "down-timeout":
                            raise subprocess.TimeoutExpired(argv, 120)
                    if down_seen and failure == "changed-after-down" and "info" in argv:
                        return "b" * 64
                    if argv[5:6] == ["ps"]:
                        if failure == "list-timeout":
                            raise subprocess.TimeoutExpired(argv, 120)
                        if failure == "remaining":
                            return "owned-container\n"
                    return docker_reply(argv, **kwargs)
                with patch.object(disposable, "run", side_effect=reply) as command, \
                        patch.object(sys, "stdout", io.StringIO()):
                    if failure:
                        with self.assertRaises((RuntimeError, subprocess.SubprocessError)):
                            disposable.operate(SimpleNamespace(command="destroy"), path, state)
                    else:
                        disposable.operate(SimpleNamespace(command="destroy"), path, state)
                    self.assertEqual(bool(json.loads(path.read_text()).get("destroyed")), failure is None)
                    self.assertTrue(all(c.args[0][3:5] == ["--host", PROVIDER["host"]]
                                        for c in command.call_args_list))

    def test_start_prints_required_isolated_browser_profile_and_not_http_readiness(self):
        with tempfile.TemporaryDirectory(prefix="browser test ") as directory:
            base = Path(directory)
            manifest = base / "images.json"
            manifest.write_text(json.dumps(state_fixture()))
            output = io.StringIO()
            with patch.object(disposable, "STATES", base / "states"), \
                    patch.object(disposable, "capture_provider", return_value=dict(PROVIDER)), \
                    patch.object(disposable, "run", side_effect=docker_reply), \
                    patch.object(sys, "stdout", output):
                disposable.start(manifest)
            path, = (base / "states").glob("*/state.json")
            state = json.loads(path.read_text())
            self.assertTrue(state["started"])
            self.assertEqual(state["provider"], PROVIDER)
            launch, = (line for line in output.getvalue().splitlines() if line.startswith("chromium "))
            self.assertEqual(shlex.split(launch), ["chromium", "--user-data-dir",
                             str(path.parent / "browser-profile"), "--new-window", state["origin"]])
            self.assertIn("必須", output.getvalue())
            self.assertIn("cookieを隔離しません", output.getvalue())
            self.assertIn("HTTP readyの確認ではありません", output.getvalue())

    def test_help_requires_isolated_profile_and_warns_ports_do_not_isolate_cookies(self):
        output = io.StringIO()
        with patch.object(sys, "argv", ["disposable.py", "--help"]), \
                patch.object(sys, "stdout", output):
            with self.assertRaises(SystemExit) as exit:
                disposable.main()
        self.assertEqual(exit.exception.code, 0)
        self.assertIn("chromium --user-data-dir ENV_DIR/browser-profile --new-window URL", output.getvalue())
        self.assertIn("必須", output.getvalue())
        self.assertIn("cookieを隔離しない", output.getvalue())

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
