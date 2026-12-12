/// <reference lib="dom" />
import { assert, assertEquals } from "@std/assert";
import { fromFileUrl, resolve } from "@std/path";
import { type Browser, type CDPSession, chromium, type Page } from "playwright";
import type {
  SessionConversationTurn,
  SessionHistoryPage,
  SessionSnapshotEntry,
  SessionToolAttachment,
} from "../../../web/workspace/src/lib/generated/protocol.ts";
import { startOwnedProcesses, stopOwnedProcesses } from "../src/processes.ts";

// 本番static Console → attachment loader → Blob → thumbnail/previewを通す。
// API/history/画像bytesだけをloopback fixtureで代替し、Backend認可・RSSは検証しない。
// buildを起動するrun.tsは使わない。callerがbuildを固定し、次をbefore/afterで実行する:
// deno test -A --unstable-sloppy-imports --config tools/web-ux/deno.json \
//   tools/web-ux/browser-tests/console_image_cache_test.ts -- --phase=before
const options = new Map(Deno.args.map((arg) => {
  const match = /^--(phase|static-root|idle-ms|browser-executable)=(.+)$/.exec(arg);
  if (!match) throw new Error(`Unknown argument: ${arg}`);
  return [match[1], match[2]];
}));
const phase = options.get("phase");
if (phase !== "before" && phase !== "after") throw new Error("--phase=before|after is required");
const staticRoot = resolve(
  options.get("static-root") ??
    fromFileUrl(new URL("../../../web/workspace/build", import.meta.url)),
);
const output = fromFileUrl(new URL(`../../../target/web-ux/t969/${phase}/`, import.meta.url));
// 任意の実時間idle試験。0は未実行。固定sleepによる完了推測ではなく寿命への刺激である。
const idleMs = Number(options.get("idle-ms") ?? 0);
assert(Number.isFinite(idleMs) && idleMs >= 0 && idleMs <= 180_000);
const fixtureServer = fromFileUrl(new URL("console_history_fixture_server.ts", import.meta.url));
const consolePath = "/w/console-history-review/workers/W-900-console-fixture/console";
const attachmentPrefix = "/api/w/console-history-review/runtimes/runtime-a/workers/worker-a" +
  "/sessions/session-a/attachments/";
const MiB = 1024 * 1024;
const budgets = { entries: 32, bytes: 32 * MiB, idleMs: 120_000 };
const fixtures = [
  ...Array.from({ length: 40 }, (_, i) => ({ id: `cache-small-${i}`, bytes: 4096 })),
  ...Array.from({ length: 20 }, (_, i) => ({ id: `cache-large-${i}`, bytes: 2 * MiB })),
];
const cancelled = { id: "cache-cancelled", bytes: 4096 };
function imageBody(fixture: { id: string; bytes: number }): string {
  const svg = '<svg xmlns="http://www.w3.org/2000/svg" width="320" height="180">' +
    '<rect width="320" height="180" fill="#28789e"/>' +
    `<text x="12" y="90" fill="white" font-size="20">${fixture.id}</text>`;
  const end = "--></svg>";
  // ASCII commentはdecode後の画素数を増やさず、実際のHTTP/Blob内容bytes予算を超える。
  return svg + "<!--" + "x".repeat(fixture.bytes - svg.length - 4 - end.length) + end;
}
function imageEntries(id: string, suffix: string): SessionSnapshotEntry[] {
  const attachment: SessionToolAttachment = {
    attachment_id: id,
    media_type: "image/svg+xml",
    byte_len: [...fixtures, cancelled].find((fixture) => fixture.id === id)!.bytes,
  };
  return [{
    kind: "tool_call",
    entry_id: `call-${suffix}`,
    timestamp: 7,
    provenance: "model_output",
    call_id: suffix,
    name: "ViewImage",
    arguments: JSON.stringify({ path: `${id}.svg` }),
  }, {
    kind: "tool_result",
    entry_id: `result-${suffix}`,
    timestamp: 7,
    provenance: "tool_output",
    call_id: suffix,
    summary: id,
    content: id,
    is_error: false,
    attachments: [attachment],
  }];
}
const entries: SessionSnapshotEntry[] = [{
  kind: "message",
  entry_id: "user-7",
  timestamp: 7,
  provenance: "human_input",
  role: "user",
  content: [{ kind: "text", text: "Image cache fixture: 40 small and 20 large distinct images" }],
}];
for (const [index, fixture] of fixtures.entries()) {
  entries.push(...imageEntries(fixture.id, fixture.id));
  // 別のtool-resultから同じ画像を同時表示する。attachmentsのkey重複にはしない。
  if (index === 0) entries.push(...imageEntries(fixture.id, "duplicate-first"));
  entries.push({
    kind: "message",
    entry_id: `spacer-${index}`,
    timestamp: 7,
    provenance: "model_output",
    role: "assistant",
    content: [{
      kind: "text",
      text: Array.from(
        { length: 12 },
        (_, n) => `Image ${index + 1}, retained conversation paragraph ${n + 1}.`,
      ).join("\n\n"),
    }],
  });
}
entries.push(...imageEntries(cancelled.id, cancelled.id));
entries.push({
  kind: "message",
  entry_id: "cache-end",
  timestamp: 7,
  provenance: "model_output",
  role: "assistant",
  content: [{ kind: "text", text: "Image cache fixture end" }],
});
const turn: SessionConversationTurn = { turn_id: "user-7", entries };

