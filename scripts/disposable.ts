#!/usr/bin/env -S deno run --allow-read --allow-write --allow-env --allow-run
// 実製品の使い捨てCompose環境。手順は deno task disposable --help とMRのrunbookへ。
import { spawn } from "node:child_process";
import process from "node:process";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const SERVICES = ["server", "runtime", "webui"] as const;
export type Service = typeof SERVICES[number];
export interface Provider {
  host: string;
  daemon_id: string;
}
export interface State {
  project: string;
  source: string;
  images: Record<Service, string>;
  provider?: Provider;
  origin?: string;
  started?: boolean;
  destroyed?: boolean;
}
export interface RunOptions {
  capture?: boolean;
  timeout?: number;
  env?: Record<string, string>;
  cwd?: string;
  signal?: AbortSignal;
}
export type Runner = (args: string[], options?: RunOptions) => Promise<string>;
const ROOT = fileURLToPath(new URL("../", import.meta.url));
const IMAGE = /^sha256:[0-9a-f]{64}$/;
const PROJECT = /^yoi-disposable-[0-9a-f]{32}$/;

// tools/test.tsと同じLinux process-group境界。timeout/取消後は子孫も回収し、
// commandの成功とは扱わない。別sessionへ離脱した子孫の停止までは保証しない。
export async function run(
  args: string[],
  options: RunOptions = {},
): Promise<string> {
  const { capture = false, timeout = 120, signal } = options;
  if (!Number.isFinite(timeout) || timeout <= 0) {
    throw new Error("invalid command timeout");
  }
  signal?.throwIfAborted();
  const child = spawn(args[0], args.slice(1), {
    cwd: options.cwd ?? ROOT,
    env: options.env ?? Deno.env.toObject(),
    detached: true,
    stdio: ["inherit", capture ? "pipe" : "inherit", "inherit"],
  });
  const chunks: Uint8Array[] = [];
  let size = 0;
  let failure: Error | undefined;
  let stopping: Promise<void> | undefined;
  let closed = false;
  let code: number | null = null;
  const close = new Promise<void>((done) => {
    child.once("close", (value) => {
      code = value;
      closed = true;
      done();
    });
  });
  const killGroup = (sig: "SIGTERM" | "SIGKILL") => {
    if (child.pid === undefined) return;
    try {
      process.kill(-child.pid, sig);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ESRCH") {
        failure = error as Error;
      }
    }
  };
  let finishStop!: () => void;
  const stopped = new Promise<void>((done) => finishStop = done);
  const stop = (reason: string) => {
    failure ??= new Error(`${args[0]}: ${reason}; operation not confirmed`);
    if (stopping) return;
    stopping = (async () => {
      killGroup("SIGTERM");
      // leaderが先に閉じても、TERMを無視する同groupの子を残さない。
      await new Promise((done) => setTimeout(done, 250));
      killGroup("SIGKILL");
      let drain: ReturnType<typeof setTimeout> | undefined;
      await Promise.race([
        close,
        new Promise<void>((done) => drain = setTimeout(done, 2000)),
      ]);
      clearTimeout(drain);
      if (!closed) {
        child.stdout?.destroy();
        child.unref();
        failure = new Error(`${args[0]}: child cleanup unconfirmed`);
      }
      finishStop();
    })();
  };
  child.on("error", () => stop("could not start command"));
  child.stdout?.on("error", () => stop("could not read command output"));
  child.stdout?.on("data", (data: Uint8Array) => {
    size += data.length;
    if (size > 16 * 1024 * 1024) stop("captured output exceeds 16 MiB");
    else chunks.push(data);
  });
  const interrupt = () => stop("cancelled (SIGINT)");
  const terminate = () => stop("cancelled (SIGTERM)");
  const abort = () => stop("cancelled");
  Deno.addSignalListener("SIGINT", interrupt);
  Deno.addSignalListener("SIGTERM", terminate);
  signal?.addEventListener("abort", abort, { once: true });
  const deadline = setTimeout(
    () => stop(`timeout after ${timeout}s`),
    timeout * 1000,
  );
  try {
    if (signal?.aborted) abort();
    await Promise.race([close, stopped]);
    clearTimeout(deadline);
    if (stopping) await stopping;
    if (failure) throw failure;
    if (code !== 0) {
      throw new Error(`${args[0]} exited ${code}; operation not confirmed`);
    }
    const bytes = new Uint8Array(size);
    let offset = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, offset);
      offset += chunk.length;
    }
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } finally {
    clearTimeout(deadline);
    signal?.removeEventListener("abort", abort);
    Deno.removeSignalListener("SIGINT", interrupt);
    Deno.removeSignalListener("SIGTERM", terminate);
  }
}

