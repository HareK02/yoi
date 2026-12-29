// Test the Deno entry point without building or starting a backend.
import assert from "node:assert/strict";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const repo = fileURLToPath(new URL("../", import.meta.url));
const decoder = new TextDecoder();

Deno.test("dev:backend requires exactly one explicit shared catalog before running Cargo", async () => {
  const parent = join(repo, "target");
  await Deno.mkdir(parent, { recursive: true });
  const root = await Deno.makeTempDir({ dir: parent, prefix: "dev catalog " });
  try {
    const pg = join(root, "isolated catalog.toml");
    const otherPg = join(root, "other isolated catalog.toml");
    for (const path of [pg, otherPg]) {
      await Deno.writeTextFile(path, "# argv fixture only\n");
    }
    await Deno.writeTextFile(
      join(root, "cargo"),
      "#!/bin/sh\nprintf '%s\\n' \"$@\"\n",
      { mode: 0o700 },
    );
    for (const dependency of ["cc", "pkg-config"]) {
      await Deno.writeTextFile(join(root, dependency), "#!/bin/sh\nexit 1\n", {
        mode: 0o700,
      });
    }

    const run = (selection: Record<string, string>, args: string[] = []) =>
      new Deno.Command(Deno.execPath(), {
        args: ["task", "dev:backend", ...args],
        cwd: join(repo, "web/workspace"),
        clearEnv: true,
        env: {
          PATH: `${root}:${Deno.env.get("PATH") ?? ""}`,
          HOME: root,
          DENO_DIR: join(root, "cache"),
          YOI_DEV_RUNTIME_DIR: join(root, "runtime"),
          YOI_DEV_BACKEND_LISTEN: "127.0.0.1:18787",
          ...selection,
        },
        stdout: "piped",
        stderr: "piped",
      }).output();

    for (
      const selection of [
        {},
        { YOI_DEV_POSTGRES_CATALOG: pg, YOI_DEV_LEGACY_SQLITE: "1" },
        { YOI_DEV_POSTGRES_CATALOG: "relative.toml" },
      ] as Record<string, string>[]
    ) {
      const result = await run(selection);
      assert.equal(result.code, 2, decoder.decode(result.stderr));
      assert.equal(decoder.decode(result.stdout), "");
      assert.match(
        decoder.decode(result.stderr),
        /Select an existing YOI_DEV_POSTGRES_CATALOG/,
      );
    }

    const rejectedArgs: [Record<string, string>, string[]][] = [
      [{ YOI_DEV_LEGACY_SQLITE: "1" }, ["--postgres-catalog", pg]],
      [{ YOI_DEV_POSTGRES_CATALOG: pg }, ["--postgres-catalog", otherPg]],
      [{ YOI_DEV_POSTGRES_CATALOG: pg }, ["--legacy-sqlite"]],
      [{ YOI_DEV_LEGACY_SQLITE: "1" }, ["--help"]],
    ];
    for (const [selection, args] of rejectedArgs) {
      const result = await run(selection, args);
      assert.equal(
        decoder.decode(result.stdout),
        "",
        `${args[0]} invoked Cargo`,
      );
      assert.equal(result.code, 2, decoder.decode(result.stderr));
      assert.match(decoder.decode(result.stderr), /accepts no extra arguments/);
      assert.match(decoder.decode(result.stderr), /Usage:/);
    }

    const prefix = [
      "run",
      "-p",
      "yoi-workspace-server",
      "--bin",
      "yoi-server",
      "--",
      "serve",
    ];
    const suffix = ["--listen", "127.0.0.1:18787"];
    for (
      const [environment, catalog] of [
        [{ YOI_DEV_POSTGRES_CATALOG: pg }, ["--postgres-catalog", pg]],
        [{ YOI_DEV_LEGACY_SQLITE: "1" }, ["--legacy-sqlite"]],
      ] as const
    ) {
      const result = await run(environment);
      assert.equal(result.code, 0, decoder.decode(result.stderr));
      assert.deepEqual(decoder.decode(result.stdout).trimEnd().split("\n"), [
        ...prefix,
        ...catalog,
        ...suffix,
      ]);
    }
    await assert.rejects(
      Deno.stat(join(root, "runtime")),
      Deno.errors.NotFound,
    );
  } finally {
    await Deno.remove(root, { recursive: true });
  }
});
