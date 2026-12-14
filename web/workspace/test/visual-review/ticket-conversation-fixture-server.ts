// 共有Ticket fixtureの認証・通知をAPI境界で更新する。
// 製品shell/CSS・認可処理には手を加えず、実Backend/Worker実行の証拠にはしない。
const port = Number(Deno.args[0]);
const upstream = Deno.args[1];
if (!Number.isInteger(port) || !upstream) {
  throw new Error("usage: server <port> <upstream>");
}
Deno.serve({ hostname: "127.0.0.1", port }, async (request) => {
  const url = new URL(request.url);
  if (
    url.pathname.endsWith("/protocol/ws") &&
    request.headers.get("upgrade") === "websocket"
  ) {
    const { socket, response } = Deno.upgradeWebSocket(request);
    socket.onmessage = (event) => {
      const frame = JSON.parse(String(event.data));
      if (frame?.message?.method === "subscribe_events") {
        socket.send(JSON.stringify({
          protocol_version: 2,
          frame: "response",
          message: {
            result: "subscribed",
            payload: {
              request_id: frame.message.params.request_id,
              subscription_id: `fixture-${frame.message.params.selector.topic}`,
              selector: frame.message.params.selector,
              snapshot: frame.message.params.selector.topic === "user_notifications"
                ? { topic: "user_notifications" }
                : { topic: "workers", data: { workers: [] } },
            },
          },
        }));
      }
    };
    return response;
  }
  if (url.pathname === "/api/auth/whoami") {
    return Response.json({
      authentication_reference: "fixture-authentication",
      session: { kind: "authenticated", expires_at: "2099-01-01T00:00:00Z" },
      actor: {
        user_id: "fixture-user",
        account_id: "fixture-member",
        handle: "mika",
        display_name: "Mika",
        auth_method: "browser_session",
      },
    });
  }
  if (url.pathname === "/api/hosting/access") {
    return Response.json({ is_admin: false });
  }
  if (url.pathname === "/api/w/tickets/user-notifications") {
    return Response.json({
      workspace_id: "tickets", items: [], removed_ids: [],
      next_cursor: null, sync_cursor: "0",
    });
  }
  const response = await fetch(new URL(url.pathname + url.search, upstream), {
    method: request.method,
    headers: request.headers,
    body: request.method === "GET" || request.method === "HEAD"
      ? undefined
      : await request.arrayBuffer(),
    redirect: "manual",
  });
  if (url.pathname.endsWith("/workspace") && response.ok) {
    const value = await response.json();
    value.permissions.delete_subjects = false;
    return Response.json(value);
  }
  return response;
});
