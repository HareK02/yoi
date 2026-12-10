<script lang="ts">
  import { untrack } from "svelte";
  import type { TicketDetail, TicketEventDetail } from "#lib/generated/ticket-api.ts";
  import type { ActivityMember } from "./ticket-activity.ts";
  import { normalizeActivityConversation, readActivityMembers } from "./ticket-activity-reader.ts";
  import TicketActivity from "./TicketActivity.svelte";

  const { ticket, posts, path, busy, openPost } = $props<{
    ticket: TicketDetail;
    posts: readonly TicketEventDetail[];
    path: string;
    busy: boolean;
    openPost: (reference: string) => Promise<void>;
  }>();
  let members = $state<readonly ActivityMember[] | null>(null);
  let membershipNotice = $state<string | null>(null);
  const conversation = $derived(normalizeActivityConversation(members, posts));

  $effect(() => {
    const currentPath = path;
    // 同Ticketの最新detail到着・手動refreshでだけ名簿を再読する。投稿の範囲追加では再購読しない。
    const snapshot = ticket;
    const controller = new AbortController();
    let active = true;
    untrack(() => {
      members = null;
      membershipNotice = "Loading conversation members; participation is not work in progress.";
      void readActivityMembers(currentPath, controller.signal).then(value => {
        if (!active || snapshot.id !== ticket.id || currentPath !== path) return;
        members = value;
        membershipNotice = null;
      }).catch(cause => {
        if (!active) return;
        // 取得不能を成功した空名簿にしない。旧名簿から現参加・権限を補完しない。
        members = null;
        membershipNotice = `Conversation membership unknown. Saved posts and reports remain available. ${cause instanceof Error ? cause.message : "Member read unavailable"}`;
      });
    });
    return () => { active = false; controller.abort(); };
  });
</script>

<TicketActivity {ticket} {posts} {conversation} {membershipNotice} {busy} {openPost} />
