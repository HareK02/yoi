/// <reference lib="dom" />
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import type {
  RepositorySshConnectionProbeResponse,
  RepositorySshHostTrustConfirmation,
} from "../../src/lib/generated/repository-api.ts";

// Built SvelteKit page in Chromium; every API response comes from this
// loopback fixture. No real authentication, ssh-keyscan, or persistence.
Deno.test("Repository SSH confirmation displays only its current matched receipt", async () => {
  const baseline = Deno.args.includes("--baseline");
  const root = new URL(
    baseline ? "../../.svelte-kit/t1079-baseline/" : "../../build/",
    import.meta.url,
  );
  const originHost = "127.0.0.1";
  const workspace = "workspace-fixture";
  const repo = "fixture-repo";
  const runtime = "fixture-runtime";
  const otherRuntime = "other-runtime";
  const hostname = "repo.example.test";
  const confirmText = "Confirm and trust selected host key";
  const success = "SSH host trust saved.";
  const marker = "UNRELATED_FIXTURE_TEXT";
  // Synthetic SSH wire blobs (32 bytes of 0x11 / 0x1d) and their independently computed OpenSSH SHA-256 fingerprints.
  const candidates = [
    {
      algorithm: "ssh-ed25519",
      host_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER",
      fingerprint: "SHA256:SQfC+vTbLURn9cTkVxIS8fGQ3FKNAJWeB0o139+gV4M",
    },
    {
      algorithm: "ssh-ed25519",
      host_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIB0dHR0dHR0dHR0dHR0dHR0dHR0dHR0dHR0dHR0dHR0d",
      fingerprint: "SHA256:sAyGeVaiH7hFVjuD/Q7GLzqfysMveM1tpVWRbZAUgAI",
    },
  ];
  const when = "2026-01-01T00:00:00Z";
  let permitted = true;
  let observedVerified = false;
  let probeOverride: Partial<RepositorySshConnectionProbeResponse> = {};
  let mode:
    | "match"
    | "reject"
    | "denied"
    | "bad403"
    | "unrelated"
    | "bare409"
    | "broken"
    | "oversized"
    | "cut"
    | "lost"
    | "hold"
    | "mismatch" = "match";
  let field: keyof RepositorySshHostTrustConfirmation = "workspace_id";
  let probes = 0;
  let puts = 0;
  let lastSelected = "";
  let hold = Promise.withResolvers<void>();
  let entered = Promise.withResolvers<void>();
  const type = { "content-type": "application/json" };
  const authority = "workspace-control-plane";
  const runtimeItem = (id: string) => ({
    management: {
      built_in: false,
      config_managed: true,
      removable: false,
      endpoint_configured: true,
      token_ref_configured: false,
      binding: { binding_id: `binding-${id}`, revoked_at: null },
    },
    runtime_id: id,
    label: id,
    kind: "remote_worker_runtime",
    status: "started",
    source: {
      kind: "remote_http",
      status: "active",
      identity_authority: "server_runtime_configuration",
      note: "Fixture",
    },
    host_ids: [],
    worker_creation_available: false,
    os: "linux",
    arch: "x86_64",
    diagnostics: [],
  });
  const server = Deno.serve({
    hostname: originHost,
    port: 0,
    onListen() {},
    onError: () => new Response(null, { status: 500 }),
  }, async (req) => {
    const path = new URL(req.url).pathname;
    if (path === "/fixture-blank") {
      return new Response("<!doctype html><title>Fixture</title>", {
        headers: { "content-type": "text/html" },
      });
    }
    const suffix = path.replace(`/api/w/${workspace}`, "");
    const repositoryKey = suffix.split("/")[2] ?? repo;
    const item = {
      repository_key: repositoryKey,
      kind: "git",
      provider: "git",
      source: { kind: "ssh", uri: `ssh://git@${hostname}/${repositoryKey}` },
      source_fingerprint: `sha256:${repositoryKey}`,
      observed_status: "ready",
      record_authority: authority,
    };
    if (path === "/api/auth/whoami") {
      return Response.json({
        authentication_reference: "fixture-authentication",
        actor: {
          user_id: "fixture-user",
          account_id: "fixture-owner",
          handle: "alice",
          display_name: "Alice",
          auth_method: "browser_session",
        },
        session: { kind: "authenticated", expires_at: "2099-01-01T00:00:00Z" },
      });
    }
    if (path === "/api/workspaces") {
      return Response.json([{
        workspace_id: workspace,
        owner_account_id: "fixture-owner",
        display_name: "Fixture",
        state: "active",
        created_at: when,
        updated_at: when,
      }]);
    }
    if (suffix === "/workspace") {
      const extension = {
        status: "available",
        note: "Fixture",
        diagnostics: [],
      };
      return Response.json({
        workspace_id: workspace,
        display_name: "Fixture",
        record_authority: authority,
        schema_version: 1,
        auth: { Passkey: { public_urls: [], cookie_name: "fixture" } },
        permissions: {
          manage_repositories: false,
          manage_secrets: permitted,
          manage_runtimes: false,
          delete_subjects: false,
          delete_workspace: false,
        },
        extension_points: {
          store: "fixture",
          event_stream: extension,
          host_worker_bridge: extension,
          companion_console: extension,
        },
      });
    }
    if (suffix === "/repositories") {
      return Response.json({
        workspace_id: workspace,
        items: [item],
        source: authority,
        diagnostics: [],
      });
    }
    if (suffix === "/runtimes") {
      return Response.json({
        workspace_id: workspace,
        limit: 2,
        items: [runtimeItem(runtime), runtimeItem(otherRuntime)],
        source: authority,
        diagnostics: [],
      });
    }
    if (/^\/repositories\/[^/]+$/.test(suffix)) {
      return Response.json({
        workspace_id: workspace,
        registration_id: `registration-${repositoryKey}`,
        item,
        source: authority,
      });
    }
    if (suffix.endsWith("/log")) {
      return Response.json({
        workspace_id: workspace,
        repository_key: repositoryKey,
        items: [],
        diagnostics: [],
        limit: 20,
      });
    }
    if (suffix.endsWith("/ssh-connection-test")) {
      const body = await req.json();
      const common = {
        workspace_id: workspace,
        repository_key: repositoryKey,
        runtime_id: body.runtime_id,
        host_trust_id: "fixture-host-trust",
        hostname,
        port: 22,
      };
      if (req.method === "POST") {
        probes++;
        return Response.json({
          ...common,
          trust_state: observedVerified ? "verified" : "untrusted",
          expected_host_key_fingerprint: observedVerified ? candidates[0].fingerprint : null,
          candidates,
          ...probeOverride,
        });
      }
      if (req.method !== "PUT") return new Response(null, { status: 405 });
      puts++;
      lastSelected = body.host_key;
      const candidate = candidates.find((entry) => entry.host_key === body.host_key)!;
      const receipt: RepositorySshHostTrustConfirmation = {
        ...common,
        operation_id: body.operation_id,
        host_key: candidate.host_key,
        fingerprint: candidate.fingerprint,
      };
      if (mode === "reject") {
        return Response.json({
          error: "Bad Request",
          message: marker,
          diagnostics: [{
            code: "repository_ssh_host_key_not_observed",
            message: marker,
            severity: "error",
          }],
        }, { status: 400 });
      }
      if (mode === "denied") {
        return Response.json({
          error: "Forbidden",
          message: marker,
          diagnostics: [
            { code: "repository_ssh_manage_secrets_denied", message: marker, severity: "error" },
          ],
        }, { status: 403 });
      }
      if (mode === "unrelated") {
        return Response.json({
          error: "Forbidden",
          message: marker,
          diagnostics: [
            { code: "ticket_post_projection_unavailable", message: marker, severity: "error" },
          ],
        }, { status: 403 });
      }
      if (mode === "bad403") return new Response(`{${marker}`, { status: 403, headers: type });
      if (mode === "bare409") {
        return Response.json({ error: "Conflict", message: marker, diagnostics: [] }, {
          status: 409,
        });
      }
      if (mode === "broken") {
        return new Response(`{${marker}`, { headers: type });
      }
      if (mode === "oversized") {
        return new Response(
          new ReadableStream({
            start(controller) {
              controller.enqueue(new Uint8Array(64 * 1024 + 1));
              controller.close();
            },
          }),
          { headers: type },
        );
      }
      if (mode === "cut") {
        return new Response(
          new ReadableStream({
            start(controller) {
              controller.enqueue(
                new TextEncoder().encode(`{"partial":"${marker}`),
              );
            },
            async pull(controller) {
              await new Promise((resolve) => setTimeout(resolve, 75));
              controller.error(new Error("simulated cut"));
            },
          }),
          { headers: type },
        );
      }
      if (mode === "hold") {
        entered.resolve();
        await hold.promise;
      }
      if (mode === "mismatch") {
        Object.assign(receipt, { [field]: field === "port" ? 2222 : marker });
      }
      return Response.json(
        baseline
          ? {
            workspace_id: receipt.workspace_id,
            host_trust_id: receipt.host_trust_id,
            hostname: receipt.hostname,
            port: receipt.port,
            host_key: receipt.host_key,
            fingerprint: receipt.fingerprint,
            key_algorithm: "ssh-ed25519",
            created_at: when,
            updated_at: when,
            referenced_repositories: [],
          }
          : receipt,
      );
    }
    if (path.startsWith("/api/")) return new Response(null, { status: 404 });
    const mime: Record<string, string> = {
      js: "text/javascript",
      css: "text/css",
      svg: "image/svg+xml",
      woff2: "font/woff2",
      html: "text/html",
    };
    const asset = /^\/(?:_app|licenses)\/[\w./-]+$/.test(path) && !path.includes("..")
      ? path.slice(1)
      : "index.html";
    try {
      const file = await Deno.readFile(new URL(asset, root));
      return new Response(file, {
        headers: {
          "content-type": mime[asset.split(".").at(-1)!] ??
            "application/octet-stream",
        },
      });
    } catch {
      return new Response(null, { status: 404 });
    }
  });
  const kill = async () => {
    hold.resolve();
    await server.shutdown();
  };
  try {
    const origin = `http://${originHost}:${server.addr.port}`;
    const route = (key = repo) => `${origin}/w/${workspace}/repositories/${key}`;
    const browser = await chromium.launch({
      executablePath: Deno.env.get("T1079_CHROMIUM"),
      timeout: 8_000,
    });
    try {
      const context = await browser.newContext({
        viewport: { width: 1440, height: 900 },
      });
      await context.route("**/*", async (route) => {
        const request = route.request();
        if (!request.url().startsWith(origin + "/")) return route.abort();
        if (
          mode === "lost" && request.method() === "PUT" &&
          request.url().endsWith("/ssh-connection-test")
        ) {
          // Deliver the single request to the fixture, then drop its reply before browser headers.
          const undisclosed = await route.fetch({
            maxRetries: 0,
            maxRedirects: 0,
          });
          await undisclosed.dispose();
          return route.abort("connectionreset");
        }
        return route.continue();
      });
      const page = await context.newPage();
      page.setDefaultTimeout(4_000);
      const section = page.locator("section").filter({
        has: page.getByRole("heading", { name: "SSH connection test" }),
      });
      const check = section.getByRole("button", {
        name: "Check SSH connection",
      });
      const confirm = section.getByRole("button", { name: confirmText });
      const shown = (text: string) => section.getByText(text, { exact: false }).waitFor();
      const openProbe = async () => {
        await page.goto(route(), { waitUntil: "domcontentloaded" });
        await check.click();
        await confirm.waitFor();
        await section.getByRole("radio").nth(1).check();
      };
      const artifact = Deno.args.find((arg) => arg.startsWith("--artifacts="))
        ?.slice(12);
      const capture = async (name: string) => {
        if (artifact) {
          await section.screenshot({
            path: `${artifact}/${name}.png`,
            animations: "disabled",
          });
        }
      };
      if (baseline) {
        mode = "match";
        await openProbe();
        await confirm.click();
        await shown(success);
        await capture("before-match");
        return;
      }
      await openProbe();
      await confirm.click();
      await shown(success);
      await capture("after-match");
      assertEquals(lastSelected, candidates[1].host_key);
      assertEquals([probes, puts], [1, 1]);
      for (
        const [kind, expected, mismatch] of [
          ["mismatch", "did not match", "workspace_id"],
          ["mismatch", "did not match", "repository_key"],
          ["mismatch", "did not match", "runtime_id"],
          ["mismatch", "did not match", "hostname"],
          ["mismatch", "did not match", "host_trust_id"],
          ["mismatch", "did not match", "port"],
          ["mismatch", "did not match", "host_key"],
          ["mismatch", "did not match", "fingerprint"],
          ["mismatch", "did not match", "operation_id"],
          ["broken", "Response is invalid", "workspace_id"],
          ["oversized", "exceeds its byte limit", "workspace_id"],
          ["cut", "could not be read completely", "workspace_id"],
          ["lost", "No response was received", "workspace_id"],
          ["bad403", "save outcome is unknown", "workspace_id"],
          [
            "unrelated",
            "HTTP 403: the reason for this SSH operation could not be confirmed",
            "workspace_id",
          ],
          ["bare409", "save outcome is unknown", "workspace_id"],
          ["denied", "Current Workspace permission", "workspace_id"],
          ["reject", "confirmation was rejected", "workspace_id"],
        ] as const
      ) {
        field = mismatch;
        mode = kind;
        const before = [probes, puts];
        await openProbe();
        await confirm.click();
        await shown(expected);
        assertEquals(
          await section.getByText(success, { exact: false }).count(),
          0,
        );
        assertEquals(
          await section.getByText(marker, { exact: false }).count(),
          0,
        );
        assertEquals(await confirm.count(), 0);
        if (kind === "unrelated") {
          await shown("save outcome is unknown");
          await capture("after-unrelated-diagnostic");
          assertEquals(
            await section.getByText("The edit transaction succeeded", { exact: false }).count(),
            0,
          );
          assertEquals(await section.getByText("Ticket detail", { exact: false }).count(), 0);
        }
        if (kind === "denied") {
          await shown("confirmation was rejected");
          assertEquals(
            await section.getByText("If you have permission", { exact: false }).count(),
            0,
          );
        }
        assertEquals([probes, puts], [
          before[0] + 1,
          before[1] + 1,
        ]);
      }
      await page.setViewportSize({ width: 390, height: 850 });
      await capture("after-refusal-mobile");
      mode = "mismatch";
      await openProbe();
      await confirm.click();
      await shown("Do not resend to verify");
      await capture("after-unknown-mobile");
      const beforeInspection = puts;
      observedVerified = true;
      for (const endpoint of [{ hostname: "other.example.test" }, { port: 2222 }]) {
        probeOverride = endpoint;
        await check.click();
        await shown("Response did not match the connection test.");
        assertEquals(await section.getByRole("radio").count(), 0);
        assertEquals(await confirm.count(), 0);
        assertEquals(await section.getByText("other.example.test", { exact: false }).count(), 0);
        assertEquals(
          await section.getByText("does not confirm a previous save request", { exact: false })
            .count(),
          0,
        );
      }
      probeOverride = {
        hostname: "REPO.example.test.",
        expected_host_key_fingerprint: candidates[1].fingerprint,
      };
      await check.click();
      await shown("does not confirm a previous save request");
      assertEquals(await section.getByRole("radio").nth(0).isChecked(), false);
      assertEquals(await section.getByRole("radio").nth(1).isChecked(), true);
      assertEquals(await confirm.count(), 0);
      await capture("after-verified-second-key");
      assertEquals(puts, beforeInspection);
      observedVerified = false;
      const duplicateFingerprint = [
        { ...candidates[0], fingerprint: candidates[1].fingerprint },
        candidates[1],
      ];
      const wrongFingerprint = { ...candidates[0], fingerprint: candidates[1].fingerprint };
      const invalidObservations = [
        { candidates: [] },
        { candidates: [wrongFingerprint] },
        {
          candidates: [wrongFingerprint],
          trust_state: "verified",
          expected_host_key_fingerprint: candidates[1].fingerprint,
        },
        { candidates: duplicateFingerprint },
        {
          candidates: duplicateFingerprint,
          trust_state: "verified",
          expected_host_key_fingerprint: candidates[1].fingerprint,
        },
        { host_trust_id: "" },
        {
          host_trust_id: " ",
          trust_state: "verified",
          expected_host_key_fingerprint: candidates[1].fingerprint,
        },
        { trust_state: "changed", expected_host_key_fingerprint: candidates[1].fingerprint },
        {
          trust_state: "verified",
          expected_host_key_fingerprint: "",
          candidates: [{ algorithm: "", host_key: "", fingerprint: "" }],
        },
        {
          trust_state: "verified",
          expected_host_key_fingerprint: " ",
          candidates: [{ ...candidates[0], fingerprint: " " }],
        },
        { candidates: [{ ...candidates[0], algorithm: " " }] },
        { candidates: [{ ...candidates[0], host_key: " " }] },
        { candidates: [candidates[0], { ...candidates[1], host_key: candidates[0].host_key }] },
      ] satisfies Partial<RepositorySshConnectionProbeResponse>[];
      const beforeInvalid = [probes, puts];
      for (const invalid of invalidObservations) {
        probeOverride = invalid;
        await check.click();
        await shown("SSH connection test not confirmed. Response does not identify");
        if (invalid.candidates?.[0] === wrongFingerprint) {
          await shown("SSH host keys with matching fingerprints");
          await capture(`after-wrong-fingerprint-${invalid.trust_state ?? "untrusted"}`);
        } else if (invalid === invalidObservations[0]) {
          await capture("after-invalid-candidates");
        }
        assertEquals(await section.getByRole("radio").count(), 0);
        assertEquals(await confirm.count(), 0);
        assertEquals(
          await section.getByText("does not confirm a previous save request", { exact: false })
            .count(),
          0,
        );
      }
      assertEquals([probes, puts], [
        beforeInvalid[0] + invalidObservations.length,
        beforeInvalid[1],
      ]);
      probeOverride = {};
      for (const change of ["runtime", "navigation", "permission"]) {
        hold = Promise.withResolvers();
        entered = Promise.withResolvers();
        mode = "hold";
        await openProbe();
        const response = page.waitForResponse((value) =>
          value.request().method() === "PUT" &&
          value.url().endsWith("/ssh-connection-test")
        );
        await confirm.click();
        await Promise.race([
          entered.promise,
          response.then(() => {
            throw Error("hold failed");
          }),
        ]);
        if (change === "runtime") {
          // Away and back: equality of the current selection alone is insufficient.
          await section.getByRole("combobox").selectOption(otherRuntime);
          await section.getByRole("combobox").selectOption(runtime);
        } else if (change === "navigation") {
          // Use a SvelteKit-internal link already present in the repository page.
          await page.getByRole("link", {
            name: "Manage SSH credentials and pinned host keys",
          }).click();
          await page.waitForURL("**/settings/repository-access");
        } else {
          // A different tab advances the existing sign-in stamp before this response.
          const peer = await page.context().newPage();
          await peer.goto(origin + "/fixture-blank", {
            waitUntil: "domcontentloaded",
          });
          await peer.evaluate(() =>
            localStorage.setItem(
              "yoi.browser-auth-generation",
              "fixture-next-generation",
            )
          );
          await peer.close();
          await shown("Current Workspace permission");
        }
        hold.resolve();
        await (await response).finished();
        await page.evaluate(() =>
          new Promise<void>((resolve) =>
            requestAnimationFrame(() => requestAnimationFrame(() => resolve()))
          )
        );
        assert(!(await page.getByText(success, { exact: false }).count()));
      }
      permitted = false;
      await page.goto(route(), { waitUntil: "domcontentloaded" });
      await shown("Current Workspace permission");
      assertEquals(await check.count(), 0);
    } finally {
      await browser.close();
    }
  } finally {
    await kill();
  }
});
