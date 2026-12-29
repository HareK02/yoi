// CLIから保存・provider照合まで本番経路を使い、外部commandだけRunnerで差し替える。
// 実image build・Docker cleanup・HTTP ready・Browser利用の成功証拠ではない。
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import process from "node:process";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  BUILD_HELP,
  Disposable,
  environmentLock,
  HELP,
  parseArgs,
  type Provider,
  run as execute,
  type Runner,
  type RunOptions,
  save,
  SERVICES,
  type State,
} from "./disposable.ts";

type Service = (typeof SERVICES)[number];
type Call = { args: string[]; opts: RunOptions };
const PROVIDER: Provider = {
  host: "unix:///run/disposable-test.sock",
  daemon_id: "a".repeat(64),
};
const PROJECT = "yoi-disposable-" + "a".repeat(32);
const IMAGE = "sha256:" + "b".repeat(64);
const TEST_ROOT = fileURLToPath(
  new URL("../target/t966-tests/", import.meta.url),
);

function stateFixture(): State {
  return {
    project: PROJECT,
    source: "ceff",
    provider: { ...PROVIDER },
    started: true,
    images: { server: IMAGE, runtime: IMAGE, webui: IMAGE },
  };
}

async function temporary(action: (root: string) => Promise<void>) {
  await Deno.mkdir(TEST_ROOT, { recursive: true });
  const root = await Deno.makeTempDir({
    dir: TEST_ROOT,
    prefix: "boundary space ",
  });
  try {
    await action(root);
  } finally {
    await Deno.remove(root, { recursive: true });
  }
}

function recorder(reply: Runner = dockerReply) {
  const calls: Call[] = [];
  const run: Runner = async (args, opts = {}) => {
    calls.push({
      args: [...args],
      opts: { ...opts, env: opts.env && { ...opts.env } },
    });
    return await reply(args, opts);
  };
  return { calls, run };
}

function dockerArgs(args: string[]) {
  assert.equal(args[0], "docker");
  assert.equal(args[1], "--config");
  assert.deepEqual(args.slice(3, 5), ["--host", PROVIDER.host]);
  return args.slice(5);
}

function isInfo(args: string[]) {
  return args[0] === "docker" &&
    args.slice(5).join(" ") === "info --format {{.ID}}";
}

function dockerReply(args: string[]): Promise<string> {
  const command = dockerArgs(args);
  if (command[0] === "info") return Promise.resolve(PROVIDER.daemon_id + "\n");
  if (command.includes("port")) return Promise.resolve("127.0.0.1:49152\n");
  return Promise.resolve("");
}

function client(
  root: string,
  run: Runner,
  environment: Record<string, string> = { DOCKER_HOST: PROVIDER.host },
) {
  const output: string[] = [];
  const disposable = new Disposable({
    root,
    run,
    environment,
    print: (text) => output.push(text),
  });
  return { disposable, output };
}

async function ownedState(disposable: Disposable, state = stateFixture()) {
  const path = join(disposable.states, state.project, "state.json");
  await Deno.mkdir(dirname(path), { recursive: true, mode: 0o700 });
  await Deno.writeTextFile(join(dirname(path), "empty.env"), "", {
    mode: 0o600,
  });
  // 新writerで作り直さず、Pythonのindent=2と改行の保存形式を読む。
  await Deno.writeTextFile(path, JSON.stringify(state, null, 2) + "\n", {
    mode: 0o600,
  });
  return path;
}

async function readState(path: string): Promise<State> {
  return JSON.parse(await Deno.readTextFile(path));
}

async function statePaths(disposable: Disposable) {
  const paths: string[] = [];
  for await (const entry of Deno.readDir(disposable.states)) {
    if (entry.isDirectory) {
      paths.push(join(disposable.states, entry.name, "state.json"));
    }
  }
  return paths;
}

async function manifest(root: string) {
  const path = join(root, "python-images.json");
  await Deno.writeTextFile(
    path,
    JSON.stringify(
      {
        source: "ceff",
        images: stateFixture().images,
        archives: {
          server: "/nix/store/old-server",
          runtime: "/nix/store/old-runtime",
          webui: "/nix/store/old-webui",
        },
      },
      null,
      2,
    ) + "\n",
  );
  return path;
}

