import type { WorkspaceMultiplexer } from "../multiplexer.ts";
import type { ConsoleDisplayState } from "./console-display-state.ts";
import type { ConsoleEventInput, WorkerTarget } from "./model.ts";

let nextStreamId = 0;

/** Read-only selected Session stream; discovery and root control stay on the parent. */
export function subscribeInternalConsole(
  multiplexer: WorkspaceMultiplexer,
  target: WorkerTarget,
  sessionId: string,
  listener: {
    onEvents(events: ConsoleEventInput[]): void;
    onState(state: ConsoleDisplayState): void;
  },
): () => void {
  const streamId = ++nextStreamId;
  let closed = false;
  let hadSnapshot = false;
  let awaitingSnapshot = true;
  let sequence = 0;
  function unavailable(reason: string) {
    if (closed) return;
    awaitingSnapshot = true;
    listener.onState(
      hadSnapshot
        ? { kind: "stale", source: "live", phase: "disconnected", reason }
        : { kind: "unavailable", reason },
    );
  }
  const subscription = multiplexer.subscribe({
    topic: "worker_protocol",
    ...target,
    internal_session_id: sessionId,
  }, {
    onFrame(frame) {
      if (closed) return;
      if (
        frame.frame === "response" && frame.message.result === "subscribed" &&
        frame.message.payload.snapshot.topic === "worker_protocol"
      ) {
        const events = frame.message.payload.snapshot.data.events;
        const initial = events[0];
        if (
          initial?.event !== "internal_worker_snapshot" ||
          initial.data.snapshot.worker.session_id !== sessionId ||
          initial.data.snapshot.session == null
        ) {
          unavailable(
            "The SubWorker subscription did not provide an initial snapshot.",
          );
          return;
        }
        awaitingSnapshot = false;
        hadSnapshot = true;
        listener.onEvents(events.map((event) => ({
          eventId: `internal:${sessionId}:${streamId}:${++sequence}`,
          internalSessionId: sessionId,
          event,
          observedAtMs: Date.now(),
        })));
        listener.onState({ kind: "ready", source: "live" });
      } else if (
        frame.frame === "event" && frame.message.event === "event" &&
        frame.message.data.payload.event === "worker_protocol"
      ) {
        if (awaitingSnapshot) return;
        listener.onEvents([{
          eventId: `internal:${sessionId}:${streamId}:${++sequence}`,
          internalSessionId: sessionId,
          event: frame.message.data.payload.data.event,
          observedAtMs: Date.now(),
        }]);
      } else if (
        frame.frame === "event" && frame.message.event === "subscription_closed"
      ) {
        unavailable(frame.message.data.message);
      } else if (
        frame.frame === "response" &&
        frame.message.result === "subscription_rejected"
      ) {
        unavailable(frame.message.payload.message);
      }
    },
    onStatus(status, failure) {
      if (closed) return;
      awaitingSnapshot = true;
      if (status === "closed") {
        unavailable(failure?.message ?? "SubWorker subscription disconnected.");
      } else {
        listener.onState(
          hadSnapshot
            ? {
              kind: "stale",
              source: "live",
              phase: "reconnecting",
              reason: "Refreshing SubWorker conversation.",
            }
            : { kind: "loading", stage: "snapshot" },
        );
      }
    },
  });
  return () => {
    closed = true;
    subscription.close();
  };
}
