/// <reference lib="dom" />
import { detail, runtime } from "./runtime-detail-fixture.ts";
import { controlProblem } from "../../src/lib/workspace/failure/runtime-control.test-fixtures.ts";
import { assert, assertEquals } from "jsr:@std/assert@1.0.19";
import { chromium } from "npm:playwright@1.59.1";
import {
  startOwnedProcesses,
  stopOwnedProcesses,
} from "../../../../tools/web-ux/src/processes.ts";
import { sha256File } from "../../../../tools/web-ux/src/artifacts.ts";

// 本番buildと合成HTTPを接続する。Backendの認証・所有証明・永続化の検証ではない。
// --before は変更前buildの目視証拠だけを採取し、新機能の成功とは扱わない。
Deno.test("Runtime trust distinguishes conflict and fresh reads", async () => {
  const before = Deno.args.includes("--before");
  const lateVisitOnly = Deno.args.includes("--late-visit-only");
  const focused = Deno.args.includes("--confirmed-revoke-only");
  const revocationOnly = Deno.args.includes("--revocation-only");
  // Use --before --review-11-only with the reviewed build, and --review-11-only
  // with the candidate. Both capture mutation-settled before any manual check.
  const review11Only = Deno.args.includes("--review-11-only");
  const review11Cases = [
    ["replace-stale-a", "replace", "stale_binding", "sender"],
    ["replace-stale-b", "replace", "stale_binding", "successor"],
    ["revoke-stale-a", "revoke", "stale_binding", "sender"],
    ["revoke-stale-b", "revoke", "stale_binding", "successor"],
    ["replace-fingerprint-b", "replace", "fingerprint_in_use", "successor"],
    ["revoke-stale-member", "revoke", "stale_binding", "member"],
    ["replace-stale-session", "replace", "stale_binding", "session"],
    ["replace-problem-a", "replace", "problem", "sender"],
    ["replace-problem-b", "replace", "problem", "successor"],
    ["replace-problem-session", "replace", "problem", "session"],
    ["reactivate-problem-b", "reactivate", "problem", "successor"],
  ] as const;
  const key = "yoi-ed25519-pub:v1:" + "A".repeat(43);
  const fingerprint =
    "sha256:66687aadf862bd776c8fc18b8e9f8e20089714856ee233b3902a591d0d5f2925";
  const connectionCause = "The Runtime connection could not be established.";
  function revokedDetail() {
    const json = detail();
    const revoked_at = "2026-09-01T14:00:00Z";
    const binding_id = "revoked-binding";
    Object.assign(json.runtime.management.binding, { binding_id, revoked_at });
    Object.assign(json.trust_key, {
      status: "revoked",
      binding_id,
      revoked_at,
    });
    return json;
  }
  const root = new URL("../../../../", import.meta.url).pathname;
  const captureSuite = review11Only
    ? "runtime-trust/review-11"
    : "runtime-trust";
  const output = `${root}target/web-ux/${captureSuite}/${
    before ? "before" : "after"
  }`;
  await Deno.mkdir(output, { recursive: true });
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const origin = `http://127.0.0.1:${port}`;
  const processes = await startOwnedProcesses(
    [{
      id: "runtime-trust-fixture",
      command: Deno.execPath(),
      cwd: root,
      args: [
        "run",
        "-A",
        "tools/web-ux/browser-tests/workspace_home_fixture_server.ts",
        String(port),
        `${root}web/workspace/build`,
      ],
      readyUrl: `${origin}/health`,
    }],
    `${output}/scenario.json`,
    output,
    [],
  );
  const captures: unknown[] = [];
  let browser: Awaited<ReturnType<typeof chromium.launch>> | undefined;
  try {
    browser = await chromium.launch({ executablePath: Deno.env.get("CHROME") });
    for (
      const [scenario, width, theme] of [
        ["replace", 1440, "light"],
        ["revoke", 390, "dark"],
        ["visit-revoke-saved", 1440, "light"],
        ["visit-key-unknown", 390, "dark"],
        ["visit-revoke-denied", 768, "light"],
        ["visit-move-before-denied", 390, "light"],
        ["visit-revoke-conflict", 768, "dark"],
        ["visit-conflict-read-denied", 768, "light"],
        ["visit-conflict-read-unavailable", 390, "dark"],
        ["visit-conflict-role-workspace", 768, "light"],
        ["visit-conflict-role-whoami", 390, "dark"],
        ["visit-conflict-role-other", 768, "dark"],
        ["visit-conflict-role-before-retry", 390, "light"],
        ["visit-conflict-role-identity-changed", 768, "light"],
        ["visit-conflict-role-identity-unavailable", 390, "dark"],
        ["visit-conflict-role-parent-match", 768, "light"],
        ["visit-conflict-role-parent-mismatch", 390, "dark"],
        ["visit-conflict-role-parent-auth-denied", 768, "dark"],
        ["visit-conflict-role-parent-identity-lost", 390, "light"],
        ["visit-conflict-role-parent-identity-lost-first", 768, "light"],
        ["confirmed-revoke", 1440, "light"],
        ["confirmed-revoke-mobile", 390, "dark"],
        ["revoke-session-lost", 768, "dark"],
        ["revoke-read-failed", 390, "light"],
        ["revoke-read-parent-fault", 768, "light"],
        ["revoke-read-retired", 768, "dark"],
        ["revoke-read-successor", 1440, "light"],
        ["revoke-response-lost", 390, "dark"],
        ["revoke-response-lost-overlap", 768, "light"],
        ["revoke-problem", 768, "light"],
        ["replace-receipt", 1440, "light"],
        ["reactivate-receipt", 390, "dark"],
        ["replace-unknown", 768, "light"],
        ["replace-access-denied", 1440, "light"],
        ["revoke-access-denied", 390, "dark"],
        ["success", 768, "light"],
        ["failure", 390, "light"],
        ["member", 768, "dark"],
        ["denied", 1440, "dark"],
        ["wrong", 390, "dark"],
        ["auth-change", 390, "dark"],
        ["late-replace", 768, "light"],
        ["late-revoke", 390, "dark"],
        ["settings", 1440, "light"],
        ["edit-change", 390, "dark"],
        ["reference-change", 768, "light"],
        ["after-change", 1440, "light"],
        ["before-replace", 768, "dark"],
        ["before-revoke", 390, "light"],
        ["binding-mismatch", 390, "dark"],
        ["whoami-change", 768, "dark"],
        ["whoami-denied", 768, "light"],
        ["navigate", 768, "light"],
        ["settings-binding", 768, "dark"],
        ["settings-late", 390, "light"],
        ["query-reference", 1440, "light"],
        ["earlier-first", 768, "light"],
        ["earlier-last", 390, "dark"],
        ["earlier-settings", 390, "light"],
        ["earlier-replace", 1440, "dark"],
        ["earlier-revoke", 768, "light"],
        ["parent-registration", 1440, "light"],
        ["parent-member", 390, "dark"],
        ["parent-fingerprint", 768, "light"],
        ["during-member", 768, "dark"],
        ["during-registration", 768, "light"],
        ["during-denied", 390, "light"],
        ["during-reference", 1440, "light"],
        ...review11Cases.map(([name]) => [name, 768, "light"] as const),
      ] as const
    ) {
      const visitRace = scenario.startsWith("visit-");
      if ((lateVisitOnly && !visitRace) || (before && visitRace)) continue;
      const pendingConflict = scenario === "visit-revoke-conflict";
      const conflictReadRace = scenario.startsWith("visit-conflict-read-");
      const conflictReadDenied = scenario === "visit-conflict-read-denied";
      const roleReadRace = scenario.startsWith("visit-conflict-role-");
      const readOnlyParent = scenario.startsWith("visit-conflict-role-parent-");
      const holdRoleIdentity = scenario === "visit-conflict-role-whoami" || readOnlyParent;
      const identityFailsFirst = scenario === "visit-conflict-role-parent-identity-lost-first";
      const parentReadRoleFailed = readOnlyParent && scenario.includes("identity-lost");
      const parentReadRoleMatches = scenario === "visit-conflict-role-parent-match";
      const applyRoleBeforeRetry = scenario === "visit-conflict-role-before-retry";
      const movedBeforeRole = scenario === "visit-conflict-role-other";
      const roleIdentityChanged = scenario === "visit-conflict-role-identity-changed";
      const roleIdentityUnavailable = scenario === "visit-conflict-role-identity-unavailable";
      const moveBeforeDenial = scenario === "visit-move-before-denied";
      const savedAfterFault = scenario === "visit-revoke-saved";
      const lateKey = scenario === "visit-key-unknown";
      const review11 = review11Cases.find(([name]) => name === scenario);
      if (
        (review11Only && !review11) || (before && review11 && !review11Only)
      ) {
        continue;
      }
      const currentAtResponse = review11?.[3];
      const observedLabel = currentAtResponse === "sender"
        ? "Re-read sender"
        : currentAtResponse === "session"
        ? "New authentication successor"
        : "Earlier successor";
      const revokedWithoutDetail = scenario.startsWith("confirmed-revoke") ||
        scenario === "revoke-session-lost";
      const losingSession = scenario === "revoke-session-lost";
      const revokeRead = scenario.startsWith("revoke-read-");
      const revokeParentFault = scenario === "revoke-read-parent-fault";
      let parentRecovered = false;
      const lostResponse = scenario.startsWith("revoke-response-lost");
      const lostOverlap = scenario === "revoke-response-lost-overlap";
      const revokeProblem = scenario === "revoke-problem";
      const overlapKey = scenario === "replace-receipt";
      const reactivate = scenario === "reactivate-receipt";
      const unknownKey = scenario === "replace-unknown";
      const keyReceipt = overlapKey || reactivate || unknownKey;
      const denyRevoke = scenario === "revoke-access-denied";
      const denial = denyRevoke || scenario === "replace-access-denied";
      if (focused && !revokedWithoutDetail) continue;
      if (
        revocationOnly &&
        !(revokedWithoutDetail || revokeRead || lostResponse || revokeProblem ||
          scenario === "revoke" || scenario === "earlier-revoke")
      ) continue;
      if (
        before &&
        (revokeRead || lostResponse || revokeProblem || keyReceipt || denial)
      ) continue;
      const late = scenario === "late-replace" || scenario === "late-revoke";
      const parentWait = scenario.startsWith("parent-");
      const during = scenario.startsWith("during-");
      const overlap = scenario.startsWith("earlier-");
      const earlierSuccess = overlap && scenario !== "earlier-first" &&
        scenario !== "earlier-last";
      const query = scenario === "query-reference";
      const saveRefresh = scenario === "settings-binding" ||
        scenario === "settings-late";
      if (
        before &&
        (parentWait || during || overlap || query || saveRefresh ||
          scenario.startsWith("before-") ||
          scenario === "after-change" ||
          scenario === "binding-mismatch")
      ) continue;
      const settings = saveRefresh || query || scenario === "settings" ||
        scenario === "edit-change";
      const context = await browser.newContext({
        viewport: { width, height: 900 },
        colorScheme: theme,
      });
      const page = await context.newPage();
      context.setDefaultTimeout(5000);
      let changed = false;
      let checked = false;
      async function switchAccount() {
        changed = true;
        const peer = await context.newPage();
        await peer.goto(origin + "/health");
        await page.evaluate(() =>
          window.addEventListener("storage", () => {
            document.body.dataset.changed = "yes";
          }, { once: true })
        );
        await peer.evaluate(() =>
          localStorage.setItem(
            "yoi.browser-auth-generation",
            JSON.stringify({ id: "b", reason: "authentication" }),
          )
        );
        await page.waitForSelector("body[data-changed=yes]");
      }
      const errors: string[] = [];
      page.on("pageerror", (e) => errors.push(e.message));
      page.on("console", (m) => {
        if (m.type() === "error") errors.push(m.text());
      });
      page.on(
        "requestfailed",
        (r) =>
          errors.push(
            new URL(r.url()).pathname + ":" +
              (r.failure()?.errorText ?? "failed"),
          ),
      );
      const hold = Promise.withResolvers<void>();
      const earlier = Promise.withResolvers<void>();
      const conflictRecheckStarted = Promise.withResolvers<void>();
      const roleResponseServed = Promise.withResolvers<void>();
      const retryWorkspaceStarted = Promise.withResolvers<void>();
      const releaseRetryWorkspace = Promise.withResolvers<void>();
      let readRole = false;
      let readRoleIdentity = false;
      let releasingRole = false;
      const writes: string[] = [];
      const replace = scenario === "parent-fingerprint" ||
        scenario === "earlier-replace" ||
        scenario === "replace" || scenario === "success" ||
        scenario === "wrong" || scenario === "late-replace" ||
        scenario === "before-replace";
      const keySuccess = scenario === "replace" ||
        scenario === "earlier-replace";
      const normal = earlierSuccess || saveRefresh || scenario === "replace" ||
        scenario === "revoke" ||
        scenario === "settings";
      const gets: string[] = [];
      let reads = 0;
      let revealReads = 0;
      let verifying = false;
      await page.route("**/*", async (route) => {
        const req = route.request(), url = new URL(req.url());
        if (url.origin !== origin) return route.abort();
        if (!url.pathname.startsWith("/api/")) return route.continue();
        if (req.method() !== "GET") {
          writes.push(`${req.method()} ${url.pathname}`);
          if (
            denial || overlapKey || late || overlap || parentWait ||
            losingSession || lostOverlap || review11 || visitRace
          ) {
            if (!conflictReadRace && !roleReadRace) await hold.promise;
          }
          if (visitRace) {
            if (lateKey) return route.abort("failed");
            return route.fulfill(scenario === "visit-revoke-denied" || moveBeforeDenial ? {
              status: 403, body: "PRIVATE denial",
            } : pendingConflict || conflictReadRace || roleReadRace ? {
              status: 409, json: { error: "stale_binding", message: "PRIVATE conflict", diagnostics: [] },
            } : {
              status: 500, json: { error: "runtime_revocation_confirmed_observation_unavailable", message: "Fixture revocation saved" },
            });
          }
          if (denial) {
            return route.fulfill({
              status: denyRevoke ? 401 : 403,
              contentType: "application/json",
              body: denyRevoke ? "PRIVATE malformed denial" : JSON.stringify({
                error: "Forbidden",
                message: "PRIVATE access details",
              }),
            });
          }
          if (lostResponse) return route.abort("failed");
          if (revokeProblem || review11?.[2] === "problem") {
            const problem = controlProblem(
              "connection_failed",
              connectionCause,
              502,
            );
            return route.fulfill({
              status: 502,
              contentType: "application/problem+json",
              json: {
                ...problem,
                yoi_failure: { ...problem.yoi_failure, category: "dependency" },
              },
            });
          }
          if (keyReceipt || scenario === "replace") {
            if (unknownKey) {
              return route.fulfill({ status: 500, body: "PRIVATE" });
            }
            const next = runtime();
            next.management.binding.binding_id = "receipt-binding";
            return route.fulfill({ json: next });
          }
          if (revokedWithoutDetail) {
            return route.fulfill({
              status: 500,
              json: {
                error: "runtime_revocation_confirmed_observation_unavailable",
                message:
                  "Revocation is confirmed, but Runtime details could not be confirmed.",
              },
            });
          }
          if (
            scenario === "revoke" || scenario === "earlier-revoke" || revokeRead
          ) {
            return route.fulfill({ json: revokedDetail() });
          }
          if (earlierSuccess) {
            const next = detail();
            next.runtime.management.binding.binding_id = "successor";
            next.trust_key.binding_id = "successor";
            if (scenario === "earlier-settings") {
              next.endpoint = "https://next.example.test";
            }
            return route.fulfill({ json: replace ? next.runtime : next });
          }
          if (normal) {
            return route.fulfill({ json: detail() });
          }
          return route.fulfill({
            status: 409,
            json: {
              error: review11?.[2] ??
                (replace ? "fingerprint_in_use" : "stale_binding"),
              message: "Conflict PRIVATE",
            },
          });
        }
        if (denial && url.pathname.endsWith("/arcadia/trust-key")) {
          revealReads += 1;
          return route.fulfill({ json: { public_key: key } });
        }
        if (writes.length) gets.push(url.pathname);
        if (scenario === "whoami-denied" && writes.length &&
          url.pathname.endsWith("/whoami")) {
          return route.fulfill({ status: 403, body: "PRIVATE session" });
        }
        if (
          parentWait && gets.length === 1 && url.pathname.endsWith("/whoami")
        ) {
          await earlier.promise;
          return route.continue();
        }
        if (
          (changed || (verifying && scenario === "during-reference")) &&
          url.pathname.endsWith("/whoami")
        ) {
          checked = true;
          const json = await (await route.fetch()).json();
          if (
            !review11 && !query && !during && scenario !== "reference-change"
          ) {
            Object.assign(json.actor, { user_id: "b", account_id: "b" });
          }
          json.authentication_reference = "second-session";
          return route.fulfill({ json });
        }
        if ((roleIdentityChanged || roleIdentityUnavailable) && releasingRole && !readRoleIdentity &&
          url.pathname.endsWith("/whoami")) {
          readRoleIdentity = true;
          if (roleIdentityUnavailable) return route.abort("failed");
          const json = await (await route.fetch()).json();
          json.authentication_reference = "different-authentication";
          return route.fulfill({ json });
        }
        if (roleReadRace && holdRoleIdentity && readRole && !readRoleIdentity &&
          url.pathname.endsWith("/whoami")) {
          readRoleIdentity = true;
          conflictRecheckStarted.resolve();
          await hold.promise;
          if (parentReadRoleFailed) return route.abort("failed");
          if (scenario === "visit-conflict-role-parent-auth-denied") {
            return route.fulfill({ status: 401, body: "PRIVATE identity" });
          }
          if (scenario === "visit-conflict-role-parent-mismatch") {
            const json = await (await route.fetch()).json();
            json.authentication_reference = "different-authentication";
            return route.fulfill({ json });
          }
          return route.continue();
        }
        if (url.pathname.endsWith("/workspace") && writes.length) {
          if (roleReadRace && !readRole) {
            readRole = true;
            const json = await (await route.fetch()).json();
            json.permissions.manage_runtimes = false;
            if (!holdRoleIdentity) {
              conflictRecheckStarted.resolve();
              await hold.promise;
            }
            await route.fulfill({ json });
            roleResponseServed.resolve();
            return;
          }
          if (visitRace && !parentRecovered) {
            if (pendingConflict) await earlier.promise;
            else return route.fulfill({ status: 503, body: "fixture parent unavailable" });
          }
          if (readOnlyParent && parentRecovered) {
            retryWorkspaceStarted.resolve();
            if (identityFailsFirst) await releaseRetryWorkspace.promise;
            const json = await (await route.fetch()).json();
            json.permissions.manage_runtimes = false;
            return route.fulfill({ json });
          }
          if (revokeParentFault && !parentRecovered) return route.fulfill({ status: 503, body: "fixture parent unavailable" });
          if (
            scenario === "denied" || (verifying && scenario === "during-denied")
          ) {
            await hold.promise;
            return route.fulfill({ status: 403, body: "PRIVATE" });
          }
          if (
            (verifying && scenario === "during-member") ||
            (scenario === "parent-member" && !verifying) ||
            scenario === "member" || scenario === "earlier-last" ||
            currentAtResponse === "member" || (changed && !review11)
          ) {
            const json = await (await route.fetch()).json();
            json.permissions.manage_runtimes = false;
            return route.fulfill({ json });
          }
        }
        if (url.pathname.endsWith("/runtimes/other")) {
          const json = detail();
          json.runtime.runtime_id = "other";
          json.runtime.label = "Other";
          return route.fulfill({ json });
        }
        if (!url.pathname.endsWith("/runtimes/arcadia")) {
          return route.continue();
        }
        const read = ++reads;
        if (review11) {
          const [, action, kind, current] = review11;
          const json = action === "reactivate" ? revokedDetail() : detail();
          if (read === 1) return route.fulfill({ json });
          if (read === 2) json.runtime.label = observedLabel;
          if (
            read === 2 ? current !== "sender" : kind === "problem" && read >= 4
          ) {
            const next = detail();
            next.runtime.label = read === 2
              ? observedLabel
              : "Checked successor";
            next.runtime.management.binding.binding_id = "review11-successor";
            next.trust_key.binding_id = "review11-successor";
            // Even the requested key on B does not prove that POST on A saved.
            next.trust_key.fingerprint = kind === "problem"
              ? fingerprint
              : "SHA256:successor";
            next.recent_audit = [];
            return route.fulfill({ json: next });
          }
          if (read > 2) {
            // Any unintended recheck after B would return A. An explicit unknown
            // check also gets A first, to demonstrate that it stays retired.
            json.runtime.label = kind === "problem"
              ? "Old sender binding"
              : "Rechecked sender";
          }
          return route.fulfill({ json });
        }
        const json = reactivate && read === 1 ? revokedDetail() : detail();
        if (denial && read > 1) {
          await earlier.promise;
          json.runtime.label = "Stale owner detail";
          return route.fulfill({ json });
        }
        if (keyReceipt && read > 1) {
          if (overlapKey && read === 2) {
            json.runtime.label = "Intervening binding";
            json.runtime.management.binding.binding_id = "intervening-binding";
            json.trust_key.binding_id = "intervening-binding";
            return route.fulfill({ json });
          }
          const observation = read - (overlapKey ? 1 : 0);
          if (observation === 2 && !unknownKey) {
            return route.fulfill({ status: 503, body: "PRIVATE GET failure" });
          }
          if (observation === (unknownKey ? 2 : 3)) {
            const old = reactivate ? revokedDetail() : detail();
            old.runtime.label = "Old sender binding";
            return route.fulfill({ json: old });
          }
          json.runtime.label = "Active successor";
          json.runtime.management.binding.binding_id = "successor";
          json.trust_key.binding_id = "successor";
          // The submitted key on a different binding cannot settle the earlier POST.
          json.trust_key.fingerprint = fingerprint;
          return route.fulfill({ json });
        }
        if (conflictReadRace) {
          if (read === 2) {
            conflictRecheckStarted.resolve();
            await hold.promise;
            return route.fulfill({
              status: conflictReadDenied ? 403 : 503,
              body: "PRIVATE recheck",
            });
          }
          return route.fulfill({ json });
        }
        if (roleReadRace) return route.fulfill({ json });
        if (read > (savedAfterFault ? 3 : 2) && visitRace) {
          json.runtime.label = "Active successor";
          json.runtime.management.binding.binding_id = "successor";
          json.trust_key.binding_id = "successor";
          return route.fulfill({ json });
        }
        if (read > 1 && revokeParentFault) return route.fulfill({ json: revokedDetail() });
        if (read === 2 && revokeRead) {
          await earlier.promise;
          if (scenario === "revoke-read-failed") {
            return route.fulfill({ status: 503, body: "PRIVATE" });
          }
          if (scenario === "revoke-read-successor") {
            json.runtime.label = "Active successor";
            json.runtime.management.binding.binding_id = "successor";
            json.trust_key.binding_id = "successor";
          } else {
            json.runtime.label = "Delayed retired binding";
          }
          return route.fulfill({ json });
        }
        if (read > 1 && lostResponse) {
          if (lostOverlap) {
            await earlier.promise;
            json.runtime.label = "Earlier successor";
          } else if (read === 2) {
            return route.fulfill({ json });
          } else {
            json.runtime.label = "Active successor";
          }
          json.runtime.management.binding.binding_id = "successor";
          json.trust_key.binding_id = "successor";
          return route.fulfill({ json });
        }
        if (read === 2 && overlap) {
          await earlier.promise;
          json.runtime.label = "Earlier";
          return route.fulfill({ json });
        }
        if (during && reads === 3) {
          json.runtime.label = "Delayed";
          await earlier.promise;
        }
        if (reads > 1) {
          if (scenario === "settings-late" || (!normal && !query)) {
            await hold.promise;
          }
          if (
            parentWait || during || overlap || scenario === "settings-binding"
          ) {
            json.runtime.management.binding.binding_id =
              json.trust_key
                .binding_id =
                "successor";
          }
          if (
            scenario === "failure" &&
            reads === 2
          ) {
            return route.fulfill({ status: 503, body: "PRIVATE" });
          }
          if (scenario === "earlier-settings") {
            json.endpoint = "https://next.example.test";
          }
          if (
            (scenario === "during-registration" &&
              json.runtime.label === "Delayed") ||
            (parentWait && !verifying && scenario !== "parent-member")
          ) {
            json.runtime.management.binding.binding_id = "another";
            json.trust_key.binding_id = "another";
          }
          if (scenario === "wrong") json.runtime.runtime_id = "different";
          if (scenario === "binding-mismatch") {
            json.trust_key.binding_id = "different";
          }
          if (changed) json.runtime.label = "Second account";
          json.trust_key.fingerprint = keySuccess ? fingerprint : "SHA256:new";
          if (scenario === "replace") {
            json.runtime.management.binding.binding_id = "receipt-binding";
            json.trust_key.binding_id = "receipt-binding";
          }
          json.recent_audit = [];
          if (scenario === "revoke" || scenario === "earlier-revoke") {
            const revoked = revokedDetail();
            Object.assign(
              json.runtime.management.binding,
              revoked.runtime.management.binding,
            );
            Object.assign(json.trust_key, revoked.trust_key);
          }
        }
        return route.fulfill({ json });
      });
      const region = page.locator(".runtime-detail-page");
      const has = (text: string) =>
        region.getByText(text, { exact: false }).first().waitFor();
      try {
        const response = await page.goto(
          `${origin}/w/home-owner/settings/runtimes/arcadia`,
        );
        assertEquals(response?.status(), 200);
        async function capture(stage: string, mutationStatus?: number) {
          const image = `${output}/${scenario}-${stage}.png`;
          await page.screenshot({ path: image });
          const snapshot = await page.locator("body").ariaSnapshot();
          const overflow = await page.evaluate(() =>
            document.documentElement.scrollWidth > innerWidth
          );
          captures.push({
            scenario,
            width,
            theme,
            stage,
            status: response?.status(),
            mutationStatus,
            image,
            sha256: await sha256File(image),
            snapshot,
            errors: [...errors],
            gets: [...gets],
            writes: [...writes],
            overflow,
          });
          console.log(scenario, stage, JSON.stringify(gets), writes.length);
          if (!before) {
            assert(!snapshot.includes("PRIVATE"));
            assert(!overflow);
          }
        }
        const button = (name: string) =>
          page.getByRole("button", { name, exact: true });
        const alerts = page.locator(".workspace-alert");
        const revokePath = "/api/w/home-owner/runtimes/arcadia/trust-key";
        const isRevoke = (r: { method(): string; url(): string }) =>
          r.method() === "DELETE" && new URL(r.url()).pathname === revokePath;
        const refresh = async (view = "detail") => {
          await region.locator("a").first().evaluate(
            (link: HTMLAnchorElement, view) => {
              link.href = location.pathname + "?view=" + view;
              link.click();
            },
            view,
          );
        };
        const isDetailRead = (r: { method(): string; url(): string }) =>
          r.method() === "GET" && r.url().endsWith("/runtimes/arcadia");
        const assertFenced = async () => {
          for (
            const name of [
              "Identity and binding",
              "Runtime settings",
              "Workspace trust",
              "Recent trust audit",
              "Delete Runtime registration",
            ]
          ) {
            assertEquals(
              await region.getByRole("heading", { name, exact: true }).count(),
              0,
            );
          }
          assertEquals(
            await region.locator("form, input, textarea, pre").count(),
            0,
          );
          assertEquals(
            await region.getByRole("link", { name: "Workdirs" }).count(),
            0,
          );
          assertEquals(
            await region.getByRole("button").count(),
            await button("Check current Runtime details").count(),
          );
          assert(!/SHA256:current|PRIVATE/.test(await region.innerText()));
        };
        if (conflictReadRace) {
          const status = conflictReadDenied ? 403 : 503;
          const reply = page.waitForResponse((r) =>
            isDetailRead(r.request()) && r.status() === status
          );
          void reply.catch(() => {});
          await button("Revoke trust").click();
          await conflictRecheckStarted.promise;
          await refresh("between-conflict-and-recheck");
          await page.getByText("Workspace details could not be loaded").waitFor();
          assertEquals(await region.getByText(/was rejected|PRIVATE/).count(), 0);
          const recover = async () => {
            parentRecovered = true;
            await page.getByRole("button", { name: "Retry", exact: true }).click();
            await has("The earlier revocation was rejected.");
          };
          if (conflictReadDenied) {
            await recover();
            assert(await button("Revoke trust").isDisabled());
          }
          hold.resolve();
          await reply;
          if (conflictReadDenied) {
            await button("Revoke trust").waitFor({ state: "detached" });
            await assertFenced();
            assertEquals(await region.getByText(/was rejected|PRIVATE/).count(), 0);
          } else {
            await recover();
            await button("Revoke trust").waitFor();
          }
          assertEquals(reads, 4);
          assertEquals(writes, [`DELETE ${revokePath}`]);
          await capture("late-conflict-recheck");
          continue;
        }
        if (roleReadRace) {
          const stagedRead = page.waitForRequest((r) => r.method() === "GET" &&
            r.url().endsWith(holdRoleIdentity ? "/whoami" : "/workspace"));
          void stagedRead.catch(() => {});
          await button("Revoke trust").click();
          await stagedRead;
          await conflictRecheckStarted.promise;
          await refresh("between-conflict-and-role-recheck");
          await page.getByText("Workspace details could not be loaded").waitFor();
          assertEquals(await region.getByText(/was rejected|PRIVATE/).count(), 0);
          const retry = async () => {
            parentRecovered = true;
            await page.getByRole("button", { name: "Retry", exact: true }).click();
          };
          if (readOnlyParent) {
            await retry();
            await retryWorkspaceStarted.promise;
            if (identityFailsFirst) {
              const failed = page.waitForEvent("requestfailed", {
                predicate: (r) => r.url().endsWith("/whoami"),
              });
              hold.resolve();
              await failed;
              await page.evaluate(() => new Promise<void>((done) =>
                requestAnimationFrame(() => requestAnimationFrame(() => done()))));
              releaseRetryWorkspace.resolve();
            } else {
              await has("Verifying Runtime management access");
              await assertFenced();
              assertEquals(await region.getByText(/was rejected/).count(), 0);
              hold.resolve();
            }
            if (parentReadRoleMatches) {
              await region.getByRole("heading", { name: "Identity and binding", exact: true }).waitFor();
            } else {
              if (parentReadRoleFailed) await has("Could not verify Runtime management access.");
              else await region.getByText("Verifying Runtime management access").waitFor({ state: "detached" });
              await assertFenced();
            }
            assertEquals(await region.getByText(/was rejected|PRIVATE/).count(), 0);
            for (const control of ["Revoke trust", "Edit Runtime", "Test"]) {
              assertEquals(await button(control).count(), 0);
            }
            assertEquals(reads, 4);
            assertEquals(writes, ["DELETE " + revokePath]);
            await capture("read-only-parent");
            continue;
          }
          if (movedBeforeRole) {
            parentRecovered = true;
            await page.evaluate(() => {
              const link = document.createElement("a");
              link.href = location.pathname.replace(/arcadia$/, "other");
              document.body.append(link);
              link.click();
              link.remove();
            });
            await region.getByRole("heading", { name: "Other", exact: true }).waitFor();
          } else if (!applyRoleBeforeRetry) {
            await retry();
            if (holdRoleIdentity) {
              await has("Verifying Runtime management access");
              await assertFenced();
              assertEquals(await region.getByText(/was rejected/).count(), 0);
            } else {
              await has("The earlier revocation was rejected.");
              assert(await button("Revoke trust").isDisabled());
            }
          }
          const beforeRelease = gets.length;
          const identityReply = applyRoleBeforeRetry
            ? page.waitForResponse((r) => r.url().endsWith("/whoami") && r.ok())
            : null;
          releasingRole = true;
          hold.resolve();
          await roleResponseServed.promise;
          if (identityReply) {
            await (await identityReply).finished();
            await page.evaluate(() => new Promise<void>((done) =>
              requestAnimationFrame(() => requestAnimationFrame(() => done()))));
            assertEquals(gets.slice(beforeRelease), ["/api/auth/whoami"]);
            await retry();
          }
          if (movedBeforeRole) {
            await page.evaluate(() => new Promise<void>((done) =>
              requestAnimationFrame(() => requestAnimationFrame(() => done()))));
            assert(await button("Revoke trust").isEnabled());
          } else if (roleIdentityChanged || roleIdentityUnavailable) {
            if (roleIdentityUnavailable) await has("Could not verify Runtime management access.");
            await button("Revoke trust").waitFor({ state: "detached" });
            await assertFenced();
          } else {
            await button("Revoke trust").waitFor({ state: "detached" });
            await region.getByRole("heading", { name: "Identity and binding", exact: true }).waitFor();
            assertEquals(await button("Edit Runtime").count(), 0);
            assertEquals(await button("Test").count(), 0);
          }
          assertEquals(await region.getByText(/was rejected|PRIVATE/).count(), 0);
          if (!applyRoleBeforeRetry) {
            assertEquals(gets.slice(beforeRelease),
              holdRoleIdentity || movedBeforeRole ? [] : ["/api/auth/whoami"]);
          }
          assertEquals(reads, movedBeforeRole ? 3 : 4);
          assertEquals(writes, ["DELETE " + revokePath]);
          await capture("late-role-recheck");
          if (roleIdentityUnavailable) {
            await refresh("new-authorized-read");
            await has("The earlier revocation was rejected.");
            await button("Revoke trust").waitFor();
            assertEquals(reads, 5);
            assertEquals(writes, ["DELETE " + revokePath]);
          }
          continue;
        }
        if (visitRace) {
          const writePath = lateKey ? "/api/w/home-owner/runtimes" : revokePath;
          if (lateKey) {
            await page.getByLabel("Runtime public key", { exact: true }).fill(key);
            await has(fingerprint);
          }
          const isWrite = (r: { method(): string; url(): string }) => r.method() !== "GET" && r.url().endsWith(writePath);
          const sent = page.waitForRequest(isWrite);
          const replied = lateKey ? page.waitForEvent("requestfailed", { predicate: isWrite })
            : page.waitForResponse((r) => isWrite(r.request()));
          void replied.catch(() => {});
          const parentRead = page.waitForRequest((r) => r.url().endsWith("/workspace") && r.method() === "GET");
          void parentRead.catch(() => {});
          await button(lateKey ? "Replace trusted key" : "Revoke trust").click();
          await sent;
          await refresh("late-visit");
          await parentRead;
          if (pendingConflict) {
            await page.getByText("Updating…", { exact: true }).waitFor();
            await button("Revoke trust").waitFor({ state: "detached" });
          } else {
            await page.getByText("Workspace details could not be loaded").waitFor();
          }
          if (moveBeforeDenial) {
            parentRecovered = true;
            await page.evaluate(() => {
              const link = document.createElement("a");
              link.href = location.pathname.replace(/arcadia$/, "other");
              document.body.append(link);
              link.click();
              link.remove();
            });
            await region.getByRole("heading", { name: "Other", exact: true }).waitFor();
          }
          hold.resolve();
          const reply = await replied;
          if ("finished" in reply && reply.status() !== 401 && reply.status() !== 403) await reply.finished();
          // Let the captured response settle while the parent read is still held/failed.
          await page.evaluate(() => new Promise<void>((done) => requestAnimationFrame(() => requestAnimationFrame(() => done()))));
          assertEquals(await region.getByText(/was revoked|outcome is unknown|was rejected/).count(), 0);
          parentRecovered = true;
          if (moveBeforeDenial) {
            await button("Edit Runtime").waitFor();
            assertEquals(writes, [`DELETE ${revokePath}`]);
            await capture("new-visit");
            continue;
          }
          if (pendingConflict) {
            earlier.resolve();
            await has("The earlier revocation was rejected.");
            await button("Check current Runtime details").click();
          } else {
            await page.getByRole("button", { name: "Retry", exact: true }).click();
            if (scenario === "visit-revoke-denied") {
              await region.waitFor();
              await assertFenced();
              assertEquals(await region.getByText(/was revoked|was rejected|PRIVATE/).count(), 0);
            } else {
              await has(lateKey ? "outcome is unknown" : "Workspace trust was revoked.");
              if (savedAfterFault) {
                await has("Current Runtime details could not be verified.");
                await assertFenced();
                await button("Check current Runtime details").click();
              }
            }
          }
          if (scenario !== "visit-revoke-denied") {
            await has("Active successor");
            await has("not evidence of the earlier");
            assertEquals(await button("Test").count(), 0);
          }
          assertEquals(writes, [`${lateKey ? "POST" : "DELETE"} ${writePath}`]);
          assertEquals(reads, savedAfterFault ? 4 : 3);
          await capture("late-visit");
          continue;
        }
        if (review11) {
          const [, action, kind, current] = review11;
          const revoke = action === "revoke";
          const actionName = revoke
            ? "Revoke trust"
            : action === "reactivate"
            ? "Reactivate with this key"
            : "Replace trusted key";
          const input = page.getByLabel("Runtime public key", { exact: true });
          if (!revoke) {
            await input.fill(key);
            await has(fingerprint);
          }
          const method = revoke ? "DELETE" : "POST";
          const path = revoke ? revokePath : "/api/w/home-owner/runtimes";
          const isWrite = (r: { method(): string; url(): string }) =>
            r.method() === method && new URL(r.url()).pathname === path;
          const writing = page.waitForRequest(isWrite);
          const result = page.waitForResponse((r) => isWrite(r.request()));
          // Keep the response observable without hiding a failure before release.
          void result.catch(() => {});
          void writing.catch(() => {});
          await button(actionName).click();
          assertEquals(
            (await writing).postDataJSON().expected_binding_id,
            action === "reactivate" ? "revoked-binding" : "binding-3",
          );

          // Adopt the ordinary GET while the original write is still held.
          // In the session control only the authentication reference changes.
          changed = current === "session";
          await refresh("review-11");
          await region.getByRole("heading", {
            name: observedLabel,
            exact: true,
          })
            .waitFor();
          await page.locator(".deferred-refresh").waitFor({
            state: "detached",
          });
          if (changed) assert(checked);
          const currentSubmit = button(
            revoke || current === "sender" ? actionName : "Replace trusted key",
          );
          const submitting = button(revoke ? "Revoking…" : "Saving…");
          if (current === "member") {
            assertEquals(await currentSubmit.or(submitting).count(), 0);
          } else {
            await submitting.and(page.locator(":disabled")).waitFor();
          }
          assertEquals(reads, 2);
          const beforeReplyGets = gets.length;
          hold.resolve();
          const reply = await result;
          assertEquals(reply.status(), kind === "problem" ? 502 : 409);
          assertEquals(await reply.finished(), null);

          const check = button("Check current Runtime details");
          if (current === "member") {
            // No management control remains to expose busy/settled here.
            await page.evaluate(() =>
              new Promise<void>((resolve) =>
                requestAnimationFrame(() =>
                  requestAnimationFrame(() => resolve())
                )
              )
            );
          } else {
            // Both reviewed and candidate builds expose one enabled control at
            // settlement; do not wait for the new notice in --before mode.
            await currentSubmit.or(check).and(page.locator(":enabled"))
              .waitFor();
          }
          await capture("mutation-settled", reply.status());
          assertEquals(writes, [`${method} ${path}`]);
          const rechecked = kind !== "problem" && current === "sender";
          assertEquals(reads, rechecked ? 3 : 2);
          assertEquals(
            gets.slice(beforeReplyGets),
            rechecked
              ? [
                "/api/w/home-owner/runtimes/arcadia",
                "/api/w/home-owner/workspace",
                "/api/auth/whoami",
              ]
              : [],
          );
          if (before) continue;

          const reason = kind === "stale_binding"
            ? "The Runtime binding changed."
            : "The key fingerprint is already in use.";
          const unknown = region.getByText(/Registration outcome is unknown\./);
          const body = page.locator("body");
          if (current === "member" || current === "session") {
            assert(
              !(await body.innerText()).includes(
                kind === "problem" ? connectionCause : reason,
              ),
            );
            assertEquals(await unknown.count(), 0);
            assertEquals(await check.count(), 0);
            assertEquals(
              await currentSubmit.count(),
              current === "member" ? 0 : 1,
            );
            await has(observedLabel);
          } else if (rechecked) {
            await alerts.filter({ hasText: reason }).waitFor();
            await has("Rechecked sender");
            assertEquals(await input.inputValue(), "");
          } else if (kind !== "problem") {
            const rejection = revoke
              ? "The earlier revocation was rejected."
              : "The earlier trust change was rejected.";
            await region.getByRole("alert").filter({
              hasText: `${rejection} ${reason}`,
            }).waitFor();
            await has(observedLabel);
            await has("SHA256:successor");
            assert(!(await region.innerText()).includes("SHA256:current"));
            assertEquals(await input.inputValue(), "");
            assert(await currentSubmit.isEnabled());
            assertEquals(await check.count(), 0);
          } else {
            await unknown.filter({ hasText: connectionCause }).waitFor();
            await has("Current Runtime details could not be verified.");
            await assertFenced();
            assert(!(await region.innerText()).includes(observedLabel));
            await check.click();
            await check.and(page.locator(":enabled")).waitFor();
            await assertFenced();
            assert(!(await region.innerText()).includes("Old sender binding"));
            assertEquals(reads, 3);
            await capture("sender-read-settled");
            await check.click();
            await has("Checked successor");
            await has("not evidence of the earlier trust change");
            await unknown.filter({ hasText: connectionCause }).waitFor();
            await button("Replace trusted key").and(page.locator(":enabled"))
              .waitFor();
            assertEquals(await input.inputValue(), "");
            assertEquals(
              await region.locator(".section-state.success").count(),
              0,
            );
            assertEquals(reads, 4);
            assertEquals(writes, [`${method} ${path}`]);
            await capture("successor-read-settled");
          }
          continue;
        }
        if (keyReceipt) {
          const action = reactivate
            ? "Reactivate with this key"
            : "Replace trusted key";
          const receipt = region.getByText(
            unknownKey
              ? /Registration outcome is unknown\./
              : reactivate
              ? "Workspace trust was reactivated."
              : "The trusted Runtime key was replaced.",
            { exact: true },
          );
          const check = button("Check current Runtime details");
          await page.getByLabel("Runtime public key", { exact: true }).fill(
            key,
          );
          await has(fingerprint);
          const writing = page.waitForRequest((r) => r.method() === "POST");
          await button(action).click();
          assertEquals(
            (await writing).postDataJSON().expected_binding_id,
            reactivate ? "revoked-binding" : "binding-3",
          );
          if (overlapKey) {
            await refresh();
            await has("Intervening binding");
            hold.resolve();
          }
          await receipt.waitFor();
          await check.and(page.locator(":enabled")).waitFor();
          await has("Current Runtime details could not be verified.");
          if (unknownKey) assertEquals(gets, []);
          else await region.locator(".section-state.error").waitFor();
          await assertFenced();
          const oldRead = page.waitForResponse((response) =>
            isDetailRead(response.request())
          );
          await check.click();
          await oldRead;
          await check.and(page.locator(":enabled")).waitFor();
          await assertFenced();
          assert(!(await region.innerText()).includes("Old sender binding"));
          assert(await receipt.isVisible());
          await capture("trust-receipt-unverified");
          await check.click();
          await region.getByRole("heading", { name: "Active successor" })
            .waitFor();
          await has("not evidence of the earlier trust change");
          await button("Replace trusted key").and(page.locator(":enabled"))
            .waitFor();
          assert(await receipt.isVisible());
          assertEquals(
            await page.getByLabel("Runtime public key", { exact: true })
              .inputValue(),
            "",
          );
          if (unknownKey) {
            assertEquals(
              await region.locator(".section-state.success").count(),
              0,
            );
          }
          assertEquals(reads, overlapKey ? 5 : unknownKey ? 3 : 4);
          assertEquals(writes, ["POST /api/w/home-owner/runtimes"]);
          continue;
        }
        if (denial) {
          await button("Reveal public key").click();
          await region.locator(".runtime-public-key").getByText(key, {
            exact: true,
          }).waitFor();
          await button("Edit Runtime").click();
          await page.getByLabel("Label", { exact: true }).fill("Owner draft");
          await page.getByLabel("Runtime public key", { exact: true }).fill(
            key,
          );
          await has(fingerprint);
          const writing = page.waitForRequest((r) => r.method() !== "GET");
          await button(denyRevoke ? "Revoke trust" : "Replace trusted key")
            .click();
          await writing;
          const late = page.waitForRequest(isDetailRead);
          await refresh();
          await late;
          await page.locator(".deferred-refresh").waitFor();
          hold.resolve();
          await alerts.getByText(/access denied/i).waitFor();
          await assertFenced();
          earlier.resolve();
          await page.waitForURL("**/arcadia?view=detail");
          await page.locator(".deferred-refresh").waitFor({
            state: "detached",
          });
          await assertFenced();
          const later = page.waitForRequest(isDetailRead);
          await refresh("later");
          await later;
          await page.waitForURL("**/arcadia?view=later");
          await page.locator(".deferred-refresh").waitFor({
            state: "detached",
          });
          await assertFenced();
          assertEquals(
            await button("Check current Runtime details").count(),
            0,
          );
          assert(!(await page.locator("body").innerText()).includes("PRIVATE"));
          await capture("access-denied");
          assertEquals(revealReads, 1);
          assertEquals(reads, 3);
          assertEquals(writes, [
            denyRevoke
              ? `DELETE ${revokePath}`
              : "POST /api/w/home-owner/runtimes",
          ]);
          continue;
        }
        if (revokeProblem) {
          await button("Revoke trust").click();
          await has("Workspace trust revocation outcome is unknown.");
          await has(connectionCause);
          await assertFenced();
          assertEquals(gets, []);
          assertEquals(writes, [`DELETE ${revokePath}`]);
          continue;
        }
        if (revokeRead || lostResponse) {
          const receipt = region.getByText(
            lostResponse
              ? /Workspace trust revocation outcome is unknown\./
              : "Workspace trust was revoked.",
            { exact: true },
          );
          const check = button("Check current Runtime details");
          const assertSuccessor = async () => {
            await region.getByRole("heading", { name: "Active successor" })
              .waitFor();
            await has("not evidence of the earlier revocation");
            await button("Revoke trust").and(page.locator(":enabled"))
              .waitFor();
            assert(await button("Edit Runtime").isEnabled());
            assert(await receipt.isVisible());
          };
          const writing = page.waitForRequest(isRevoke);
          const response = lostResponse
            ? page.waitForEvent("requestfailed", { predicate: isRevoke })
            : null;
          const reading = revokeRead || lostOverlap
            ? page.waitForRequest(isDetailRead)
            : null;
          await button("Revoke trust").click();
          assertEquals((await writing).postDataJSON(), {
            expected_binding_id: "binding-3",
          });
          if (revokeParentFault) {
            await page.getByText("Workspace details could not be loaded").waitFor();
            assertEquals(await receipt.count(), 0);
            assertEquals(await button("Test").count(), 0);
            parentRecovered = true;
            await page.getByRole("button", { name: "Retry", exact: true }).click();
            await receipt.waitFor();
            await region.getByText("revoked", { exact: true }).first().waitFor();
            assertEquals(reads, 3);
            assertEquals(writes, [`DELETE ${revokePath}`]);
            await capture("parent-recovery");
            continue;
          }
          if (lostOverlap) {
            await refresh();
            await reading;
            await page.locator(".deferred-refresh").waitFor();
            hold.resolve();
          }
          if (lostResponse) await response;
          else {
            await reading;
            await page.locator(".deferred-refresh").waitFor();
          }
          await receipt.waitFor();
          await assertFenced();
          await capture("before-observation");
          if (lostResponse) {
            assertEquals(reads, lostOverlap ? 2 : 1);
            if (lostOverlap) {
              earlier.resolve();
              await page.waitForURL("**/arcadia?view=detail");
              await page.locator(".deferred-refresh").waitFor({
                state: "detached",
              });
              assertEquals(
                await region.getByText("Earlier successor", { exact: true })
                  .count(),
                0,
              );
              await assertFenced();
            } else {
              assertEquals(gets, []);
              await check.click();
              await check.and(page.locator(":enabled")).waitFor();
              assertEquals(reads, 2);
              await assertFenced();
              await check.click();
              await assertSuccessor();
              assertEquals(reads, 3);
            }
            assertEquals(
              await region.getByText("Workspace trust was revoked.", {
                exact: true,
              }).count(),
              0,
            );
          } else {
            earlier.resolve();
            if (scenario === "revoke-read-successor") {
              await assertSuccessor();
            } else {
              await check.and(page.locator(":enabled")).waitFor();
              if (scenario === "revoke-read-failed") {
                await region.locator(".section-state.error").waitFor();
              } else {
                await has("Current Runtime details could not be verified.");
                assertEquals(
                  await region.getByText("Delayed retired binding", {
                    exact: true,
                  }).count(),
                  0,
                );
              }
              await assertFenced();
            }
            assertEquals(reads, 2);
            assertEquals(new Set(gets).size, 5);
            assertEquals(gets.length, 5);
          }
          assert(await receipt.isVisible());
          assertEquals(writes, [`DELETE ${revokePath}`]);
          await capture("revocation-outcome");
          continue;
        }
        if (revokedWithoutDetail) {
          const revoke = button("Revoke trust");
          const request = page.waitForRequest(isRevoke);
          const result = page.waitForResponse((response) =>
            isRevoke(response.request())
          );
          await revoke.click();
          await request;
          if (losingSession) {
            await switchAccount();
            await region.getByText("SHA256:current", { exact: true }).first()
              .waitFor({
                state: "hidden",
              });
            hold.resolve();
          }
          assertEquals((await result).status(), 500);
          await (await result).finished();
          if (losingSession) {
            await page.evaluate(() =>
              new Promise<void>((resolve) =>
                requestAnimationFrame(() =>
                  requestAnimationFrame(() => resolve())
                )
              )
            );
            assert(!(await region.innerText()).includes("SHA256:current"));
            assertEquals(await revoke.count(), 0);
            assertEquals(
              await region.getByText("Workspace trust was revoked.", {
                exact: true,
              }).count(),
              0,
            );
          } else if (before) {
            await has("Revocation is confirmed");
            assertEquals(await revoke.count(), 1);
          } else {
            await region.getByText("Workspace trust was revoked.", {
              exact: true,
            }).waitFor();
            await has("Current Runtime details could not be verified.");
            assert(!(await region.innerText()).includes("SHA256:current"));
            assertEquals(await revoke.count(), 0);
            assertEquals(gets, []);
          }
          assertEquals(writes, [
            "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
          ]);
          await capture("revocation-outcome");
          continue;
        }
        const unsent = scenario.startsWith("before-") ||
          scenario === "edit-change";
        if (settings || overlap) {
          await button("Edit Runtime").click();
          await page.getByLabel("Label", { exact: true }).fill("Edited");
        }
        if (
          replace || query || earlierSuccess || scenario === "settings-binding"
        ) {
          await page.getByLabel("Runtime public key", { exact: true }).fill(
            `yoi-ed25519-pub:v1:${"A".repeat(43)}`,
          );
          await has("sha256:66687");
        }
        if (scenario === "edit-change" && !before) {
          // 配信済みのタブ間通知では、古いフォームを操作させる前に退避する。
          await switchAccount();
          await alerts.filter({
            hasText: "Your session changed. Reload the page.",
          }).waitFor();
          assertEquals(await region.locator("input, textarea").count(), 0);
          assertEquals(await button("Save Runtime settings").count(), 0);
          assert(!/SHA256:|Edited|Arcadia/.test(await region.innerText()));
          await capture("unsent");
          assertEquals(writes, []);
          continue;
        }
        if (scenario === "edit-change") await switchAccount();
        const revoked = scenario === "revoke" || scenario === "earlier-revoke";
        const waitForCurrentObservation = () =>
          revoked
            ? button("Reactivate with this key").waitFor()
            : keySuccess
            ? region.getByRole("region", { name: "Identity and binding" })
              .getByText(fingerprint, { exact: true }).waitFor()
            : has("SHA256:new");
        const assertCleared = async () => {
          await waitForCurrentObservation();
          assertEquals(await page.locator("textarea").inputValue(), "");
          assertEquals(await button("Save Runtime settings").count(), 0);
          await region.locator(".runtime-trust-comparison").getByText(
            "Enter a valid public key",
            { exact: true },
          ).waitFor();
        };
        const assertUnverified = async () => {
          assertEquals(await alerts.count(), 1);
          const reason = replace
            ? "fingerprint is already in use"
            : "binding changed";
          const notice = await alerts.innerText();
          assert(
            notice.includes(reason) &&
              notice.includes(
                "Could not verify Runtime trust. Reload the page.",
              ),
          );
        };
        if (parentWait) {
          // 遷移自体は競合前。親の待機が解けて実際に登録・権限を読むのは検証後。
          const write = page.waitForRequest((r) => r.method() !== "GET");
          await button(replace ? "Replace trusted key" : "Revoke trust")
            .click();
          await write;
          const parent = page.waitForRequest((r) =>
            r.url().endsWith("/whoami")
          );
          await refresh();
          await parent;
          verifying = true;
          hold.resolve();
          await has("SHA256:new");
          await button("Edit Runtime").click();
          await page.getByLabel("Label", { exact: true }).fill("New draft");
          const detail = page.waitForResponse((r) =>
            r.url().endsWith("/runtimes/arcadia")
          );
          verifying = false;
          earlier.resolve();
          await detail;
          await page.waitForURL("**/arcadia?view=detail");
          await page.locator(".deferred-refresh").waitFor({
            state: "detached",
          });
          await capture("settled");
          await assertUnverified();
          assertEquals(await button("Save Runtime settings").count(), 0);
          assertEquals(await button("Edit Runtime").count(), 0);
          assertEquals(await button("Revoke trust").count(), 0);
          assert(!(await region.innerText()).includes("SHA256:new"));
          assertEquals(reads, 3);
          assertEquals(writes, [
            replace
              ? "POST /api/w/home-owner/runtimes"
              : "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
          ]);
          continue;
        }
        if (during) {
          // 競合後の詳細を止め、通常読取の認証と権限だけ先に通す。
          const readDetail = () =>
            page.waitForRequest((r) => r.url().endsWith("/runtimes/arcadia"));
          const conflict = readDetail();
          await button("Revoke trust").click();
          await conflict;
          const route = readDetail();
          const workspace = page.waitForResponse((r) =>
            r.url().endsWith("/workspace") && r.status() === 200
          );
          await refresh();
          await Promise.all([route, workspace]);
          await page.locator(".deferred-refresh").waitFor();
          verifying = true;
          hold.resolve();
          const member = scenario === "during-member";
          if (member || scenario === "during-registration") {
            await has("SHA256:new");
          } else {await alerts.filter({
              hasText: scenario === "during-denied"
                ? "Could not verify"
                : "session changed",
            }).waitFor();}
          earlier.resolve();
          await page.locator(".deferred-refresh").waitFor({
            state: "detached",
          });
          await capture("settled");
          assertEquals(await button("Revoke trust").count(), 0);
          assertEquals(await button("Edit Runtime").count(), 0);
          assertEquals(await alerts.count(), 1);
          if (scenario === "during-registration") await assertUnverified();
          if (member) {
            await alerts.filter({ hasText: "access is no longer available" }).waitFor();
            assertEquals(await alerts.filter({ hasText: "binding changed" }).count(), 0);
            assertEquals(await region.getByText(/was rejected/).count(), 0);
          }
          const text = await region.innerText();
          assert(!text.includes("Delayed"));
          assertEquals(text.includes("SHA256:new"), member);
          assertEquals(writes, [
            "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
          ]);
          assertEquals(reads, 3);
          continue;
        }
        if (overlap) {
          const reading = page.waitForRequest((r) =>
            r.url().endsWith("/runtimes/arcadia")
          );
          await refresh();
          await reading;
          await page.locator(".deferred-refresh").waitFor();
          const save = scenario === "earlier-settings";
          if (save) {
            await page.getByLabel("Endpoint", { exact: true }).fill(
              "https://next.example.test",
            );
          }
          await button(
            save
              ? "Save Runtime settings"
              : replace
              ? "Replace trusted key"
              : "Revoke trust",
          ).click();
          if (scenario !== "earlier-last") {
            earlier.resolve();
            await has("Earlier");
          }
          hold.resolve();
          await waitForCurrentObservation();
          earlier.resolve();
          await page.locator(".deferred-refresh").waitFor({
            state: "detached",
          });
          await capture("fresh");
          if (revoked) assert(!(await button("Revoke trust").isEnabled()));
          else {assert(
              (await region.innerText()).includes(
                keySuccess ? fingerprint : "SHA256:new",
              ),
            );}
          if (earlierSuccess) {
            await assertCleared();
            await has(
              save
                ? "Runtime settings were updated."
                : replace
                ? "The trusted Runtime key was replaced."
                : "Workspace trust was revoked.",
            );
            assertEquals(writes, [
              save
                ? "POST /api/w/home-owner/runtimes/arcadia"
                : replace
                ? "POST /api/w/home-owner/runtimes"
                : "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
            ]);
            assertEquals(gets.length, 5);
            continue;
          }
          await alerts.filter({
            hasText: scenario === "earlier-last"
              ? "access is no longer available"
              : "binding changed",
          }).waitFor();
          if (scenario === "earlier-last") {
            assertEquals(await alerts.filter({ hasText: "binding changed" }).count(), 0);
            assertEquals(await region.getByText(/was rejected/).count(), 0);
          }
          assertEquals(await button("Save Runtime settings").count(), 0);
          assertEquals(
            await button("Edit Runtime").count(),
            scenario === "earlier-first" ? 1 : 0,
          );
          assertEquals(writes, [
            "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
          ]);
          assertEquals(gets.length, 3);
          continue;
        }
        if (query) {
          changed = true;
          await refresh();
          await has("Second account");
          assert(checked);
          await assertCleared();
          await capture("fresh");
          assertEquals(writes, []);
          continue;
        }
        const delayed = scenario === "settings-late"
          ? page.waitForRequest((r) =>
            r.method() === "GET" && r.url().endsWith("/runtimes/arcadia")
          )
          : null;
        const writing = unsent
          ? null
          : page.waitForRequest((r) =>
            r.method() === (replace || settings ? "POST" : "DELETE")
          );
        const submit = button(
          settings
            ? "Save Runtime settings"
            : replace
            ? "Replace trusted key"
            : "Revoke trust",
        );
        if (scenario.startsWith("before-")) {
          // 同一タスク内でstampを変更してクリックし、storage通知の配信前でも送信を防ぐ。
          await submit.evaluate((control: HTMLButtonElement) => {
            localStorage.setItem(
              "yoi.browser-auth-generation",
              JSON.stringify({ id: "b", reason: "authentication" }),
            );
            control.click();
          });
        } else {
          await submit.click();
        }
        const written = await writing;
        const hidden = async () => {
          assert(
            !/SHA256:|Second account|Revoke trust|Edited|Arcadia|has been reloaded/
              .test(await region.innerText()),
          );
          assertEquals(await region.locator("input, textarea").count(), 0);
        };
        const notice = (message: string) =>
          alerts.filter({ hasText: message }).waitFor();
        if (unsent) {
          if (!before) {
            await notice(
              settings
                ? "Settings were not sent. Reload the page."
                : "Trust change was not sent. Reload the page.",
            );
            await hidden();
          }
          await capture("unsent");
          assertEquals(writes, []);
          continue;
        }
        if (late) {
          await switchAccount();
          hold.resolve();
          if (before) await has("Your session changed");
          else await notice("Reload the page");
          await hidden();
          await capture("session-changed");
          assertEquals(reads, 1);
        } else if (delayed) {
          await delayed;
          await switchAccount();
          hold.resolve();
          await notice("Reload the page");
          await hidden();
          await capture("retired");
        } else if (normal) {
          if (scenario === "settings-binding") await assertCleared();
          await waitForCurrentObservation();
          if (revoked) assert(!(await button("Revoke trust").isEnabled()));
          await has(
            settings
              ? "Runtime settings were updated."
              : replace
              ? "The trusted Runtime key was replaced."
              : "Workspace trust was revoked.",
          );
          if (settings) {
            assertEquals(written?.postDataJSON(), {
              display_name: "Edited",
              endpoint: detail().endpoint,
            });
          }
          await capture("normal");
          assertEquals(gets.length, 5);
          assertEquals(new Set(gets).size, 5);
        } else {
          const reason = replace
            ? "fingerprint is already in use"
            : "binding changed";
          if (before) await has("Reloading Runtime trust");
          else await notice(reason);
          await hidden();
          await capture("pending");
          if (scenario === "navigate") {
            await page.getByRole("link", { name: "Runtimes", exact: true })
              .first().evaluate((link: HTMLAnchorElement) => {
                link.href = "/w/home-owner/settings/runtimes/other";
                link.click();
              });
            await has("Other");
          }
          if (scenario === "auth-change") {
            await page.evaluate(() =>
              localStorage.setItem(
                "yoi.browser-auth-generation",
                "fixture-change",
              )
            );
          }
          if (scenario === "whoami-change" || scenario === "reference-change") {
            changed = true;
          }
          hold.resolve();
          if (scenario === "navigate") {
            await capture("other");
            assert(
              !/conflict|SHA256:new|binding changed/i.test(
                await page.locator("body").innerText(),
              ),
            );
          } else if (changed || scenario === "auth-change") {
            if (before) await has("Your session changed");
            else await notice("Reload the page");
            if (changed) assert(checked);
            if (!before) {
              assert(!/binding changed/.test(await alerts.innerText()));
            }
            await hidden();
            await capture("session-changed");
          } else {
            const accessDenied = scenario === "denied" ||
              scenario === "whoami-denied";
            const failed = accessDenied ||
              ["failure", "wrong", "binding-mismatch"].includes(scenario);
            if (failed) {
              if (before) await has("could not be reloaded");
              else await notice("Reload the page");
              await hidden();
              await capture("failed");
            } else {
              await has("SHA256:new");
              if (scenario === "member") {
                assertEquals(await button("Revoke trust").count(), 0);
              }
              if (!before && replace) {
                assertEquals(await page.locator("textarea").inputValue(), "");
              }
              await capture("fresh");
            }
            if (!before) {
              if (accessDenied || scenario === "member") {
                await notice(accessDenied ? "access denied" : "access is no longer available");
                assertEquals(await alerts.filter({ hasText: reason }).count(), 0);
                assertEquals(await region.getByText(/was rejected/).count(), 0);
              } else {
                await notice(reason);
              }
              assertEquals(
                await region.getByText(/Reload Runtime trust|has been reloaded/)
                  .count(),
                0,
              );
            }
            if (scenario === "after-change") {
              await switchAccount();
              await alerts.filter({ hasText: reason }).waitFor({
                state: "detached",
              });
              await notice("Your session changed. Reload the page.");
              await hidden();
              await capture("retired");
            }
          }
        }
        // 別タブ通知後のshell購読と遷移先の読取はこの操作に含めない。
        if (
          !normal && !late && scenario !== "navigate" &&
          scenario !== "after-change"
        ) {
          const count =
            ["wrong", "failure", "binding-mismatch", "auth-change"].includes(
                scenario,
              )
              ? 1
              : scenario === "denied"
              ? 2
              : 3;
          assertEquals(
            gets,
            [
              "/api/w/home-owner/runtimes/arcadia",
              "/api/w/home-owner/workspace",
              "/api/auth/whoami",
            ].slice(0, count),
          );
        }
        assertEquals(writes, [
          settings
            ? "POST /api/w/home-owner/runtimes/arcadia"
            : replace
            ? "POST /api/w/home-owner/runtimes"
            : "DELETE /api/w/home-owner/runtimes/arcadia/trust-key",
        ]);
      } finally {
        hold.resolve();
        earlier.resolve();
        await context.close();
      }
    }
  } finally {
    await Deno.writeTextFile(
      `${output}/review-context.json`,
      JSON.stringify({ before, captures }, null, 2),
    );
    await browser?.close();
    await stopOwnedProcesses(processes);
  }
});