const CONFIG = '{ "architecture": "amd64", "config": {} }\n';
const CONFIG_ID = "sha256:" +
  createHash("sha256").update(CONFIG, "utf8").digest("hex");

function buildReply(root: string): Runner {
  // 戻り順ではなくarchive内容から役割を照合する。
  const order: Service[] = ["webui", "server", "runtime"];
  return async (args, opts) => {
    if (args[0] === "git") return args.includes("rev-parse") ? "ceff\n" : "";
    if (args[0] === "nix") {
      assert.equal(args[1], "build");
      return JSON.stringify(
        order.map((service) => ({
          outputs: { out: join(root, `${service}.tar`) },
        })),
      );
    }
    if (args[0] === "tar") {
      const service = order.find((service) =>
        args.includes(join(root, `${service}.tar`))
      );
      assert.ok(service, `unknown archive: ${args}`);
      assert.equal(opts?.capture, true);
      if (args.at(-1) === "manifest.json") {
        return JSON.stringify([{
          Config: "config.json",
          RepoTags: [`yoi-${service}:latest`],
        }]);
      }
      assert.equal(args.at(-1), "config.json");
      return CONFIG;
    }
    return await dockerReply(args);
  };
}

Deno.test("archive_identifies_service_from_content_and_hashes_exact_config_text", async () => {
  await temporary(async (root) => {
    const { run, calls } = recorder(buildReply(root));
    const { disposable } = client(root, run);
    assert.deepEqual(await disposable.archiveImage(join(root, "runtime.tar")), [
      "runtime",
      CONFIG_ID,
    ]);
    assert.equal(calls.length, 2);
    assert.ok(calls.every(({ args }) => args[0] === "tar"));
  });
});

Deno.test("load_refuses_arbitrary_project_and_moved_state", async () => {
  await temporary(async (root) => {
    const { run, calls } = recorder();
    const { disposable } = client(root, run);
    const path = join(root, "state.json");
    await Deno.writeTextFile(path, JSON.stringify({ project: "production" }));
    await assert.rejects(() => disposable.load(path), /identity/i);
    await Deno.writeTextFile(path, JSON.stringify(stateFixture()));
    await assert.rejects(() => disposable.load(path), /owned/i);
    assert.equal(calls.length, 0);
  });
});

Deno.test("compose_pins_explicit_files_and_scrubs_ambient_target_overrides", async () => {
  await temporary(async (root) => {
    const ambient = {
      COMPOSE_FILE: "production.yaml",
      COMPOSE_PROJECT_NAME: "production",
      YOI_DISPOSABLE_PROJECT: "production",
      YOI_SERVER_IMAGE: "production:latest",
      DOCKER_HOST: "tcp://remote:2375",
      DOCKER_CONTEXT: "production",
      DOCKER_CONFIG: "/changed/config",
      DOCKER_TLS_VERIFY: "1",
      PATH: "/authorized/bin",
    };
    const { run, calls } = recorder();
    const { disposable } = client(root, run, ambient);
    const state = stateFixture();
    const path = await ownedState(disposable, state);
    await disposable.compose(path, state, ["stop"]);
    for (const { args, opts } of calls) {
      dockerArgs(args);
      assert.ok(opts.env);
      assert.ok(
        !Object.keys(opts.env).some((key) =>
          key.startsWith("DOCKER_") || key.startsWith("COMPOSE_")
        ),
      );
      assert.equal(opts.env.YOI_DISPOSABLE_PROJECT, state.project);
      assert.equal(opts.env.YOI_SERVER_IMAGE, IMAGE);
      assert.equal(opts.env.PATH, ambient.PATH);
    }
    const command = calls.find(({ args }) => args.includes("compose"))!.args;
    for (
      const [option, expected] of [
        ["--file", join(root, "compose.yaml")],
        ["--project-directory", root],
        ["--project-name", state.project],
        ["--env-file", join(dirname(path), "empty.env")],
      ]
    ) assert.equal(command[command.indexOf(option) + 1], expected);
  });
});

