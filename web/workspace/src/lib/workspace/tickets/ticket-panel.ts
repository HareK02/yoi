import type { TicketClosureReason } from "#lib/generated/ticket-api.ts";

export function closureReasonLabel(reason: TicketClosureReason): string {
  return typeof reason === "object" ? reason.other : ({
    completed: "Completed",
    not_planned: "Not planned",
    duplicate: "Duplicate",
    unknown: "Unknown",
  })[reason];
}

export function relationLabel(kind: string): string {
  return kind.replaceAll("_", " ");
}
