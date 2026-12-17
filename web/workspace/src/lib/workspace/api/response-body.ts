export class ResponseByteLimitError extends Error {
  constructor(readonly discardFailed = false) {
    super("Response exceeds its byte limit");
  }
}
export class ResponseTextDecodeError extends Error {
  constructor() {
    super("Response is not valid UTF-8");
  }
}
export class ResponseReadTimeout extends Error {
  constructor(readonly discardFailed: boolean) {
    super("Response body timed out");
  }
}

// Cleanup is secondary: a rejected or stalled cancel must not mask the limit.
export async function discardBody(
  body: { cancel(): Promise<void> } | null,
): Promise<boolean> {
  if (!body) return true;
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      body.cancel().then(() => true),
      new Promise<boolean>((resolve) => {
        timer = setTimeout(() => resolve(false), 1000);
      }),
    ]);
  } catch {
    return false;
  } finally {
    clearTimeout(timer);
  }
}

export async function readBoundedJson(
  response: Response,
  maxBytes: number,
): Promise<unknown> {
  return JSON.parse(await readBoundedText(response, maxBytes)) as unknown;
}

export async function readBoundedText(
  response: Response,
  maxBytes: number,
  timeoutMs?: number,
): Promise<string> {
  const contentLength = response.headers.get("content-length");
  if (contentLength !== null) {
    const parsedLength = Number(contentLength);
    if (Number.isFinite(parsedLength) && parsedLength > maxBytes) {
      throw new ResponseByteLimitError(!await discardBody(response.body));
    }
  }

  const reader = response.body?.getReader();
  if (!reader) {
    throw new Error("response body is unavailable");
  }
  const chunks: Uint8Array[] = [];
  let totalBytes = 0;
  // Apply one deadline to the entire error body, not one per chunk. Cancelling
  // the reader wakes its pending read; do not parse a prefix as a full body.
  let timer: ReturnType<typeof setTimeout> | undefined;
  let discard: Promise<boolean> | undefined;
  if (timeoutMs !== undefined) {
    timer = setTimeout(() => {
      discard = discardBody(reader);
    }, timeoutMs);
  }
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (discard) throw new ResponseReadTimeout(!await discard);
      if (done) break;
      totalBytes += value.byteLength;
      if (totalBytes > maxBytes) {
        throw new ResponseByteLimitError(!await discardBody(reader));
      }
      if (value.byteLength) chunks.push(value);
    }
  } finally {
    clearTimeout(timer);
    reader.releaseLock();
  }

  const bytes = new Uint8Array(totalBytes);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    throw new ResponseTextDecodeError();
  }
}