Deno.test("setup explicitly selects the disposable server's legacy SQLite catalog", async () => {
  await temporary(async (root) => {
    const { run, calls } = recorder();
    const { disposable } = client(root, run);
    const path = await ownedState(disposable);
    await disposable.main(["setup", path, "--handle", "fixture-owner"]);
    const execs = calls.map(({ args }) => dockerArgs(args)).filter((args) =>
      args[0] === "compose" && args.includes("exec")
    );
    assert.equal(execs.length, 1);
    assert.deepEqual(execs[0].slice(execs[0].indexOf("exec")), [
      "exec",
      "-T",
      "server",
      "/bin/yoi-server",
      "hosting-admin",
      "--legacy-sqlite",
      "--handle",
      "fixture-owner",
      "--create-user",
    ]);
  });
});

Deno.test("capture_resolves_context_once_without_copying_config_or_reconsulting_context", async () => {
  await temporary(async (root) => {
    for (const explicit of [false, true]) {
      const config = join(root, "authorized config");
      await Deno.mkdir(config, { recursive: true });
      await Deno.writeTextFile(
        join(config, "config.json"),
        '{"secret":"not-to-copy"}',
      );
      const environment: Record<string, string> = { DOCKER_CONFIG: config };
      if (explicit) {
        Object.assign(environment, {
          DOCKER_CONTEXT: "local",
          DOCKER_HOST: "tcp://ignored:2375",
        });
      }
      const { run, calls } = recorder(async (args, opts) => {
        if (args.includes("context")) {
          assert.equal(args[2], config);
          assert.ok(
            !Object.keys(opts?.env ?? {}).some((key) =>
              key.startsWith("DOCKER_")
            ),
          );
          assert.equal(opts?.timeout, 30);
          if (args.includes("show")) return "local\n";
          assert.equal(args.at(-1), "local");
          return JSON.stringify([{
            Endpoints: {
              docker: { Host: PROVIDER.host, SkipTLSVerify: false },
            },
            TLSMaterial: {},
          }]);
        }
        assert.notEqual(args[2], config);
        const copied = [];
        for await (const entry of Deno.readDir(args[2])) {
          copied.push(entry.name);
        }
        assert.deepEqual(copied, []);
        return await dockerReply(args);
      });
      const { disposable } = client(root, run, environment);
      const provider = await disposable.captureProvider(environment);
      assert.deepEqual(provider, PROVIDER);
      const before = calls.length;
      environment.DOCKER_CONTEXT = "changed";
      await disposable.docker(provider, ["ps"]);
      assert.ok(
        calls.slice(before).every(({ args }) => !args.includes("context")),
      );
      assert.equal(
        calls.filter(({ args }) =>
          args.includes("inspect") && args.includes("context")
        ).length,
        1,
      );
      assert.equal(
        calls.filter(({ args }) => args.includes("show")).length,
        explicit ? 0 : 1,
      );
    }
  });
});

Deno.test("capture_explicit_host_avoids_context_discovery", async () => {
  await temporary(async (root) => {
    const { run, calls } = recorder();
    const { disposable } = client(root, run);
    assert.deepEqual(
      await disposable.captureProvider({ DOCKER_HOST: PROVIDER.host }),
      PROVIDER,
    );
    assert.equal(calls.length, 1);
    assert.ok(isInfo(calls[0].args));
  });
});

Deno.test("remote_and_tls_providers_are_rejected_before_daemon_commands", async () => {
  await temporary(async (root) => {
    for (
      const environment of [
        { DOCKER_HOST: "tcp://localhost:2375" },
        { DOCKER_HOST: "ssh://remote" },
        { DOCKER_HOST: PROVIDER.host, DOCKER_TLS_VERIFY: "1" },
        { DOCKER_CERT_PATH: "/private/certs" },
      ] as Record<string, string>[]
    ) {
      const { run, calls } = recorder();
      const { disposable } = client(root, run);
      await assert.rejects(() => disposable.captureProvider(environment));
      assert.equal(calls.length, 0);
    }
    for (
      const [host, material] of [["tcp://remote:2376", {}], [PROVIDER.host, {
        docker: ["ca.pem"],
      }]] as const
    ) {
      const { run, calls } = recorder(() =>
        Promise.resolve(JSON.stringify([{
          Endpoints: { docker: { Host: host } },
          TLSMaterial: material,
        }]))
      );
      const { disposable } = client(root, run);
      await assert.rejects(() =>
        disposable.captureProvider({ DOCKER_CONTEXT: "selected" })
      );
      assert.ok(calls.length > 0);
      assert.ok(calls.every(({ args }) => args.includes("context")));
    }
  });
});

