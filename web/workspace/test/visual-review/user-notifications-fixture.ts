// 本番shellのHTTP/WS境界だけをsynthetic dataへ置換する。保存・認可は別の
// Backend試験が所有し、製品CSSや入場判定を撮影用に置き換えない。
const port = Number(Deno.args[0]), upstream = Deno.args[1];
type Item = {
  id: string;
  at: string;
  read_at: string | null;
  target: { kind: string; ticket_ref: string; event_ref: string };
};
let items: Item[] = [];
let changes: string[] = [];
let failed = false;
let hold: Promise<void> | null = null;
let release: (() => void) | null = null;
let socketBarrier: Promise<void> | null = null;
let resumeSockets: (() => void) | null = null;
const sockets = new Map<WebSocket, Set<string>>();
function add(count: number) {
  for (let n = 0; n < count; ++n) {
    const id = String(items.length + 1);
    items.push({
      id,
      at: new Date(Date.UTC(2026, 11, 13, 12, 0, items.length)).toISOString(),
      read_at: null,
      target: {
        kind: "ticket_post",
        ticket_ref: "T-900",
        event_ref: "discussion-rin",
      },
    });
    changes.push(id);
  }
}
function invalidate() {
  for (const [socket, ids] of sockets) {
    for (const id of ids) {
      if (socket.readyState === WebSocket.OPEN) {
        socket.send(
          JSON.stringify({
            protocol_version: 2,
            frame: "event",
            message: {
              event: "event",
              data: {
                subscription_id: id,
                payload: { event: "user_notifications_changed" },
              },
            },
          }),
        );
      }
    }
  }
}
add(3);
Deno.serve({ hostname: "127.0.0.1", port }, async (request) => {
  const url = new URL(request.url);
  if (url.pathname === "/notification-control") {
    const command = await request.json();
    if (command.reset) {
      release?.();
      hold = null;
      release = null;
      items = [];
      changes = [];
      failed = false;
      add(3);
    }
    if (command.hold === true && !hold) {
      hold = new Promise((resolve) => {
        release = resolve;
      });
    }
    if (command.hold === false) {
      release?.();
      hold = null;
      release = null;
    }
    if (command.resumeSockets) {
      resumeSockets?.();
      socketBarrier = null;
      resumeSockets = null;
    }
    if (command.disconnect) {
      socketBarrier = new Promise((resolve) => {
        resumeSockets = resolve;
      });
      for (const socket of sockets.keys()) {
        socket.close(1012, "Synthetic restart");
      }
    }
    if (command.add) add(command.add);
    if (typeof command.failed === "boolean") failed = command.failed;
    if (command.empty) {
      items = [];
      changes = [];
    }
    if (!command.disconnect && !command.quiet) invalidate();
    return Response.json({ ok: true });
  }
  if (
    url.pathname.endsWith("/protocol/ws") &&
    request.headers.get("upgrade") === "websocket"
  ) {
    const { socket, response } = Deno.upgradeWebSocket(request);
    const ids = new Set<string>();
    sockets.set(socket, ids);
    let sequence = 0;
    socket.onclose = () => sockets.delete(socket);
    socket.onmessage = async (event) => {
      const frame = JSON.parse(String(event.data));
      if (frame.message?.method === "subscribe_events") {
        const selector = frame.message.params.selector,
          id = `notifications-fixture-${++sequence}`;
        if (selector.topic === "user_notifications") {
          await socketBarrier;
          if (socket.readyState !== WebSocket.OPEN) return;
          ids.add(id);
        }
        socket.send(JSON.stringify({
          protocol_version: 2,
          frame: "response",
          message: {
            result: "subscribed",
            payload: {
              request_id: frame.message.params.request_id,
              subscription_id: id,
              selector,
              snapshot: selector.topic === "user_notifications"
                ? { topic: "user_notifications" }
                : { topic: "workers", data: { workers: [] } },
            },
          },
        }));
      }
    };
    return response;
  }
  if (url.pathname.endsWith("/user-notifications")) {
    await hold;
    if (failed) {
      return Response.json({ message: "Synthetic unavailable" }, {
        status: 503,
      });
    }
    const after = url.searchParams.get("after"),
      cursor = url.searchParams.get("cursor");
    const offset = Number(after ?? cursor ?? 0),
      limit = Number(url.searchParams.get("limit") ?? 20);
    if (after !== null) {
      const selected = changes.slice(offset, offset + limit);
      const next = offset + selected.length < changes.length
        ? String(offset + selected.length)
        : null;
      return Response.json({
        workspace_id: "tickets",
        items: selected.map((id) => items.find((item) => item.id === id))
          .filter(Boolean),
        removed_ids: [],
        next_cursor: next,
        sync_cursor: String(next ?? changes.length),
      });
    }
    const sorted = [...items].reverse(),
      selected = sorted.slice(offset, offset + limit);
    return Response.json({
      workspace_id: "tickets",
      items: selected,
      removed_ids: [],
      next_cursor: offset + selected.length < sorted.length
        ? String(offset + selected.length)
        : null,
      sync_cursor: String(changes.length),
    });
  }
  const match = url.pathname.match(/\/user-notifications\/([^/]+)\/read$/);
  if (match && request.method === "POST") {
    const item = items.find((item) => item.id === decodeURIComponent(match[1]));
    if (!item) return new Response(null, { status: 404 });
    if (!item.read_at) {
      item.read_at = "2026-12-13T13:00:00Z";
      changes.push(item.id);
      invalidate();
    }
    return Response.json(item);
  }
  return fetch(new URL(url.pathname + url.search, upstream), {
    method: request.method,
    headers: request.headers,
    body: ["GET", "HEAD"].includes(request.method)
      ? undefined
      : await request.arrayBuffer(),
    redirect: "manual",
  });
});