type ProbeSnapshot = {
  created: number;
  createdBytes: number;
  revoked: number;
  revokedBytes: number;
  activeCount: number;
  activeBytes: number;
  fetchedBlobs: number;
  liveBlobCount: number;
  liveBlobBytes: number;
  liveBlobPaths: string[];
  fetches: { path: string; hasSignal: boolean; aborted: boolean; settled: boolean }[];
  events: { operation: string; bytes: number; at: number }[];
};
declare global {
  interface Window {
    imageCacheProbe: { snapshot(): ProbeSnapshot };
  }
}
async function installProbe(page: Page) {
  await page.addInitScript(({ prefix }) => {
    // WeakRefだけを保持し、観測自体でBlobを生存させない。CDP GC後、全componentを破棄した
    // Overviewでのlive値をcache保持の証拠にする。ObjectURL/native backing store/RSSとは別。
    const blobs: { ref: WeakRef<Blob>; bytes: number; path: string }[] = [];
    const urls = new Map<string, number>();
    const events: ProbeSnapshot["events"] = [];
    const fetches: ProbeSnapshot["fetches"] = [];
    let created = 0, revoked = 0, createdBytes = 0, revokedBytes = 0;
    const originalBlob = Response.prototype.blob;
    Response.prototype.blob = async function () {
      const blob = await originalBlob.call(this);
      const path = new URL(this.url, location.href).pathname;
      if (path.startsWith(prefix)) blobs.push({ ref: new WeakRef(blob), bytes: blob.size, path });
      return blob;
    };
    const originalFetch = window.fetch;
    window.fetch = function (input, init) {
      const request = input instanceof Request ? input : null;
      const path = new URL(request?.url ?? String(input), location.href).pathname;
      if (!path.startsWith(prefix)) return originalFetch.call(this, input, init);
      const signal = init?.signal ?? request?.signal;
      const record = {
        path,
        hasSignal: Boolean(signal),
        aborted: signal?.aborted ?? false,
        settled: false,
      };
      fetches.push(record);
      signal?.addEventListener("abort", () => record.aborted = true, { once: true });
      return originalFetch.call(this, input, init).finally(() => record.settled = true);
    };
    const create = URL.createObjectURL.bind(URL);
    const revoke = URL.revokeObjectURL.bind(URL);
    URL.createObjectURL = (blob) => {
      const url = create(blob);
      const bytes = blob instanceof Blob ? blob.size : 0;
      urls.set(url, bytes);
      created++;
      createdBytes += bytes;
      events.push({ operation: "create", bytes, at: performance.now() });
      return url;
    };
    URL.revokeObjectURL = (url) => {
      const bytes = urls.get(url);
      if (bytes !== undefined) {
        revoked++;
        revokedBytes += bytes;
        urls.delete(url);
        events.push({ operation: "revoke", bytes, at: performance.now() });
      }
      revoke(url);
    };
    window.imageCacheProbe = {
      snapshot() {
        const live = blobs.filter((blob) => blob.ref.deref() !== undefined);
        return {
          created,
          revoked,
          createdBytes,
          revokedBytes,
          activeCount: urls.size,
          activeBytes: [...urls.values()].reduce((sum, bytes) => sum + bytes, 0),
          fetchedBlobs: blobs.length,
          liveBlobCount: live.length,
          liveBlobBytes: live.reduce((sum, blob) => sum + blob.bytes, 0),
          liveBlobPaths: live.map((blob) => blob.path),
          fetches: fetches.map((fetch) => ({ ...fetch })),
          events: [...events],
        };
      },
    };
  }, { prefix: attachmentPrefix });
}