Deno.test("missing_binding_and_wrong_or_unknown_daemon_block_every_operation", async () => {
  await temporary(async (root) => {
    const cases = [
      [undefined, PROVIDER.daemon_id],
      [null, PROVIDER.daemon_id],
      [PROVIDER, "b".repeat(64)],
      [PROVIDER, ""],
      [PROVIDER, "<no value>"],
      [PROVIDER, "null"],
      [{ host: PROVIDER.host, daemon_id: "" }, PROVIDER.daemon_id],
      [{ host: PROVIDER.host }, PROVIDER.daemon_id],
    ] as const;
    for (
      const command of [
        "up",
        "status",
        "logs",
        "stop",
        "destroy",
        "setup",
        "connect",
        "connect-status",
      ]
    ) {
      for (const [binding, identity] of cases) {
        const state = { ...stateFixture(), provider: binding } as State;
        const { run, calls } = recorder(() => Promise.resolve(identity));
        const { disposable } = client(root, run);
        const path = await ownedState(disposable, state);
        await assert.rejects(() =>
          disposable.operate(
            { command, handle: "test", workspace: "test" },
            path,
            state,
          )
        );
        assert.ok(
          calls.every(({ args }) => isInfo(args)),
          `${command} must not send an operation`,
        );
        assert.equal(state.destroyed, undefined);
        assert.equal((await readState(path)).destroyed, undefined);
      }
    }
  });
});

Deno.test("daemon_lookup_timeout_sends_no_mutation_and_postcheck_rejects_swapped_daemon", async () => {
  await temporary(async (root) => {
    const timeout = new Error("docker info timeout");
    const timed = recorder((_args, opts) => {
      assert.equal(opts?.timeout, 30);
      throw timeout;
    });
    const first = client(root, timed.run).disposable;
    await assert.rejects(
      () => first.docker(PROVIDER, ["compose", "down", "--volumes"]),
      (error) => error === timeout,
    );
    assert.equal(timed.calls.length, 1);
    assert.ok(isInfo(timed.calls[0].args));
    let mutated = false;
    const swapped = recorder((args) => {
      if (isInfo(args)) {
        return Promise.resolve(mutated ? "b".repeat(64) : PROVIDER.daemon_id);
      }
      mutated = true;
      return Promise.resolve("");
    });
    await assert.rejects(
      () => client(root, swapped.run).disposable.docker(PROVIDER, ["ps"]),
      /identity|mismatch|confirmed/i,
    );
    assert.equal(mutated, true);
    assert.equal(swapped.calls.filter(({ args }) => !isInfo(args)).length, 1);
  });
});

Deno.test("build_cli_scopes_timeout_to_nix_and_loads_content_identified_images_on_one_provider", async () => {
  await temporary(async (root) => {
    for (
      const [options, expected] of [
        [[], 1800],
        [["--timeout-seconds", "1"], 1],
        [["--timeout-seconds", "2345"], 2345],
        [["--timeout-seconds", "3600"], 3600],
      ] as const
    ) {
      const path = join(root, `images-${expected}.json`);
      const { run, calls } = recorder(buildReply(root));
      const { disposable } = client(root, run);
      await disposable.main(["build", "--output", path, ...options]);
      const nix = calls.filter(({ args }) => args[0] === "nix");
      assert.equal(nix.length, 1);
      assert.equal(nix[0].opts.timeout, expected);
      for (const service of SERVICES) {
        assert.ok(nix[0].args.includes(`.#docker-${service}`));
      }
      const docker = calls.filter(({ args }) => args[0] === "docker");
      assert.equal(
        docker.filter(({ args }) => dockerArgs(args)[0] === "load").length,
        3,
      );
      assert.equal(
        docker.filter(({ args }) =>
          dockerArgs(args).slice(0, 2).join(" ") === "image inspect"
        ).length,
        3,
      );
      for (const { args, opts } of docker) {
        const command = dockerArgs(args);
        assert.equal(
          opts.timeout,
          command[0] === "load" ? 180 : command[0] === "info" ? 30 : 120,
        );
      }
      for (const { opts } of calls.filter(({ args }) => args[0] === "git")) {
        assert.equal(opts.timeout, undefined);
      }
      const saved = JSON.parse(await Deno.readTextFile(path));
      assert.equal(saved.source, "ceff");
      assert.deepEqual(saved.images, {
        server: CONFIG_ID,
        runtime: CONFIG_ID,
        webui: CONFIG_ID,
      });
      for (const service of SERVICES) {
        assert.equal(saved.archives[service], join(root, `${service}.tar`));
      }
    }
  });
});

