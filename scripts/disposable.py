#!/usr/bin/env python3
"""実製品の使い捨てCompose環境。操作手順は --help、各環境の証拠はstate.jsonに残す。"""

import argparse
import fcntl
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import shlex
import tempfile
import tarfile
import uuid

ROOT = Path(__file__).resolve().parent.parent
STATES = ROOT / "target" / "disposable"
SERVICES = ("server", "runtime", "webui")


def run(args, *, capture=False, timeout=120, env=None):
    return subprocess.run(
        [str(a) for a in args], cwd=ROOT, check=True, text=True,
        stdout=subprocess.PIPE if capture else None, timeout=timeout, env=env,
    ).stdout


def save(path, value):
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(value, indent=2) + "\n")
    temporary.replace(path)


def load(path):
    path = Path(path).resolve()
    state = json.loads(path.read_text())
    project = state["project"]
    if not re.fullmatch(r"yoi-disposable-[0-9a-f]{32}", project):
        raise ValueError("invalid disposable project identity")
    if path != STATES / project / "state.json":
        raise ValueError("state must remain in its owned target/disposable directory")
    return path, state


@contextmanager
def environment_lock(path):
    with (path.parent / "operation.lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise RuntimeError("another operation owns this environment; no command was sent")
        yield


def docker_environment(environment):
    return {k: v for k, v in environment.items()
            if not k.startswith(("DOCKER_", "COMPOSE_", "YOI_"))}


def local_endpoint(host):
    if (not isinstance(host, str) or not host.startswith("unix:///")
            or any(c in host for c in ("\\", "?", "#", "\n", "\r", "\0"))):
        raise ValueError("only local Unix-socket Docker providers are supported; no remote/TLS switch")
    return "unix://" + str(Path(host.removeprefix("unix://")).resolve())


def valid_daemon_id(value):
    if not isinstance(value, str) or not re.fullmatch(
            r"(?:[0-9a-f]{64}|[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}|[A-Z2-7]{4}(?::[A-Z2-7]{4}){11})", value):
        raise ValueError("Docker daemon identity is missing or unknown")
    return value


@contextmanager
def docker_client(provider, environment=None):
    host = local_endpoint(provider["host"])
    env = docker_environment(os.environ) if environment is None else environment
    env = {k: v for k, v in env.items() if not k.startswith("DOCKER_")}
    # 空configでcurrentContext・認証・plugin設定を引き継がず、秘密を複製しない。
    with tempfile.TemporaryDirectory(prefix="yoi-disposable-docker-") as config:
        yield ["docker", "--config", config, "--host", host], env


def daemon_identity(client, env):
    return valid_daemon_id(run([*client, "info", "--format", "{{.ID}}"],
                               capture=True, env=env, timeout=30).strip())


def capture_provider(environment=None):
    environment = dict(os.environ if environment is None else environment)
    if any(environment.get(k) for k in ("DOCKER_TLS", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH")):
        raise ValueError("Docker TLS configuration is unsupported; no provider was changed")
    host = environment.get("DOCKER_HOST")
    context = environment.get("DOCKER_CONTEXT")
    if context or not host:
        config = Path(environment.get("DOCKER_CONFIG") or Path.home() / ".docker").resolve()
        client = ["docker", "--config", config, "context"]
        env = docker_environment(environment)
        if not context:
            context = run([*client, "show"], capture=True, env=env, timeout=30).strip()
        if not context or context.startswith("-"):
            raise ValueError("Docker context is unknown")
        contexts = json.loads(run([*client, "inspect", context], capture=True, env=env, timeout=30))
        if not isinstance(contexts, list) or len(contexts) != 1:
            raise ValueError("Docker context is unknown")
        selected = contexts[0]
        endpoint = selected["Endpoints"]["docker"]
        if selected.get("TLSMaterial") or endpoint.get("SkipTLSVerify"):
            raise ValueError("Docker context TLS configuration is unsupported")
        host = endpoint["Host"]
    provider = {"host": local_endpoint(host)}
    with docker_client(provider, environment) as (client, env):
        provider["daemon_id"] = daemon_identity(client, env)
    return provider


def docker(provider, args, *, capture=False, timeout=120, env=None):
    if not isinstance(provider, dict) or not {"host", "daemon_id"} <= provider.keys():
        raise ValueError("missing Docker provider binding; existing state cannot be adopted automatically")
    expected = valid_daemon_id(provider["daemon_id"])
    with docker_client(provider, env) as (client, environment):
        def verify():
            if daemon_identity(client, environment) != expected:
                raise RuntimeError("Docker daemon identity mismatch; operation not confirmed")
        verify()
        result = run([*client, *args], capture=capture, timeout=timeout, env=environment)
        # 途中のsocket差替えも成功扱いせず、cleanupの不確実性を残す。
        verify()
        return result


def compose(path, state, args, *, capture=False):
    # 明示ファイルと値だけを使い、呼出元のCOMPOSE_* / YOI_*で対象をすり替えない。
    env = docker_environment(os.environ)
    env.update({f"YOI_{s.upper()}_IMAGE": state["images"][s] for s in SERVICES})
    env["YOI_DISPOSABLE_PROJECT"] = state["project"]
    env["YOI_BROWSER_ORIGIN"] = state.get("origin", "http://localhost")
    return docker(state.get("provider"), [
        "compose", "--project-name", state["project"],
        "--project-directory", ROOT, "--file", ROOT / "compose.yaml",
        "--env-file", path.parent / "empty.env", *args,
    ], capture=capture, env=env)


def archive_image(archive):
    with tarfile.open(archive) as tar:
        manifest = json.load(tar.extractfile("manifest.json"))
        if len(manifest) != 1:
            raise ValueError("expected one image per Nix archive")
        config = tar.extractfile(manifest[0]["Config"]).read()
        tags = manifest[0]["RepoTags"]
        if len(tags) != 1 or not re.fullmatch(r"yoi-(server|runtime|webui):[^:]+", tags[0]):
            raise ValueError("unexpected Nix image repository")
        service = tags[0].split(":")[0].removeprefix("yoi-")
    return service, "sha256:" + hashlib.sha256(config).hexdigest()


def build_timeout_seconds(value):
    try:
        seconds = int(value)
    except ValueError:
        raise argparse.ArgumentTypeError("timeout must be an integer in 1..3600 seconds")
    if not 1 <= seconds <= 3600:
        raise argparse.ArgumentTypeError("timeout must be an integer in 1..3600 seconds")
    return seconds


def build(output, timeout_seconds=1800):
    provider = capture_provider()
    # Nix flakeが取り込むcommitとimage identityを一緒に記録する。
    run(["git", "diff", "--quiet", "HEAD"])
    source = run(["git", "rev-parse", "HEAD"], capture=True).strip()
    outputs = json.loads(run([
        "nix", "build", "--no-link", "--json", "--max-jobs", "1", "--cores", "2",
        *[f".#docker-{s}" for s in SERVICES],
    ], capture=True, timeout=timeout_seconds))
    images = {}
    archives = {}
    for result in outputs:
        archive = result["outputs"]["out"]
        service, image = archive_image(archive)
        if service in images:
            raise ValueError("duplicate Nix image repository")
        docker(provider, ["load", "--input", archive], timeout=180)
        docker(provider, ["image", "inspect", image], capture=True)
        images[service] = image
        archives[service] = archive
    if set(images) != set(SERVICES):
        raise ValueError("Nix build did not return all product images")
    output = Path(output).resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    save(output, {"source": source, "images": images, "archives": archives})
    print(output)


def start(images_path):
    provider = capture_provider()
    manifest = json.loads(Path(images_path).read_text())
    for service in SERVICES:
        image = manifest["images"][service]
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", image):
            raise ValueError("only immutable local image IDs are accepted")
        docker(provider, ["image", "inspect", image], capture=True)
    project = "yoi-disposable-" + uuid.uuid4().hex
    directory = STATES / project
    directory.mkdir(parents=True, mode=0o700)
    path = directory / "state.json"
    (directory / "empty.env").touch(mode=0o600)
    state = {"project": project, "source": manifest["source"], "images": manifest["images"],
             "provider": provider}
    save(path, state)
    # 失敗してもidentityを先に残す。自動削除せず同じstateでlogs/destroyできる。
    print(f"State: {path}", flush=True)
    with environment_lock(path):
        up(path, state, initialize=True)


def up(path, state, *, initialize=False):
    if state.get("destroyed"):
        raise ValueError("environment was destroyed; use start for a new empty environment")
    if not initialize and not state.get("started"):
        raise ValueError("initial start was not confirmed; inspect logs then destroy this environment")
    compose(path, state, ["up", "--detach", "webui"])
    address = compose(path, state, ["port", "webui", "80"], capture=True).strip()
    match = re.fullmatch(r"127\.0\.0\.1:([0-9]+)", address)
    if not match:
        raise ValueError(f"unexpected Web binding: {address!r}")
    state["origin"] = f"http://localhost:{match[1]}"
    save(path, state)
    if initialize:
        compose(path, state, ["run", "--rm", "--no-deps", "runtime", "identity", "init",
                              "--runtime-id", state["project"], "--fs-root", "/runtime-data"])
    compose(path, state, ["up", "--detach", "server", "runtime"])
    state["started"] = True
    save(path, state)
    print(f"URL: {state['origin']}\nState: {path}")
    print("startedはCompose起動要求の成功のみ。HTTP readyの確認ではありません。")
    print("環境ごとに新しい専用Browser profileが必須です。localhostの別portはcookieを隔離しません。")
    print("chromium --user-data-dir " + shlex.quote(str(path.parent / "browser-profile"))
          + " --new-window " + shlex.quote(state["origin"]))
    print("Serverは空DBから開始。setup STATE --handle NAME の出力を非公開で扱い、")
    print(f"{state['origin']}/hosting/setup で初回passkey登録・ログインしてください。")
    print("Runtime登録: connect STATE WORKSPACE_ID （fingerprintをBrowserと照合）")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter, epilog="""
起動: build → start --images IMAGE_JSON。Nix/Linux、Docker/Compose、Python 3.10+が必要。
現在の認可済みlocal Unix-socket Docker providerのみ使用。remote/TLSは拒否し、providerは切り替えない。
start前にendpointとdaemon IDを固定し、以後の全操作で照合する。bindingのない旧Stateは操作不可。
startedはCompose起動要求の成功でありHTTP readyではない。自動retryはしない。
環境ごとに新しい専用Browser profileが必須。localhostの別portはcookieを隔離しない。
  chromium --user-data-dir ENV_DIR/browser-profile --new-window URL
ENV_DIRはStateのある環境directory、URLは起動時の表示値。通常profileを使わない。
stopは停止のみ、upは同じデータで再開、destroyはこの環境のcontainer/network/volumeのみ破棄。
logsは認証情報を含み得るため、公開せず必要部分を秘匿して保存する。
環境専用bridgeを使う。hostのDB/config/credentials/workdirはmountしない。
外部接続の資格情報は渡さないが、egressを遮断するsandboxではない。
モデル呼出しやcommand実行のsandboxをhostに提供するものではない。
""")
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("build", help="現commitのNix imageをbuild/loadしidentityを保存")
    p.add_argument("--output", default="target/disposable-images.json")
    p.add_argument("--timeout-seconds", type=build_timeout_seconds, default=1800, metavar="INT",
                   help="Nix buildのみの上限秒数 (1..3600、既定1800)。cold buildは1800秒を超え得るため、"
                        "必要なら明示的に --timeout-seconds 3600 を指定。自動retryはしない")
    p = sub.add_parser("start", help="新しい空環境を作成。失敗時もStateを保持")
    p.add_argument("--images", default="target/disposable-images.json")
    for command in ("up", "status", "logs", "stop", "destroy", "connect", "connect-status", "setup"):
        p = sub.add_parser(command)
        p.add_argument("state", help="startが表示したstate.json")
        if command in ("connect", "connect-status"):
            p.add_argument("workspace", help="BrowserのWorkspace設定に表示されるID")
        if command == "setup":
            p.add_argument("--handle", required=True, help="新環境の初期管理者handle")
    args = parser.parse_args()
    if args.command == "build":
        build(args.output, args.timeout_seconds)
    elif args.command == "start":
        start(args.images)
    else:
        path, _ = load(args.state)
        with environment_lock(path):
            _, state = load(path)
            operate(args, path, state)


def operate(args, path, state):
    if args.command == "up":
        up(path, state)
    elif args.command == "status":
        print(f"Source: {state['source']}\nURL: {state.get('origin', 'not started')}")
        compose(path, state, ["ps", "--all"])
    elif args.command == "logs":
        compose(path, state, ["logs", "--no-color", "--tail", "200"])
    elif args.command == "stop":
        compose(path, state, ["stop", "--timeout", "10"])
    elif args.command == "destroy":
        compose(path, state, ["down", "--volumes", "--timeout", "10"])
        # 診断stateは残し、削除成功と資源残存を混同しない。
        containers = docker(state.get("provider"), ["ps", "--all", "--quiet", "--filter",
                          f"label=com.docker.compose.project={state['project']}"], capture=True)
        volumes = docker(state.get("provider"), ["volume", "ls", "--quiet", "--filter",
                       f"label=com.docker.compose.project={state['project']}"], capture=True)
        networks = docker(state.get("provider"), ["network", "ls", "--quiet", "--filter",
                        f"label=com.docker.compose.project={state['project']}"], capture=True)
        if containers.strip() or volumes.strip() or networks.strip():
            raise RuntimeError("cleanup incomplete; owned resources remain")
        state["destroyed"] = True
        save(path, state)
        print("Owned containers/volumes/networks removed; diagnostic state retained.")
    elif args.command == "setup":
        print("次の一時Bearerは初期設定専用です。共有ログやTicketへ転載しないでください。", flush=True)
        compose(path, state, ["exec", "-T", "server", "/bin/yoi-server", "hosting-admin",
                              "--handle", args.handle, "--create-user"])
    elif args.command == "connect-status":
        compose(path, state, ["exec", "-T", "runtime", "/bin/yoi-runtime", "connect", "status",
                              "--server-url", "http://127.0.0.1:8787", "--workspace-id", args.workspace,
                              "--fs-root", "/runtime-data"])
    elif args.command == "connect":
        compose(path, state, ["exec", "-T", "runtime", "/bin/yoi-runtime", "connect", "request",
                              "--server-url", "http://127.0.0.1:8787", "--workspace-id", args.workspace,
                              "--endpoint", "http://127.0.0.1:38800", "--fs-root", "/runtime-data"])
        compose(path, state, ["restart", "runtime"])
        print("BrowserのRuntime設定で申請を照合・承認し、接続テストを実行してください。")

if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"disposable: {error}", file=sys.stderr)
        sys.exit(1)