// 同directoryでprivateな一時fileを作りrenameする。既存Python JSONのkeyと値は保つ。
// 電源断に対する一度だけ実行の保証や、外部Docker副作用とのtransactionではない。
export async function save(path: string, value: unknown): Promise<void> {
  const temporary = await Deno.makeTempFile({
    dir: dirname(path),
    prefix: ".state-",
  });
  try {
    await Deno.writeTextFile(temporary, JSON.stringify(value, null, 2) + "\n");
    await Deno.chmod(temporary, 0o600);
    await Deno.rename(temporary, path);
  } finally {
    await Deno.remove(temporary).catch((error) => {
      if (!(error instanceof Deno.errors.NotFound)) throw error;
    });
  }
}

export async function environmentLock<T>(
  path: string,
  action: () => Promise<T>,
): Promise<T> {
  // 同じoperation.lock inodeを使うLinux flock。Python版の排他と競合し、
  // stale lockfileの削除/新identityへの置換はしない。closeは例外時にも解放する。
  using lock = await Deno.open(join(dirname(path), "operation.lock"), {
    create: true,
    append: true,
    mode: 0o600,
  });
  if (!await lock.tryLock(true)) {
    throw new Error(
      "another operation owns this environment; no command was sent",
    );
  }
  return await action();
}