async function paint(page: Page) {
  await page.evaluate(async () => {
    for (let i = 0; i < 3; i++) {
      await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
    }
  });
}
const attachment = (page: Page, id: string) => page.locator(`[data-attachment-id="${id}"]`);
async function scrollTo(page: Page, id: string) {
  await attachment(page, id).first().evaluate((element) => {
    const root = element.closest(".console-scroll")!;
    root.scrollTop += element.getBoundingClientRect().top - root.getBoundingClientRect().top - 40;
  });
  await paint(page);
}
async function decoded(page: Page, id: string, expected = 1) {
  await page.waitForFunction(({ id, expected }) => {
    const images = [
      ...document.querySelectorAll<HTMLImageElement>(`[data-attachment-id="${id}"] img.thumbnail`),
    ];
    return images.length === expected &&
      images.every((img) => img.complete && img.naturalWidth === 320 && img.naturalHeight === 180);
  }, { id, expected });
}
async function mode(page: Page, overview: boolean) {
  const toggle = page.getByRole("switch", { name: "Overview", exact: true });
  if (await toggle.getAttribute("aria-checked") !== String(overview)) await toggle.click();
  await page.waitForFunction((overview) => {
    const toggle = document.querySelector('[role="switch"][aria-checked]');
    return toggle?.getAttribute("aria-checked") === String(overview);
  }, overview);
  await paint(page);
}

