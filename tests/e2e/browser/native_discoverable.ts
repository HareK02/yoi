/// <reference lib="dom" />
// 実Backend・本番SPA・Chromium native WebAuthn/CTAP2を接続する。
// 代替するのは物理認証器だけ。HTTP・navigator・署名検証・storeをfakeにしない。
// 複数accountを保存したServerで、事前ID指定なしの選択が本人sessionへ届くことを確認する。
import { join } from "@std/path";
import { chromium } from "playwright";
import { serveProductionShell } from "./static_shell.ts";
import type { AuthUserResponse } from "../../../web/workspace/src/lib/generated/auth-api.ts";

const [backend, origin, build, prefix, artifacts] = Deno.args;
if (!backend || !origin || !build || !prefix || !artifacts) {
  throw new Error("Missing owned native browser environment");
}
function check(value: unknown, message: string): asserts value {
  if (!value) throw new Error(message);
}
// navigation後はbrowserの応答bufferが消えるため、実proxy応答のcloneを観測する。
// POSTの再送やcredential・Cookie本文の診断出力はしない。
const completed: { path: string; body: Promise<AuthUserResponse> }[] = [];
const server = await serveProductionShell(
  backend,
  origin,
  build,
  async (request) => {
    const url = new URL(request.url);
    if (
      request.method !== "POST" || !url.pathname.endsWith("/complete")
    ) return;
    const headers = new Headers(request.headers);
    headers.delete("host");
    headers.delete("connection");
    const response = await fetch(new URL(url.pathname, backend), {
      method: "POST",
      headers,
      body: await request.arrayBuffer(),
      redirect: "manual",
    });
    const body = response.clone().json();
    void body.catch(() => {});
    completed.push({ path: url.pathname, body });
    return response;
  },
);
let browser;
let phase = "launch";
const rows: { account: string; outcome: string }[] = [];
try {
  browser = await chromium.launch({ headless: true });
  const actors: { user_id: string; account_id: string }[] = [];
  // 両accountをServerに残し、各contextには本人のresident認証器だけを接続する。
  for (const label of ["first", "second"]) {
    phase = `${label}-registration`;
    const context = await browser.newContext({
      viewport: { width: 390, height: 844 },
    });
    const page = await context.newPage();
    const cdp = await context.newCDPSession(page);
    await cdp.send("WebAuthn.enable");
    await cdp.send("WebAuthn.addVirtualAuthenticator", {
      options: {
        protocol: "ctap2",
        transport: "usb",
        hasResidentKey: true,
        hasUserVerification: true,
        isUserVerified: true,
        automaticPresenceSimulation: true,
      },
    });
    const handle = `${prefix}-${label}`;
    await page.goto(`${origin}/register?returnTo=%2Faccount`);
    await page.getByLabel("Account ID (handle)", { exact: true }).fill(handle);
    await page.getByLabel("Display name", { exact: true }).fill(
      `Native ${label}`,
    );
    await page.getByRole("button", {
      name: "Register new account",
      exact: true,
    }).click();
    await page.waitForURL((url) => url.pathname === "/account");
    const registered = completed.shift();
    check(
      registered?.path === "/api/auth/passkeys/registration/complete",
      "registration completion missing",
    );
    const issued = await registered.body;
    check(issued.user.handle === handle, "registration owner mismatch");
    actors.push(issued.user);
    await page.getByRole("button", { name: "Log out", exact: true }).click();
    await page.waitForURL((url) => url.pathname === "/");
    phase = `${label}-login`;
    await page.goto(`${origin}/login?returnTo=%2Faccount`);
    check(
      await page.getByLabel("Account ID (handle)", { exact: true }).count() ===
        0,
      "login exposed account selection",
    );
    const optionsRequest = page.waitForRequest((request) =>
      new URL(request.url()).pathname === "/api/auth/passkeys/login/options"
    );
    await page.getByRole("button", { name: "Log in with passkey", exact: true })
      .click();
    const input = (await optionsRequest).postDataJSON();
    check(
      Object.keys(input).every((key) => key === "browser_origin"),
      "login selected an identity before authentication",
    );
    await page.waitForURL((url) => url.pathname === "/account");
    const completion = completed.shift();
    check(
      completion?.path === "/api/auth/passkeys/login/complete",
      "login completion missing",
    );
    const login = await completion.body;
    const response = await page.request.get(`${origin}/api/auth/whoami`);
    check(response.status() === 200, "whoami failed");
    const current = await response.json();
    check(
      current.session.kind === "authenticated" &&
        current.actor?.user_id === issued.user.user_id &&
        current.actor.account_id === issued.user.account_id &&
        login.user.user_id === issued.user.user_id &&
        current.authentication_reference === login.authentication_reference,
      "selected owner session mismatch",
    );
    await page.screenshot({
      path: join(artifacts, `native-${label}-account.png`),
      fullPage: true,
    });
    rows.push({ account: label, outcome: "verified-id-free-owner-session" });
  }
  check(
    actors[0].user_id !== actors[1].user_id &&
      actors[0].account_id !== actors[1].account_id,
    "distinct native accounts required",
  );
  await Deno.writeTextFile(
    join(artifacts, "native-discoverable-result.json"),
    JSON.stringify({
      status: "passed",
      rows,
      scope:
        "isolated Backend/native Chromium/virtual CTAP2; no physical device claim",
    }),
  );
} catch {
  await Deno.writeTextFile(
    join(artifacts, "native-discoverable-result.json"),
    JSON.stringify({ status: "failed", phase, rows }),
  );
  throw new Error(
    `Native discoverable scenario failed at ${phase}; no sensitive response recorded`,
  );
} finally {
  await browser?.close();
  await server.shutdown();
}