function record(value: unknown): Record<string, unknown> {
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    throw new Error("expected JSON object");
  }
  return value as Record<string, unknown>;
}
function images(value: unknown): Record<Service, string> {
  const object = record(value);
  for (const service of SERVICES) {
    if (typeof object[service] !== "string" || !IMAGE.test(object[service])) {
      throw new Error("only immutable local image IDs are accepted");
    }
  }
  return object as Record<Service, string>;
}
function source(value: unknown): string {
  if (typeof value !== "string" || !value.trim()) {
    throw new Error("missing image source");
  }
  return value;
}
export function dockerEnvironment(
  environment: Record<string, string>,
): Record<string, string> {
  return Object.fromEntries(
    Object.entries(environment).filter(([key]) =>
      !["DOCKER_", "COMPOSE_", "YOI_"].some((prefix) => key.startsWith(prefix))
    ),
  );
}
async function canonical(path: string): Promise<string> {
  const absolute = resolve(path);
  try {
    return await Deno.realPath(absolute);
  } catch (error) {
    if (!(error instanceof Deno.errors.NotFound)) throw error;
    const parent = dirname(absolute);
    if (parent === absolute) throw error;
    return join(
      await canonical(parent),
      absolute.slice(parent.length + (parent === "/" ? 0 : 1)),
    );
  }
}
export async function localEndpoint(host: unknown): Promise<string> {
  if (
    typeof host !== "string" || !host.startsWith("unix:///") ||
    /[\\?#\n\r\0]/.test(host)
  ) {
    throw new Error(
      "only local Unix-socket Docker providers are supported; no remote/TLS switch",
    );
  }
  return "unix://" + await canonical(host.slice("unix://".length));
}
export function validDaemonId(value: unknown): string {
  if (
    typeof value !== "string" ||
    !/^(?:[0-9a-f]{64}|[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}|[A-Z2-7]{4}(?::[A-Z2-7]{4}){11})$/
      .test(value)
  ) {
    throw new Error("Docker daemon identity is missing or unknown");
  }
  return value;
}

export class Disposable {
  readonly root: string;
  readonly states: string;
  readonly environment: Record<string, string>;
  readonly print: (text: string) => void;
  readonly run: Runner;
  constructor(options: {
    root?: string;
    run?: Runner;
    environment?: Record<string, string>;
    print?: (text: string) => void;
  } = {}) {
    this.root = resolve(options.root ?? ROOT);
    this.states = join(this.root, "target", "disposable");
    this.environment = { ...(options.environment ?? Deno.env.toObject()) };
    this.print = options.print ?? console.log;
    const execute = options.run ?? run;
    this.run = (args, opts) =>
      execute(args, { cwd: this.root, env: this.environment, ...opts });
  }

  async load(input: string): Promise<[string, State]> {
    const path = await Deno.realPath(resolve(input));
    const state = record(JSON.parse(await Deno.readTextFile(path)));
    if (typeof state.project !== "string" || !PROJECT.test(state.project)) {
      throw new Error("invalid disposable project identity");
    }
    if (
      path !== join(await canonical(this.states), state.project, "state.json")
    ) {
      throw new Error(
        "state must remain in its owned target/disposable directory",
      );
    }
    images(state.images);
    source(state.source);
    for (const key of ["started", "destroyed"]) {
      if (state[key] !== undefined && typeof state[key] !== "boolean") {
        throw new Error(`invalid ${key}`);
      }
    }
    if (
      state.origin !== undefined &&
      (typeof state.origin !== "string" ||
        !/^http:\/\/localhost:[0-9]+$/.test(state.origin))
    ) {
      throw new Error("invalid browser origin");
    }
    return [path, state as unknown as State];
  }

  async dockerClient<T>(
    provider: { host: string },
    environment: Record<string, string>,
    action: (client: string[], env: Record<string, string>) => Promise<T>,
  ): Promise<T> {
    const host = await localEndpoint(provider.host);
    const env = Object.fromEntries(
      Object.entries(environment).filter(([key]) => !key.startsWith("DOCKER_")),
    );
    // 空configでcurrentContext/認証/plugin設定を継承せず、秘密も複製しない。
    const config = await Deno.makeTempDir({ prefix: "yoi-disposable-docker-" });
    try {
      return await action(["docker", "--config", config, "--host", host], env);
    } finally {
      await Deno.remove(config, { recursive: true });
    }
  }
  async daemonIdentity(
    client: string[],
    env: Record<string, string>,
  ): Promise<string> {
    return validDaemonId(
      (await this.run([...client, "info", "--format", "{{.ID}}"], {
        capture: true,
        env,
        timeout: 30,
      })).trim(),
    );
  }
  async captureProvider(environment = this.environment): Promise<Provider> {
    if (
      ["DOCKER_TLS", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH"].some((key) =>
        environment[key]
      )
    ) {
      throw new Error(
        "Docker TLS configuration is unsupported; no provider was changed",
      );
    }
    let host = environment.DOCKER_HOST;
    let context = environment.DOCKER_CONTEXT;
    if (context || !host) {
      const config = await canonical(
        environment.DOCKER_CONFIG || join(environment.HOME || "", ".docker"),
      );
      const client = ["docker", "--config", config, "context"];
      const env = dockerEnvironment(environment);
      if (!context) {
        context = (await this.run([...client, "show"], {
          capture: true,
          env,
          timeout: 30,
        })).trim();
      }
      if (!context || context.startsWith("-")) {
        throw new Error("Docker context is unknown");
      }
      const contexts: unknown = JSON.parse(
        await this.run([...client, "inspect", context], {
          capture: true,
          env,
          timeout: 30,
        }),
      );
      if (!Array.isArray(contexts) || contexts.length !== 1) {
        throw new Error("Docker context is unknown");
      }
      const selected = record(contexts[0]);
      const endpoint = record(record(selected.Endpoints).docker);
      if (
        Object.keys(record(selected.TLSMaterial ?? {})).length ||
        endpoint.SkipTLSVerify
      ) {
        throw new Error("Docker context TLS configuration is unsupported");
      }
      host = endpoint.Host as string;
    }
    const provider = { host: await localEndpoint(host), daemon_id: "" };
    provider.daemon_id = await this.dockerClient(
      provider,
      environment,
      (client, env) => this.daemonIdentity(client, env),
    );
    return provider;
  }
  async docker(
    provider: Provider | undefined,
    args: string[],
    options: RunOptions = {},
  ): Promise<string> {
    if (!provider || !provider.host || !provider.daemon_id) {
      throw new Error(
        "missing Docker provider binding; existing state cannot be adopted automatically",
      );
    }
    const expected = validDaemonId(provider.daemon_id);
    return await this.dockerClient(
      provider,
      options.env ?? dockerEnvironment(this.environment),
      async (client, env) => {
        const verify = async () => {
          if (await this.daemonIdentity(client, env) !== expected) {
            throw new Error(
              "Docker daemon identity mismatch; operation not confirmed",
            );
          }
        };
        await verify();
        const result = await this.run([...client, ...args], {
          timeout: 120,
          ...options,
          env,
        });
        // socket差替えも成功扱いせず、cleanupの不確実性を保持する。
        await verify();
        return result;
      },
    );
  }
  async compose(
    path: string,
    state: State,
    args: string[],
    options: RunOptions = {},
  ): Promise<string> {
    const env = dockerEnvironment(this.environment);
    for (const service of SERVICES) {
      env[`YOI_${service.toUpperCase()}_IMAGE`] = state.images[service];
    }
    env.YOI_DISPOSABLE_PROJECT = state.project;
    env.YOI_BROWSER_ORIGIN = state.origin ?? "http://localhost";
    return await this.docker(state.provider, [
      "compose",
      "--project-name",
      state.project,
      "--project-directory",
      this.root,
      "--file",
      join(this.root, "compose.yaml"),
      "--env-file",
      join(dirname(path), "empty.env"),
      ...args,
    ], { ...options, env });
  }
  async archiveImage(archive: string): Promise<[Service, string]> {
    // Nix shell既存のtarでstdoutだけ読む。展開/mountや外部packageを追加しない。
    const read = (member: string) =>
      this.run(["tar", "-xOf", archive, "--", member], {
        capture: true,
        timeout: 120,
      });
    const manifest: unknown = JSON.parse(await read("manifest.json"));
    if (!Array.isArray(manifest) || manifest.length !== 1) {
      throw new Error("expected one image per Nix archive");
    }
    const entry = record(manifest[0]);
    const tags = entry.RepoTags;
    if (
      !Array.isArray(tags) || tags.length !== 1 ||
      typeof tags[0] !== "string" ||
      !/^yoi-(server|runtime|webui):[^:]+$/.test(tags[0])
    ) {
      throw new Error("unexpected Nix image repository");
    }
    if (
      typeof entry.Config !== "string" ||
      !/^[a-zA-Z0-9_./-]+$/.test(entry.Config) ||
      entry.Config.split("/").includes("..")
    ) {
      throw new Error("invalid Nix image config member");
    }
    const config = await read(entry.Config);
    const hash = new Uint8Array(
      await crypto.subtle.digest("SHA-256", new TextEncoder().encode(config)),
    );
    const image = "sha256:" +
      Array.from(hash, (b) => b.toString(16).padStart(2, "0")).join("");
    return [tags[0].split(":")[0].slice(4) as Service, image];
  }
  async build(output: string, timeoutSeconds = 1800): Promise<void> {
    const provider = await this.captureProvider();
    await this.run(["git", "diff", "--quiet", "HEAD"]);
    const sourceRef =
      (await this.run(["git", "rev-parse", "HEAD"], { capture: true })).trim();
    const outputs = JSON.parse(
      await this.run([
        "nix",
        "build",
        "--no-link",
        "--json",
        "--max-jobs",
        "1",
        "--cores",
        "2",
        ...SERVICES.map((service) => `.#docker-${service}`),
      ], { capture: true, timeout: timeoutSeconds }),
    );
    const built: Partial<Record<Service, string>> = {};
    const archives: Partial<Record<Service, string>> = {};
    for (const result of outputs) {
      const archive = result.outputs.out;
      const [service, image] = await this.archiveImage(archive);
      if (built[service]) throw new Error("duplicate Nix image repository");
      await this.docker(provider, ["load", "--input", archive], {
        timeout: 180,
      });
      await this.docker(provider, ["image", "inspect", image], {
        capture: true,
      });
      built[service] = image;
      archives[service] = archive;
    }
    if (Object.keys(built).length !== SERVICES.length) {
      throw new Error("Nix build did not return all product images");
    }
    output = resolve(output);
    await Deno.mkdir(dirname(output), { recursive: true });
    await save(output, { source: sourceRef, images: built, archives });
    this.print(output);
  }
  async start(imagesPath: string): Promise<string> {
    const manifest = record(JSON.parse(await Deno.readTextFile(imagesPath)));
    const selected = images(manifest.images);
    const sourceRef = source(manifest.source);
    const provider = await this.captureProvider();
    for (const service of SERVICES) {
      await this.docker(provider, ["image", "inspect", selected[service]], {
        capture: true,
      });
    }
    const project = "yoi-disposable-" + crypto.randomUUID().replaceAll("-", "");
    const directory = join(this.states, project);
    await Deno.mkdir(this.states, { recursive: true });
    await Deno.mkdir(directory, { mode: 0o700 });
    const path = join(directory, "state.json");
    await Deno.writeTextFile(join(directory, "empty.env"), "", {
      createNew: true,
      mode: 0o600,
    });
    const state: State = {
      project,
      source: sourceRef,
      images: selected,
      provider,
    };
    await save(path, state);
    // 失敗時もidentityを先に残す。同じstateでlogs/destroyし、暗黙cleanupしない。
    this.print(`State: ${path}`);
    await environmentLock(path, () => this.up(path, state, true));
    return path;
  }
  async up(path: string, state: State, initialize = false): Promise<void> {
    if (state.destroyed) {
      throw new Error(
        "environment was destroyed; use start for a new empty environment",
      );
    }
    if (!initialize && !state.started) {
      throw new Error(
        "initial start was not confirmed; inspect logs then destroy this environment",
      );
    }
    await this.compose(path, state, ["up", "--detach", "webui"]);
    const address = (await this.compose(path, state, ["port", "webui", "80"], {
      capture: true,
    })).trim();
    const match = /^127\.0\.0\.1:([0-9]+)$/.exec(address);
    if (!match || Number(match[1]) < 1 || Number(match[1]) > 65535) {
      throw new Error(`unexpected Web binding: ${JSON.stringify(address)}`);
    }
    state.origin = `http://localhost:${match[1]}`;
    await save(path, state);
    if (initialize) {
      await this.compose(path, state, [
        "run",
        "--rm",
        "--no-deps",
        "runtime",
        "identity",
        "init",
        "--runtime-id",
        state.project,
        "--fs-root",
        "/runtime-data",
      ]);
    }
    await this.compose(path, state, ["up", "--detach", "server", "runtime"]);
    state.started = true;
    await save(path, state);
    const quote = (text: string) => "'" + text.replaceAll("'", "'\\''") + "'";
    this.print(
      `URL: ${state.origin}\nState: ${path}\nstartedはCompose起動要求の成功のみ。HTTP readyの確認ではありません。\n環境ごとに新しい専用Browser profileが必須です。localhostの別portはcookieを隔離しません。\nchromium --user-data-dir ${
        quote(join(dirname(path), "browser-profile"))
      } --new-window ${
        quote(state.origin)
      }\nServerは空DBから開始。setup STATE --handle NAME の出力を非公開で扱い、\n${state.origin}/hosting/setup で初回passkey登録・ログインしてください。\nRuntime登録: connect STATE WORKSPACE_ID （fingerprintをBrowserと照合）`,
    );
  }
  async operate(
    args: { command: string; handle?: string; workspace?: string },
    path: string,
    state: State,
  ): Promise<void> {
    switch (args.command) {
      case "up":
        return await this.up(path, state);
      case "status":
        this.print(
          `Source: ${state.source}\nURL: ${state.origin ?? "not started"}`,
        );
        await this.compose(path, state, ["ps", "--all"]);
        break;
      case "logs":
        await this.compose(path, state, [
          "logs",
          "--no-color",
          "--tail",
          "200",
        ]);
        break;
      case "stop":
        await this.compose(path, state, ["stop", "--timeout", "10"]);
        break;
      case "destroy": {
        await this.compose(path, state, [
          "down",
          "--volumes",
          "--timeout",
          "10",
        ]);
        for (
          const prefix of [["ps", "--all", "--quiet"], [
            "volume",
            "ls",
            "--quiet",
          ], ["network", "ls", "--quiet"]]
        ) {
          if (
            (await this.docker(state.provider, [
              ...prefix,
              "--filter",
              `label=com.docker.compose.project=${state.project}`,
            ], { capture: true })).trim()
          ) {
            throw new Error("cleanup incomplete; owned resources remain");
          }
        }
        state.destroyed = true;
        await save(path, state);
        this.print(
          "Owned containers/volumes/networks removed; diagnostic state retained.",
        );
        break;
      }
      case "setup":
        this.print(
          "次の一時Bearerは初期設定専用です。共有ログやTicketへ転載しないでください。",
        );
        await this.compose(path, state, [
          "exec",
          "-T",
          "server",
          "/bin/yoi-server",
          "hosting-admin",
          "--legacy-sqlite",
          "--handle",
          args.handle!,
          "--create-user",
        ]);
        break;
      case "connect-status":
        await this.compose(path, state, [
          "exec",
          "-T",
          "runtime",
          "/bin/yoi-runtime",
          "connect",
          "status",
          "--server-url",
          "http://127.0.0.1:8787",
          "--workspace-id",
          args.workspace!,
          "--fs-root",
          "/runtime-data",
        ]);
        break;
      case "connect":
        await this.compose(path, state, [
          "exec",
          "-T",
          "runtime",
          "/bin/yoi-runtime",
          "connect",
          "request",
          "--server-url",
          "http://127.0.0.1:8787",
          "--workspace-id",
          args.workspace!,
          "--endpoint",
          "http://127.0.0.1:38800",
          "--fs-root",
          "/runtime-data",
        ]);
        await this.compose(path, state, ["restart", "runtime"]);
        this.print(
          "BrowserのRuntime設定で申請を照合・承認し、接続テストを実行してください。",
        );
        break;
      default:
        throw new Error("unknown operation");
    }
  }
  async main(argv: string[]): Promise<void> {
    const args = parseArgs(argv);
    if (args.command === "help") {
      this.print(args.topic === "build" ? BUILD_HELP : HELP);
      return;
    }
    if (args.command === "build") {
      return await this.build(args.output!, args.timeoutSeconds);
    }
    if (args.command === "start") {
      await this.start(args.images!);
      return;
    }
    const [path] = await this.load(args.state!);
    await environmentLock(path, async () => {
      const [, state] = await this.load(path);
      await this.operate(args, path, state);
    });
  }
}

export const BUILD_HELP = `build [--output PATH] [--timeout-seconds INT]
現commitのNix imageをbuild/loadしidentityを保存。
Nix buildのみの上限 (1..3600、既定1800)。cold buildは1800秒を超え得るため、
必要なら明示的に --timeout-seconds 3600 を指定。自動retryはしない。
Docker loadは各180秒、daemon照合は30秒、その他commandは120秒。`;
export const HELP = `実製品の使い捨てCompose環境: deno task disposable COMMAND
  build [--output PATH] [--timeout-seconds INT]
  start [--images PATH]          新しい空環境。失敗時もStateを保持
  setup STATE --handle NAME     初期管理者を明示作成（一時Bearerは非公開）
  connect STATE WORKSPACE_ID     通常fingerprint照合・申請
  connect-status STATE WORKSPACE_ID
  status|logs|stop|up|destroy STATE
起動: build → start --images IMAGE_JSON。Nix/Linux、Docker/Compose、既存Denoとtarが必要。
${BUILD_HELP}
現在の認可済みlocal Unix-socket Docker providerのみ使用。remote/TLSは拒否し、providerは切り替えない。
start前にendpointとdaemon IDを固定し、以後の全操作で照合する。bindingのない旧Stateは操作不可。
Python版のstate/manifestを同じcheckoutの所有directoryでそのまま読める。identityを置換しない。
startedはCompose起動要求の成功でありHTTP readyではない。自動retryはしない。
環境ごとに新しい専用Browser profileが必須。localhostの別portはcookieを隔離しない。
  chromium --user-data-dir ENV_DIR/browser-profile --new-window URL
ENV_DIRはStateのある環境directory、URLは起動時の表示値。通常profileを使わない。
stopは停止のみ、upは同じデータで再開、destroyはこの環境のcontainer/network/volumeのみ破棄。
診断state・私有ログ・Browser profileはdestroy後も保持する。
logsは認証情報を含み得るため、公開せず必要部分を秘匿して保存する。
環境専用bridgeを使う。hostのDB/config/credentials/workdirはmountしない。
外部接続の資格情報は渡さないが、egressを遮断するsandboxではない。
モデル呼出しやcommand実行のsandboxをhostに提供するものではない。`;
interface Arguments {
  command: string;
  topic?: string;
  output?: string;
  images?: string;
  timeoutSeconds?: number;
  state?: string;
  workspace?: string;
  handle?: string;
}
export function parseArgs(argv: string[]): Arguments {
  const commands = [
    "build",
    "start",
    "up",
    "status",
    "logs",
    "stop",
    "destroy",
    "connect",
    "connect-status",
    "setup",
  ];
  const [command, ...rest] = argv;
  if ((command === "--help" || command === "-h") && !rest.length) {
    return { command: "help" };
  }
  if (!commands.includes(command)) {
    throw new Error("usage: deno task disposable --help");
  }
  if (rest.length === 1 && ["--help", "-h"].includes(rest[0])) {
    return { command: "help", topic: command };
  }
  const args: Arguments = { command };
  const positional: string[] = [];
  const seen = new Set<string>();
  for (let i = 0; i < rest.length; i++) {
    const key = rest[i];
    if (!key.startsWith("-")) {
      positional.push(key);
      continue;
    }
    const allowed = command === "build"
      ? ["--output", "--timeout-seconds"]
      : command === "start"
      ? ["--images"]
      : command === "setup"
      ? ["--handle"]
      : [];
    if (!allowed.includes(key) || seen.has(key) || rest[i + 1] === undefined) {
      throw new Error("unknown, duplicate or missing option");
    }
    seen.add(key);
    const value = rest[++i];
    if (key === "--timeout-seconds") {
      if (
        !/^[0-9]+$/.test(value) || Number(value) < 1 || Number(value) > 3600
      ) throw new Error("timeout must be an integer in 1..3600 seconds");
      args.timeoutSeconds = Number(value);
    } else {
      if (!value || value.startsWith("-")) {
        throw new Error("missing option value");
      }
      if (key === "--output") args.output = value;
      if (key === "--images") args.images = value;
      if (key === "--handle") args.handle = value;
    }
  }
  if (command === "build" || command === "start") {
    if (positional.length) throw new Error("unexpected positional argument");
    if (command === "build") {
      args.output ??= "target/disposable-images.json";
      args.timeoutSeconds ??= 1800;
    } else args.images ??= "target/disposable-images.json";
  } else {
    const count = ["connect", "connect-status"].includes(command) ? 2 : 1;
    if (positional.length !== count || positional.some((s) => !s.trim())) {
      throw new Error("state/workspace argument missing or unexpected");
    }
    [args.state, args.workspace] = positional;
    if (command === "setup" && !args.handle) {
      throw new Error("setup requires --handle NAME");
    }
  }
  return args;
}
if (import.meta.main) {
  try {
    await new Disposable().main(Deno.args);
  } catch (error) {
    console.error(
      `disposable: ${error instanceof Error ? error.message : String(error)}`,
    );
    Deno.exitCode = 1;
  }
}