Deno.test("build_cli_rejects_invalid_timeouts_before_any_command", async () => {
  await temporary(async (root) => {
    for (
      const value of [
        "0",
        "-1",
        "3601",
        "999999999999",
        "1.5",
        "inf",
        "none",
        "abc",
        "",
      ]
    ) {
      const { run, calls } = recorder();
      const { disposable } = client(root, run);
      assert.throws(() => parseArgs(["build", "--timeout-seconds", value]));
      await assert.rejects(() =>
        disposable.main(["build", "--timeout-seconds", value])
      );
      assert.equal(calls.length, 0, `invalid timeout ${JSON.stringify(value)}`);
    }
  });
});

Deno.test("build_timeout_does_not_retry_load_or_publish_a_manifest", async () => {
  await temporary(async (root) => {
    const timeout = new Error("nix build timeout");
    const { run, calls } = recorder(async (args, opts) => {
      if (args[0] === "git") return args.includes("rev-parse") ? "ceff\n" : "";
      if (args[0] === "nix") {
        assert.equal(opts?.timeout, 3600);
        throw timeout;
      }
      return await dockerReply(args);
    });
    const { disposable } = client(root, run);
    const path = join(root, "not-published.json");
    await assert.rejects(
      () =>
        disposable.main([
          "build",
          "--output",
          path,
          "--timeout-seconds",
          "3600",
        ]),
      (error) => error === timeout,
    );
    assert.equal(calls.filter(({ args }) => args[0] === "nix").length, 1);
    // provider取得のinfo以外に、失敗後のimage load/inspectを送らない。
    assert.ok(
      calls.filter(({ args }) => args[0] === "docker").every(({ args }) =>
        isInfo(args)
      ),
    );
    await assert.rejects(() => Deno.stat(path), Deno.errors.NotFound);
  });
});

Deno.test("help_documents_finite_cold_build_override_and_required_cookie_isolation_without_commands", async () => {
  await temporary(async (root) => {
    const { run, calls } = recorder();
    const { disposable, output } = client(root, run);
    await disposable.main(["build", "--help"]);
    const text = output.join("\n").replace(/\s+/g, " ");
    for (
      const expected of [
        "--timeout-seconds INT",
        "1..3600",
        "既定1800",
        "cold build",
        "1800秒を超え得る",
        "--timeout-seconds 3600",
        "自動retryはしない",
      ]
    ) {
      assert.ok(text.includes(expected), expected);
      assert.ok(BUILD_HELP.replace(/\s+/g, " ").includes(expected), expected);
    }
    output.length = 0;
    await disposable.main(["--help"]);
    for (
      const expected of [
        "chromium --user-data-dir ENV_DIR/browser-profile --new-window URL",
        "必須",
        "cookieを隔離しない",
      ]
    ) {
      assert.ok(output.join("\n").includes(expected), expected);
      assert.ok(HELP.includes(expected), expected);
    }
    assert.equal(calls.length, 0);
  });
});

Deno.test("failed_start_retains_pinned_identity_and_unconfirmed_state_without_automatic_cleanup", async () => {
  await temporary(async (root) => {
    const failed = new Error("compose failed");
    const { run, calls } = recorder(async (args) => {
      if (args.includes("compose")) throw failed;
      return await dockerReply(args);
    });
    const { disposable } = client(root, run);
    await assert.rejects(
      async () => disposable.start(await manifest(root)),
      (error) => error === failed,
    );
    const paths = await statePaths(disposable);
    assert.equal(paths.length, 1);
    const state = await readState(paths[0]);
    assert.deepEqual(state.provider, PROVIDER);
    assert.equal(state.started, undefined);
    assert.equal(state.destroyed, undefined);
    assert.equal(state.source, "ceff");
    assert.ok(!calls.some(({ args }) => args.includes("down")));
    const [, loaded] = await disposable.load(paths[0]);
    assert.deepEqual(loaded, state);
    await environmentLock(paths[0], async () => {}); // startの失敗でも排他を解放する。
  });
});

