<script lang="ts">
  import type { TicketDetail, TicketEventDetail } from "#lib/generated/ticket-api.ts";
  import { activityKindLabel, projectTicketActivity, type ActivityConversation } from "./ticket-activity.ts";

  const { ticket, posts, conversation, membershipNotice = null, busy = false, openPost } = $props<{
    ticket: TicketDetail;
    posts: readonly TicketEventDetail[];
    conversation?: ActivityConversation;
    membershipNotice?: string | null;
    busy?: boolean;
    openPost: (reference: string) => Promise<void>;
  }>();
  let limit = $state(4);
  const sources = $derived(projectTicketActivity(ticket, posts, conversation));
  function date(value: string | null): string {
    return value && Number.isFinite(Date.parse(value)) ? new Date(value).toLocaleString() : "Unknown time";
  }
</script>

<section class="ticket-evidence-overview" aria-label="Conversation evidence">
  <h2>Evidence at a glance</h2>
  <p class="workspace-empty-copy">Current activity unknown. These are saved posts and last self-reports, not live execution.</p>
  <p class="workspace-empty-copy">{conversation?.members ? "Members and loaded conversation" : "Loaded conversation and reports; not a member roster"}. Earlier or unavailable evidence may be missing.</p>
  {#if membershipNotice}<p class="workspace-callout" role="status">{membershipNotice}</p>{/if}
  <ul>
    {#each sources.slice(0, limit) as source (source.key)}
      <li>
        <div class="evidence-attribution"><strong>{source.actor}</strong><span>{source.actorKind === "recorded" ? "Recorded author" : source.actorKind === "user" ? "User" : source.actorKind === "subject" ? "Subject" : "Worker post"}</span></div>
        <div class="evidence-provenance"><span>{activityKindLabel(source)}</span><span>{source.kind === "self_report" ? "Record updated · " : ""}<time datetime={source.at ?? undefined}>{date(source.at)}</time></span></div>
        {#if source.editedAt}<p class="workspace-empty-copy">Edited <time datetime={source.editedAt}>{date(source.editedAt)}</time></p>{/if}
        {#if source.postRef && conversation?.invalidPosts?.has(source.postRef)}<p class="workspace-empty-copy">Post identity or reply context unavailable. Read the source post.</p>{/if}
        <p class="evidence-excerpt">{source.excerpt || "Text unavailable. Read the source post."}</p>
        <div class="evidence-actions">
          {#if source.postRef}<button class="workspace-secondary-button" type="button" disabled={busy} onclick={() => void openPost(source.postRef!)}>Read source post</button>{/if}
          {#if source.replyTo}<button class="workspace-secondary-button" type="button" disabled={busy} onclick={() => void openPost(source.replyTo!)}>Read reply source</button>{/if}
          {#if source.kind === "self_report"}<a href="#ticket-subject-handling">Read handling record</a>{/if}
        </div>
      </li>
    {:else}
      <li class="workspace-empty-copy">No posts or self-reports in this view. This does not mean nobody is working.</li>
    {/each}
  </ul>
  {#if sources.length > limit}
    <button class="workspace-secondary-button" type="button" onclick={() => limit += 6}>More evidence ({limit} of {sources.length} loaded records shown)</button>
  {/if}
</section>

<style>
  .ticket-evidence-overview { margin-block: var(--space-5); min-width: 0; }
  h2 { margin: 0 0 var(--space-2); }
  ul { list-style: none; padding: 0; margin: var(--space-4) 0; }
  li + li { margin-top: var(--space-4); }
  .evidence-attribution, .evidence-provenance, .evidence-actions { display: flex; flex-wrap: wrap; gap: var(--space-2); align-items: baseline; }
  .evidence-attribution, .evidence-provenance, .evidence-excerpt { overflow-wrap: anywhere; }
  .evidence-provenance, .evidence-attribution > span { color: var(--text-muted); }
  .evidence-excerpt { margin-block: var(--space-1) var(--space-2); }
</style>