async function installHistory(page: Page) {
  const requests: { path: string; status?: number; failure?: string }[] = [];
  const requestIndices = new Map<import("playwright").Request, number>();
  const errors: string[] = [];
  const inventoryAborts: string[] = [];
  const slow = Promise.withResolvers<void>();
  let slowStarted = false;
  let slowFinished = false;
  let documentStatus: number | null = null;
  let inventoryFinished = 0;
  page.on("request", (request) => {
    const path = new URL(request.url()).pathname;
    if (path.startsWith(attachmentPrefix)) {
      requestIndices.set(request, requests.length);
      requests.push({ path });
    }
  });
  page.on("response", (response) => {
    const request = response.request();
    const index = requestIndices.get(request);
    if (index !== undefined) requests[index].status = response.status();
    if (request.isNavigationRequest() && response.frame() === page.mainFrame()) {
      documentStatus = response.status();
    }
    if (response.status() >= 400) errors.push(`${response.status()} ${response.url()}`);
  });
  page.on("requestfinished", (request) => {
    if (new URL(request.url()).pathname === "/api/w/console-history-review/workers") {
      inventoryFinished++;
    }
  });
  page.on("requestfailed", (request) => {
    const index = requestIndices.get(request);
    const error = request.failure()?.errorText ?? "unknown";
    if (index !== undefined) requests[index].failure = error;
    if (
      new URL(request.url()).pathname === "/api/w/console-history-review/workers" &&
      error === "net::ERR_ABORTED"
    ) {
      inventoryAborts.push(error);
    } else if (
      new URL(request.url()).pathname !== attachmentPrefix + cancelled.id ||
      error !== "net::ERR_ABORTED"
    ) {
      errors.push(`${request.url()}: ${error}`);
    }
  });
  page.on("pageerror", (error) => errors.push(String(error)));
  page.on("console", (message) => {
    if (message.type() === "error") errors.push(message.text());
  });
  await page.route(`**${attachmentPrefix}*`, async (route) => {
    const id = new URL(route.request().url()).pathname.slice(attachmentPrefix.length);
    const fixture = [...fixtures, cancelled].find((fixture) => fixture.id === id);
    assert(fixture, `Unknown fixture image ${id}`);
    if (id === cancelled.id) {
      slowStarted = true;
      await slow.promise;
    }
    try {
      await route.fulfill({ status: 200, contentType: "image/svg+xml", body: imageBody(fixture) });
    } finally {
      if (id === cancelled.id) slowFinished = true;
    }
  });
  await page.route("**/session/history*", async (route) => {
    const response = await route.fetch({ timeout: 5_000 });
    const body: { availability: string; page: SessionHistoryPage } = await response.json();
    assertEquals(body.availability, "page");
    body.page.turns = [turn];
    body.page.has_more = false;
    body.page.next_cursor = null;
    await route.fulfill({ response, json: body });
  });
  // snapshotにも同じturnを置き、履歴との重複で画像が二重になるfixtureを作らない。
  await page.route("**/workers/worker-a/session", async (route) => {
    const response = await route.fetch({ timeout: 5_000 });
    const body = await response.json();
    body.snapshot.entries = entries;
    await route.fulfill({ response, json: body });
  });
  return {
    requests,
    errors,
    inventoryAborts,
    releaseSlow: () => slow.resolve(),
    slowStarted: () => slowStarted,
    slowFinished: () => slowFinished,
    documentStatus: () => documentStatus,
    inventoryFinished: () => inventoryFinished,
    count: (id: string) =>
      requests.filter((request) => request.path === attachmentPrefix + id).length,
  };
}
type State = Awaited<ReturnType<typeof installHistory>>;
async function until(condition: () => boolean, message: string) {
  const deadline = performance.now() + 5_000;
  while (!condition()) {
    assert(performance.now() < deadline, message);
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
}
async function capture(page: Page, cdp: CDPSession, state: State, name: string) {
  await paint(page);
  // 前のsnapshotでderefしたtargetのkeep-alive jobを跨いでから明示GCする。
  await cdp.send("HeapProfiler.collectGarbage");
  const probe = await page.evaluate(() => window.imageCacheProbe.snapshot());
  const screenshot = `${output}${name}.png`;
  await page.screenshot({ path: screenshot });
  const hash = await crypto.subtle.digest("SHA-256", await Deno.readFile(screenshot));
  const dom = await page.evaluate(() => ({
    route: location.pathname,
    viewport: { width: innerWidth, height: innerHeight },
    theme: matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light",
    overview: document.querySelector('[role="switch"][aria-checked]')?.getAttribute("aria-checked"),
    pageOverflow: document.documentElement.scrollWidth > innerWidth,
    consoleWidth: document.querySelector(".console-scroll")?.clientWidth,
    images: [...document.querySelectorAll<HTMLImageElement>(".console-attachment img.thumbnail")]
      .map((image) => ({
        id: image.closest("[data-attachment-id]")?.getAttribute("data-attachment-id"),
        complete: image.complete,
        width: image.naturalWidth,
        height: image.naturalHeight,
      })),
    alerts: [...document.querySelectorAll('[role="alert"]')].map((node) => node.textContent),
    dialogs: [...document.querySelectorAll<HTMLDialogElement>("dialog[open]")].map((dialog) => ({
      label: dialog.getAttribute("aria-label"),
      width: dialog.clientWidth,
      height: dialog.clientHeight,
    })),
  }));
  const accessibility = await page.locator("body").ariaSnapshot();
  await Deno.writeTextFile(
    `${output}${name}.review-context.json`,
    JSON.stringify(
      {
        ...dom,
        phase,
        staticRoot,
        screenshot,
        sha256: [...new Uint8Array(hash)].map((byte) => byte.toString(16).padStart(2, "0")).join(
          "",
        ),
        documentStatus: state.documentStatus(),
        errors: state.errors,
        inventoryAborts: state.inventoryAborts,
        inventoryFinished: state.inventoryFinished(),
        requests: state.requests,
        probe,
        accessibility: accessibility.slice(0, 30_000),
        accessibilityTruncated: accessibility.length > 30_000,
        boundary:
          "production static Console; synthetic loopback API; no real Backend authorization",
        memoryBoundary:
          "WeakRef JS Blob wrappers after CDP GC, not native bytes or allocator/RSS; active URL bytes are separate",
      },
      null,
      2,
    ),
  );
  assertEquals(dom.pageOverflow, false, "page must not overflow");
  assertEquals(state.errors, [], "unexpected browser errors");
  return probe;
}

async function scenario(
  browser: Browser,
  base: string,
  width: number,
  colorScheme: "light" | "dark",
) {
  const context = await browser.newContext({
    viewport: { width, height: 900 },
    colorScheme,
    reducedMotion: "reduce",
  });
  const page = await context.newPage();
  page.setDefaultTimeout(10_000);
  page.setDefaultNavigationTimeout(10_000);
  const state = await installHistory(page);
  await installProbe(page);
  const cdp = await context.newCDPSession(page);
  await cdp.send("HeapProfiler.enable");
  const prefix = `${colorScheme}-${width}`;
  const checkpoints: { name: string; probe: ProbeSnapshot }[] = [];
  async function snap(name: string) {
    const probe = await capture(page, cdp, state, `${prefix}-${name}`);
    checkpoints.push({ name, probe });
    return probe;
  }
  try {
    await page.goto(`${base}${consolePath}`);
    await page.getByText("Image cache fixture end", { exact: true }).waitFor();
    await until(() => state.inventoryFinished() > 0, "replacement inventory must finish");
    assert(
      state.inventoryAborts.length <= 1,
      "at most initial subscription inventory supersession",
    );
    assertEquals(state.documentStatus(), 200);
    assertEquals(
      await page.getByRole("switch", { name: "Overview", exact: true }).getAttribute(
        "aria-checked",
      ),
      "true",
    );
    assertEquals(state.requests.length, 0, "Overview must not fetch images");
    assertEquals((await snap("overview-initial")).activeCount, 0);
    await mode(page, false);
    await scrollTo(page, fixtures[0].id);
    await decoded(page, fixtures[0].id, 2);
    assertEquals(state.count(fixtures[0].id), 1, "two visible consumers share one HTTP fetch");
    assertEquals(await attachment(page, fixtures[0].id).locator("img.thumbnail").count(), 2);
    const duplicate = await snap("duplicate-visible");
    assert(duplicate.activeCount >= 2, "each component owns an ObjectURL");
    await mode(page, true);
    assertEquals(
      (await snap("duplicate-destroyed")).activeCount,
      0,
      "Overview revokes component URLs",
    );
    await mode(page, false);
    await scrollTo(page, fixtures[0].id);
    await decoded(page, fixtures[0].id, 2);
    assertEquals(state.count(fixtures[0].id), 1, "recent image is reused across remount");
    for (const [index, fixture] of fixtures.entries()) {
      await scrollTo(page, fixture.id);
      await decoded(page, fixture.id, index === 0 ? 2 : 1);
      if (index === 39) await snap("entry-budget-active");
    }
    const active = await snap("byte-budget-active");
    assert(
      active.createdBytes > budgets.bytes,
      "actual image Blob content must exceed byte budget",
    );
    assert(active.activeCount > budgets.entries, "live display ObjectURLs are not cache entries");
    const firstRequests = state.count(fixtures[0].id);
    await scrollTo(page, fixtures[0].id);
    await decoded(page, fixtures[0].id, 2);
    assertEquals(
      state.count(fixtures[0].id),
      firstRequests,
      "eviction must not invalidate mounted image URLs",
    );
    await snap("evicted-still-displayed");
    // previewはdesktop/768/mobileで同じ画像・操作。CSS fixtureや代替shellを使わない。
    const trigger = attachment(page, fixtures[0].id).first().getByRole("button", {
      name: "Enlarge tool output image",
    });
    await trigger.click();
    const dialog = page.getByRole("dialog", { name: "Image preview", exact: true });
    await dialog.waitFor();
    await page.waitForFunction(() => {
      const img = document.querySelector<HTMLImageElement>("dialog[open] img.image-preview-full");
      return img?.complete && img.naturalWidth === 320;
    });
    await snap("preview");
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    assertEquals(
      await trigger.evaluate((element) => element === document.activeElement),
      true,
      "preview returns focus",
    );
    // 最後の通常画像をviewportに戻してから全componentを破棄する。
    await scrollTo(page, fixtures.at(-1)!.id);
    await mode(page, true);
    const detached = await snap("all-destroyed");
    assertEquals(detached.activeCount, 0);
    assertEquals(detached.activeBytes, 0);
    assertEquals(detached.created, detached.revoked, "all created component URLs must be revoked");
    if (phase === "after") {
      assert(
        detached.liveBlobCount <= budgets.entries,
        "detached JS Blob retention must fit entry budget",
      );
      assert(
        detached.liveBlobBytes <= budgets.bytes,
        "detached JS Blob retention must fit byte budget",
      );
    } else {
      assert(
        detached.liveBlobCount > budgets.entries,
        "baseline must reproduce unbounded retention",
      );
      assert(
        detached.liveBlobBytes > budgets.bytes,
        "baseline must reproduce over-budget content bytes",
      );
    }
    const recent = fixtures.at(-1)!.id;
    const recentRequests = state.count(recent);
    await mode(page, false);
    await scrollTo(page, recent);
    await decoded(page, recent);
    assertEquals(state.count(recent), recentRequests, "recent image survives useful cache reuse");
    await scrollTo(page, fixtures[0].id);
    await decoded(page, fixtures[0].id, 2);
    assertEquals(
      state.count(fixtures[0].id),
      firstRequests + (phase === "after" ? 1 : 0),
      "old evicted image is re-fetched once for both consumers",
    );
    await snap("old-image-remounted");
    await scrollTo(page, cancelled.id);
    await until(state.slowStarted, "controlled pending image request must start");
    await mode(page, true);
    state.releaseSlow();
    await until(state.slowFinished, "pending fixture response must settle");
    await page.waitForFunction(() =>
      window.imageCacheProbe.snapshot().fetches.every((fetch) => fetch.settled)
    );
    const interrupted = await snap("pending-destroyed");
    assertEquals(interrupted.activeCount, 0, "late completion must not create detached ObjectURLs");
    if (phase === "after") {
      const slowFetches = interrupted.fetches.filter((fetch) => fetch.path.endsWith(cancelled.id));
      assert(
        slowFetches.length > 0 && slowFetches.every((fetch) => fetch.hasSignal && fetch.aborted),
        "destroyed last consumer aborts pending fetch",
      );
      assert(
        !interrupted.liveBlobPaths.includes(attachmentPrefix + cancelled.id),
        "aborted late response is not cached",
      );
    }
    if (idleMs > 0) {
      await new Promise((resolve) => setTimeout(resolve, idleMs));
      const idle = await snap("idle");
      if (phase === "after" && idleMs > budgets.idleMs) {
        assertEquals(
          idle.liveBlobCount,
          0,
          "idle timer releases cached Blob wrappers without another load",
        );
      }
    }
  } catch (error) {
    // 失敗時にも同じ診断を残す。元のassertionを診断失敗で隠さない。
    await snap("failure").catch(() => undefined);
    throw error;
  } finally {
    state.releaseSlow();
    await Deno.writeTextFile(
      `${output}${prefix}-timeline.json`,
      JSON.stringify(
        {
          phase,
          width,
          colorScheme,
          budgets,
          idleMs,
          idleExecuted: idleMs > 0,
          fixture: {
            distinct: fixtures.length,
            totalBytes: fixtures.reduce((sum, fixture) => sum + fixture.bytes, 0),
          },
          checkpoints,
          requests: state.requests,
          errors: state.errors,
        },
        null,
        2,
      ),
    );
    await context.close();
  }
}

Deno.test("Console image cache bounds detached Blob retention while preserving display, dedup and preview", async () => {
  await Deno.stat(`${staticRoot}/index.html`);
  await Deno.mkdir(output, { recursive: true });
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = (listener.addr as Deno.NetAddr).port;
  listener.close();
  const base = `http://127.0.0.1:${port}`;
  const processes = await startOwnedProcesses(
    [{
      id: "console-image-cache",
      command: Deno.execPath(),
      args: ["run", "--allow-net", "--allow-read", fixtureServer, String(port), staticRoot],
      readyUrl: `${base}/health`,
      readyTimeoutMs: 5_000,
    }],
    fixtureServer,
    `${output}logs`,
    [],
  );
  let browser: Browser | undefined;
  try {
    browser = await chromium.launch({
      headless: true,
      timeout: 10_000,
      executablePath: options.get("browser-executable"),
    });
    await Deno.writeTextFile(
      `${output}environment.json`,
      JSON.stringify(
        {
          phase,
          staticRoot,
          browser: browser.version(),
          deno: Deno.version,
          args: Deno.args,
          boundary: "caller-supplied fixed static build; build not launched",
        },
        null,
        2,
      ),
    );
    for (const [width, theme] of [[1440, "light"], [768, "light"], [390, "dark"]] as const) {
      await scenario(browser, base, width, theme);
    }
  } finally {
    try {
      await browser?.close();
    } finally {
      assertEquals(await stopOwnedProcesses(processes), [], "owned fixture cleanup");
    }
  }
});