Deno.test("destroy_marks_state_only_after_certain_cleanup_on_the_same_daemon", async () => {
  await temporary(async (root) => {
    for (
      const failure of [
        "down-timeout",
        "list-timeout",
        "container",
        "volume",
        "network",
        "changed-after-down",
        undefined,
      ]
    ) {
      let downSeen = false;
      const { run, calls } = recorder(async (args) => {
        const command = dockerArgs(args);
        if (command.includes("down")) {
          downSeen = true;
          if (failure === "down-timeout") throw new Error("down timeout");
        }
        if (downSeen && failure === "changed-after-down" && isInfo(args)) {
          return "b".repeat(64);
        }
        const listing = command[0] === "ps" || command[1] === "ls";
        if (listing) {
          if (failure === "list-timeout") throw new Error("list timeout");
          const kind = command[0] === "ps" ? "container" : command[0];
          assert.ok(
            command.includes(`label=com.docker.compose.project=${PROJECT}`),
          );
          if (failure === kind) return "owned-resource\n";
        }
        return await dockerReply(args);
      });
      const { disposable } = client(root, run);
      const state = stateFixture();
      const path = await ownedState(disposable, state);
      const action = () =>
        disposable.operate({ command: "destroy" }, path, state);
      if (failure) await assert.rejects(action);
      else await action();
      assert.equal(
        Boolean((await readState(path)).destroyed),
        failure === undefined,
        failure,
      );
      assert.ok(calls.every(({ args }) => dockerArgs(args)));
      if (!failure) {
        const commands = calls.filter(({ args }) => !isInfo(args)).map((
          { args },
        ) => dockerArgs(args));
        assert.ok(
          commands.some((args) =>
            args.includes("down") && args.includes("--volumes")
          ),
        );
        assert.ok(commands.some((args) => args[0] === "ps"));
        for (const kind of ["volume", "network"]) {
          assert.ok(
            commands.some((args) => args[0] === kind && args[1] === "ls"),
          );
        }
      }
    }
  });
});

