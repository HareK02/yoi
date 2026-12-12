export type ConsoleAttachmentFetchErrorKind =
  | "missing"
  | "expired"
  | "unauthorized"
  | "network"
  | "failed";

export class ConsoleAttachmentFetchError extends Error {
  constructor(
    public readonly kind: ConsoleAttachmentFetchErrorKind,
    message: string,
  ) {
    super(message);
    this.name = "ConsoleAttachmentFetchError";
  }
}

// ViewImageは最大10 MiB。数枚の大画像と小画像の往復を再利用しつつ、
// Server→Runtime→Session原本の再読取りを抑える。decoded pixel/RSSの上限ではない。
export const CONSOLE_ATTACHMENT_CACHE_LIMITS = {
  entries: 32,
  bytes: 32 * 1024 * 1024,
  idleMs: 2 * 60 * 1000,
} as const;

type Cached = { blob: Blob; expires: number };
type Pending = {
  controller: AbortController;
  promise: Promise<Blob>;
  consumers: number;
};

// 完全URLにはWorkspace/Runtime/Worker/Sessionが含まれる。attachment IDだけで
// 共有しない。cacheは表示の所有者ではなく、ObjectURLを作成・revokeしない。
const successful = new Map<string, Cached>();
const inFlight = new Map<string, Pending>();
let retainedBytes = 0;
let expiryTimer: ReturnType<typeof setTimeout> | undefined;

function remove(url: string): void {
  const cached = successful.get(url);
  if (!cached) return;
  retainedBytes -= cached.blob.size;
  successful.delete(url);
}

function expire(): void {
  const now = Date.now();
  for (const [url, cached] of successful) {
    if (cached.expires <= now) remove(url);
  }
}

function scheduleExpiry(): void {
  clearTimeout(expiryTimer);
  expiryTimer = undefined;
  const oldest = successful.values().next().value;
  if (!oldest) return;
  expiryTimer = setTimeout(() => {
    expire();
    scheduleExpiry();
  }, Math.max(0, oldest.expires - Date.now()));
}

function remember(url: string, blob: Blob): void {
  expire();
  if (blob.size > CONSOLE_ATTACHMENT_CACHE_LIMITS.bytes) return;
  remove(url);
  successful.set(url, {
    blob,
    expires: Date.now() + CONSOLE_ATTACHMENT_CACHE_LIMITS.idleMs,
  });
  retainedBytes += blob.size;
  while (
    successful.size > CONSOLE_ATTACHMENT_CACHE_LIMITS.entries ||
    retainedBytes > CONSOLE_ATTACHMENT_CACHE_LIMITS.bytes
  ) {
    remove(successful.keys().next().value!);
  }
  scheduleExpiry();
}

function aborted(): DOMException {
  return new DOMException("Image request was cancelled", "AbortError");
}

async function fetchBlob(
  url: string,
  fetcher: typeof fetch,
  signal: AbortSignal,
): Promise<Blob> {
  try {
    const response = await fetcher(url, { credentials: "same-origin", signal });
    if (!response.ok) {
      const kind: ConsoleAttachmentFetchErrorKind = response.status === 404
        ? "missing"
        : response.status === 410
        ? "expired"
        : response.status === 401 || response.status === 403
        ? "unauthorized"
        : "failed";
      throw new ConsoleAttachmentFetchError(kind, `HTTP ${response.status}`);
    }
    return await response.blob();
  } catch (error) {
    if (signal.aborted) throw aborted();
    if (error instanceof ConsoleAttachmentFetchError) throw error;
    throw new ConsoleAttachmentFetchError(
      "network",
      error instanceof Error ? error.message : "Network request failed",
    );
  }
}

export function loadConsoleAttachment(
  url: string,
  { fetcher = fetch, signal }: {
    fetcher?: typeof fetch;
    signal?: AbortSignal;
  } = {},
): Promise<Blob> {
  if (signal?.aborted) return Promise.reject(aborted());
  expire();
  const cached = successful.get(url);
  if (cached) {
    successful.delete(url);
    cached.expires = Date.now() + CONSOLE_ATTACHMENT_CACHE_LIMITS.idleMs;
    successful.set(url, cached);
    scheduleExpiry();
    return Promise.resolve(cached.blob);
  }
  let pending = inFlight.get(url);
  if (!pending) {
    const controller = new AbortController();
    // Promiseの完了だけでなく、まだこのURLの現要求であることを確認する。
    // clear/最後のconsumer取消後の古い応答は再格納も新要求の削除もしない。
    const request: Pending = {
      controller,
      consumers: 0,
      promise: fetchBlob(url, fetcher, controller.signal).then((blob) => {
        if (inFlight.get(url) === request && !controller.signal.aborted) {
          remember(url, blob);
        }
        return blob;
      }).finally(() => {
        if (inFlight.get(url) === request) inFlight.delete(url);
      }),
    };
    inFlight.set(url, request);
    pending = request;
  }
  const request = pending;
  request.consumers += 1;
  return new Promise<Blob>((resolve, reject) => {
    let finished = false;
    const finish = (blob?: Blob, error?: unknown) => {
      if (finished) return;
      finished = true;
      signal?.removeEventListener("abort", cancel);
      request.controller.signal.removeEventListener("abort", cancel);
      request.consumers -= 1;
      if (request.consumers === 0 && inFlight.get(url) === request) {
        inFlight.delete(url);
        request.controller.abort();
      }
      if (blob) resolve(blob);
      else reject(error);
    };
    const cancel = () => finish(undefined, aborted());
    signal?.addEventListener("abort", cancel, { once: true });
    request.controller.signal.addEventListener("abort", cancel, { once: true });
    request.promise.then(
      (blob) => finish(blob),
      (error) => finish(undefined, error),
    );
  });
}

export function consoleAttachmentCacheSnapshot(): {
  entries: number;
  bytes: number;
  inFlight: number;
} {
  expire();
  return {
    entries: successful.size,
    bytes: retainedBytes,
    inFlight: inFlight.size,
  };
}

export function clearConsoleAttachmentCache(): void {
  successful.clear();
  retainedBytes = 0;
  clearTimeout(expiryTimer);
  expiryTimer = undefined;
  const pending = [...inFlight.values()];
  inFlight.clear();
  for (const request of pending) request.controller.abort();
}