Deno.test("python_manifest_start_persists_private_state_and_quotes_required_isolated_browser_profile", async () => {
  await temporary(async (root) => {
    const { run, calls } = recorder();
    const { disposable, output } = client(root, run);
    const path = await disposable.start(await manifest(root));
    const state = await readState(path);
    assert.equal(path, join(disposable.states, state.project, "state.json"));
    assert.match(state.project, /^yoi-disposable-[0-9a-f]{32}$/);
    assert.equal(state.started, true);
    assert.equal(state.source, "ceff");
    assert.deepEqual(state.images, stateFixture().images);
    assert.deepEqual(state.provider, PROVIDER);
    assert.equal(state.origin, "http://localhost:49152");
    const text = output.join("\n");
    for (
      const expected of [
        "必須",
        "cookieを隔離しません",
        "HTTP readyの確認ではありません",
      ]
    ) assert.ok(text.includes(expected), expected);
    const launches = text.split("\n").filter((line) =>
      line.startsWith("chromium ")
    );
    assert.equal(launches.length, 1);
    // 表示commandを実行せず分解する。fixtureには空白を含める。
    const tokens = launches[0].match(/'[^']*'|"[^"]*"|[^\s]+/g)!.map((token) =>
      token.replace(/^(['"])(.*)\1$/, "$2")
    );
    assert.deepEqual(tokens, [
      "chromium",
      "--user-data-dir",
      join(dirname(path), "browser-profile"),
      "--new-window",
      state.origin,
    ]);
    if (Deno.build.os !== "windows") {
      assert.equal((await Deno.stat(dirname(path))).mode! & 0o777, 0o700);
      for (const file of [path, join(dirname(path), "empty.env")]) {
        assert.equal((await Deno.stat(file)).mode! & 0o777, 0o600);
      }
    }
    assert.ok(
      calls.filter(({ args }) => args[0] === "docker").every(({ args }) =>
        dockerArgs(args)
      ),
    );
  });
});

Deno.test("python_state_in_owned_root_is_loaded_without_identity_replacement_and_cli_uses_it", async () => {
  await temporary(async (root) => {
    const { run, calls } = recorder();
    const { disposable } = client(root, run);
    const state = stateFixture();
    const path = await ownedState(disposable, state);
    const before = await Deno.readTextFile(path);
    assert.deepEqual(await disposable.load(path), [resolve(path), state]);
    await disposable.main(["status", path]);
    assert.equal(await Deno.readTextFile(path), before);
    assert.deepEqual(await statePaths(disposable), [path]);
    const compose = calls.find(({ args }) => args.includes("compose"))!.args;
    assert.equal(compose[compose.indexOf("--project-name") + 1], PROJECT);
    assert.ok(calls.every(({ args }) => dockerArgs(args)));

    const missingBinding = { ...stateFixture() };
    delete missingBinding.provider;
    await Deno.writeTextFile(
      path,
      JSON.stringify(missingBinding, null, 2) + "\n",
    );
    const old = await Deno.readTextFile(path);
    calls.length = 0;
    await assert.rejects(() => disposable.main(["stop", path]));
    assert.equal(await Deno.readTextFile(path), old);
    assert.equal(
      calls.length,
      0,
      "must not adopt current provider into an unbound legacy state",
    );
  });
});

Deno.test("environment_lock_rejects_concurrent_ownership_and_releases_on_error", async () => {
  await temporary(async (root) => {
    const path = join(root, "state.json");
    const sentinel = new Error("action failed");
    await assert.rejects(() =>
      environmentLock(path, async () => {
        let entered = false;
        await assert.rejects(() =>
          environmentLock(path, () => {
            entered = true;
            return Promise.resolve();
          }), /another operation|owns|lock/i);
        assert.equal(entered, false);
        throw sentinel;
      }), (error) => error === sentinel);
    let reacquired = false;
    await environmentLock(path, () => {
      reacquired = true;
      return Promise.resolve();
    });
    assert.equal(reacquired, true);
  });
});

Deno.test({
  name:
    "environment_lock_contends_with_external_flock_and_independent_descriptors",
  ignore: Deno.build.os !== "linux",
  fn: async () => {
    await temporary(async (root) => {
      const path = join(root, "state.json");
      const lockPath = join(root, "operation.lock");
      const externalTry = () =>
        new Deno.Command("flock", {
          args: ["--nonblock", lockPath, "true"],
          clearEnv: true,
          env: { PATH: Deno.env.get("PATH") ?? "" },
          stdout: "null",
          stderr: "piped",
        }).output();
      await environmentLock(path, async () => {
        assert.equal(
          (await externalTry()).code,
          1,
          "external flock must see Deno's lock",
        );
      });
      assert.equal(
        (await externalTry()).code,
        0,
        "external flock can acquire after release",
      );
      // Python版と同じflock系のOS排他で競合する。
      const external = await Deno.open(lockPath, { read: true, write: true });
      try {
        await external.lock(true);
        let entered = false;
        await assert.rejects(() =>
          environmentLock(path, () => {
            entered = true;
            return Promise.resolve();
          }), /another operation|owns|lock/i);
        assert.equal(entered, false);
      } finally {
        await external.unlock();
        external.close();
      }
      await environmentLock(path, async () => {});
    });
  },
});

Deno.test("destroyed_and_unconfirmed_environments_cannot_be_restarted", async () => {
  await temporary(async (root) => {
    for (const destroyed of [true, false]) {
      const state = stateFixture();
      if (destroyed) state.destroyed = true;
      else delete state.started;
      const { run, calls } = recorder();
      const { disposable } = client(root, run);
      const path = await ownedState(disposable, state);
      await assert.rejects(() => disposable.up(path, state));
      assert.equal(calls.length, 0);
    }
  });
});

Deno.test("save_replaces_atomically_with_private_mode_and_preserves_previous_state_on_failure", async () => {
  await temporary(async (root) => {
    const path = join(root, "state.json");
    await save(path, { source: "old" });
    const old = await Deno.open(path, { read: true });
    try {
      await save(path, { source: "new" });
      assert.deepEqual(JSON.parse(await Deno.readTextFile(path)), {
        source: "new",
      });
      // 既存descriptorは旧inodeを読み、書込み途中のtruncateを見ない。
      const buffer = new Uint8Array(4096);
      const count = await old.read(buffer);
      assert.deepEqual(
        JSON.parse(new TextDecoder().decode(buffer.subarray(0, count ?? 0))),
        { source: "old" },
      );
    } finally {
      old.close();
    }
    if (Deno.build.os !== "windows") {
      assert.equal((await Deno.stat(path)).mode! & 0o777, 0o600);
    }
    const cyclic: Record<string, unknown> = {};
    cyclic.self = cyclic;
    await assert.rejects(() => save(path, cyclic));
    assert.deepEqual(JSON.parse(await Deno.readTextFile(path)), {
      source: "new",
    });
    const entries = [];
    for await (const entry of Deno.readDir(root)) entries.push(entry.name);
    assert.deepEqual(
      entries,
      ["state.json"],
      "no failed write temporary or lock artifacts",
    );
  });
});

Deno.test("command_runner_preserves_utf8_output_and_rejects_exit_and_spawn_failures", async () => {
  assert.equal(
    await execute([
      Deno.execPath(),
      "eval",
      'Deno.stdout.writeSync(new TextEncoder().encode("日本語\\n"))',
    ], { capture: true }),
    "日本語\n",
  );
  await assert.rejects(
    () => execute([Deno.execPath(), "eval", "Deno.exit(7)"]),
    /exited 7/,
  );
  await assert.rejects(
    () => execute(["/no-such-disposable-command"]),
    /could not start/,
  );
});

Deno.test("command_runner_streams_stdout_and_inherits_interactive_stdin_without_shell_expansion", async () => {
  await temporary(async (root) => {
    const script = join(root, "interactive.ts");
    const module = new URL("./disposable.ts", import.meta.url).href;
    await Deno.writeTextFile(
      script,
      `import {run} from ${
        JSON.stringify(module)
      }; await run([Deno.execPath(), "eval", 'const input=await new Response(Deno.stdin.readable).text(); console.log(JSON.stringify({input,args:Deno.args}));', "literal;not-a-shell" ]);`,
    );
    const child = new Deno.Command(Deno.execPath(), {
      args: ["run", "--allow-run", "--allow-env", script],
      stdin: "piped",
      stdout: "piped",
      stderr: "piped",
    }).spawn();
    const writer = child.stdin.getWriter();
    await writer.write(new TextEncoder().encode("yes\n"));
    await writer.close();
    const result = await child.output();
    assert.equal(result.code, 0, new TextDecoder().decode(result.stderr));
    assert.deepEqual(JSON.parse(new TextDecoder().decode(result.stdout)), {
      input: "yes\n",
      args: ["literal;not-a-shell"],
    });
  });
});

Deno.test("command_timeout_and_abort_reap_the_owned_process_group_without_retry", async () => {
  await temporary(async (root) => {
    for (const mode of ["timeout-tree", "abort-tree", "timeout-stubborn"]) {
      const pidPath = join(root, `pids-${mode}.json`);
      // groupの子はTERMで終了し、親がreapする。TERM無視の単独子はKILLを必要とする。
      const code = mode === "timeout-stubborn"
        ? `Deno.addSignalListener("SIGTERM",()=>{}); await Deno.writeTextFile(${
          JSON.stringify(pidPath)
        },JSON.stringify([Deno.pid])); setInterval(()=>{},1000);`
        : `const child = new Deno.Command(Deno.execPath(), {args:["eval", 'setInterval(()=>{},1000);'],stdin:"null",stdout:"null",stderr:"null"}).spawn(); Deno.addSignalListener("SIGTERM",async()=>{await child.status;Deno.exit(0)}); await Deno.writeTextFile(${
          JSON.stringify(pidPath)
        },JSON.stringify([Deno.pid,child.pid])); setInterval(()=>{},1000);`;
      const controller = new AbortController();
      const abort = mode === "abort-tree";
      const timer = abort
        ? setTimeout(() => controller.abort(), 500)
        : undefined;
      const started = performance.now();
      try {
        await assert.rejects(
          () =>
            execute([Deno.execPath(), "eval", code], {
              capture: true,
              timeout: abort ? 5 : 0.5,
              signal: controller.signal,
            }),
          abort ? /cancelled/ : /timeout/,
        );
      } finally {
        clearTimeout(timer);
      }
      assert.ok(performance.now() - started < 5000, "finite child cleanup");
      const pids: number[] = JSON.parse(await Deno.readTextFile(pidPath));
      assert.equal(pids.length, mode === "timeout-stubborn" ? 1 : 2);
      for (const pid of pids) {
        assert.throws(
          () => process.kill(pid, 0),
          (error: unknown) => (error as NodeJS.ErrnoException).code === "ESRCH",
          `owned child ${pid} must be reaped`,
        );
      }
    }
  });
});
