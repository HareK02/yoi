<script lang="ts">
  import { onMount } from 'svelte';
  import type { AuthUser } from './model.ts';
  import { AdditionCodeError, issueAdditionCode, loadAdditionCodeStatus, revokeAdditionCode, type CodeStatus, type IssuedCode } from './addition-code.ts';
  let { owner, disabled = false, verify }: { owner: AuthUser; disabled?: boolean; verify: () => Promise<void> } = $props();
  let codeStatus = $state<CodeStatus | null>(null);
  let issued = $state<IssuedCode | null>(null);
  let destination = $state('');
  let pending = $state<'status' | 'issue' | 'revoke' | null>(null);
  let busy = $derived(pending !== null);
  let error = $state('');
  let revocation = $state<Awaited<ReturnType<typeof revokeAdditionCode>> | 'rejected' | 'unconfirmed' | null>(null);
  let show = $state(false);
  let needsVerification = $state(false);
  let controller: AbortController | null = null;
  let serial = 0;
  async function run(action: 'load' | 'issue' | 'revoke') {
    if (busy || (disabled && action !== 'load')) return;
    const current = ++serial;
    const abort = new AbortController(); controller = abort;
    pending = action === 'load' ? 'status' : action;
    error = ''; issued = null; show = false;
    if (action !== 'load') revocation = null;
    try {
      if (action === 'issue') {
        const result = await issueAdditionCode(owner, destination, abort.signal);
        if (current !== serial) return;
        issued = result;
        if (codeStatus) codeStatus = { ...codeStatus, active: { issuance_id: result.issuance_id, target_origin: result.target_origin, expires_at: result.expires_at } };
        needsVerification = false;
        return;
      }
      if (action === 'revoke') {
        const active = codeStatus?.active;
        if (!active) return;
        codeStatus = null;
        const result = await revokeAdditionCode(owner, active.issuance_id, abort.signal);
        if (current !== serial) return;
        revocation = result;
        pending = 'status';
      }
      const reference = revocation && typeof revocation === 'object' ? revocation.authenticationReference : undefined;
      const status = await loadAdditionCodeStatus(owner, abort.signal, reference);
      if (current !== serial) return;
      codeStatus = status;
      if (!status.public_urls.includes(destination)) destination = '';
    } catch (e) {
      if (current !== serial) return;
      codeStatus = null;
      if (e instanceof AdditionCodeError && (e.kind === 'session-changed' || e.kind === 'status-access-unconfirmed')) {
        revocation = null;
        error = e.message;
      } else if (pending === 'status') {
        error = 'Could not refresh code status. Try refreshing it again.';
      } else if (action === 'revoke') {
        revocation = e instanceof AdditionCodeError && e.kind === 'rejected' ? 'rejected' : 'unconfirmed';
      } else {
        error = e instanceof AdditionCodeError ? e.message : 'The result could not be confirmed. Refresh code status before continuing.';
      }
      needsVerification = e instanceof AdditionCodeError && e.kind === 'recent-auth';
    } finally { if (current === serial) { pending = null; controller = null; } }
  }
  function clear() {
    ++serial; controller?.abort(); controller = null;
    issued = null; show = false; pending = null; codeStatus = null;
    revocation = null; error = ''; needsVerification = false;
  }
  async function verifyIdentity() { clear(); await verify(); }
  onMount(() => {
    void run('load');
    const hide = () => clear();
    window.addEventListener('pagehide', hide);
    return () => { clear(); window.removeEventListener('pagehide', hide); };
  });
</script>

<details class="code-issuer">
  <summary>Add a passkey on another domain or device</summary>
  <div class="contents">
    <p>This code lets its holder add a login key to <strong>{owner.handle}</strong>. Use it only yourself, on the selected destination. Existing keys and sessions stay active.</p>
    {#if revocation === 'rejected'}
      <p role="alert" class="error">The revocation request was rejected.</p>
    {:else if revocation === 'unconfirmed'}
      <p role="alert" class="error">The result could not be confirmed. Refresh code status to see the current state, not to confirm revocation. Do not repeat an uncertain request.</p>
    {:else if revocation}
      <p role="status">{revocation.revoked ? 'Code revoked. Existing passkeys and sessions are unchanged.' : 'That code was no longer active.'}</p>
    {/if}
    {#if error}<p role="alert" class="error">{error}</p>{/if}
    {#if pending}<p role="status">{pending === 'status' ? 'Checking code status…' : 'Checking code operation…'}</p>{/if}
    {#if needsVerification || !issued}
      <button type="button" disabled={busy || disabled} onclick={verifyIdentity}>Verify identity with passkey</button>
    {/if}
    {#if codeStatus}
      <form onsubmit={(event) => { event.preventDefault(); void run('issue'); }}>
        <label for="addition-destination">Destination URL</label>
        <select id="addition-destination" bind:value={destination} disabled={busy || disabled} required>
          <option value="" disabled>Select the domain where you will save the passkey</option>
          {#each codeStatus.public_urls as url}<option value={url}>{url}</option>{/each}
        </select>
        {#if codeStatus.active}
          <p>Active code for <strong>{codeStatus.active.target_origin}</strong>, expires {new Date(codeStatus.active.expires_at).toLocaleString()}. Generating another code invalidates the old code and any unfinished registration.</p>
        {/if}
        <button type="submit" disabled={busy || disabled || !destination}>{codeStatus.active ? 'Generate replacement code' : 'Generate addition code'}</button>
      </form>
      {#if codeStatus.active}
        <button type="button" disabled={busy || disabled} onclick={() => run('revoke')}>Revoke active code</button>
      {/if}
    {/if}
    {#if issued}
      <div class="issued" role="status">
        <label for="addition-code-issued">One-time addition code</label>
        <input id="addition-code-issued" type={show ? 'text' : 'password'} value={issued.code} readonly autocomplete="off" spellcheck="false" />
        <button type="button" onclick={() => show = !show}>{show ? 'Hide code' : 'Show code'}</button>
        <p>Shown only here until you refresh or leave. Expires {new Date(issued.expires_at).toLocaleString()}.</p>
        <p>Open <a href={`${issued.target_origin}/account/add-passkey`} target="_blank" rel="noopener noreferrer">{issued.target_origin}/account/add-passkey</a> and enter account ID <strong>{owner.handle}</strong> and this code. The link does not contain the code.</p>
        <p>After saving the new key, test normal ID-free login on that domain before retiring any old key.</p>
      </div>
    {/if}
    <button type="button" disabled={busy || disabled} onclick={() => run('load')}>Refresh code status</button>
    <p class="muted">If an operation’s result is uncertain, refresh status instead of retrying automatically. The code cannot be recovered; explicitly generate a replacement if needed.</p>
  </div>
</details>

<style>
  .contents, form, .issued { display: grid; gap: var(--space-3); min-width: 0; }
  .contents { padding-block-start: var(--space-4); }
  p { margin: 0; overflow-wrap: anywhere; }
  .muted { color: var(--text-muted); }
  .error { color: var(--danger); }
  input, select { width: 100%; min-width: 0; padding: var(--space-2); border: 1px solid var(--line-strong); border-radius: var(--radius-soft); background: var(--bg); color: var(--text-strong); font: inherit; }
  input { font-family: var(--font-mono); }
  button { justify-self: start; padding: var(--space-2) var(--space-3); min-height: 2.25rem; border: 1px solid var(--line-strong); border-radius: var(--radius-soft); background: transparent; color: var(--text-strong); font: inherit; cursor: pointer; }
  button:hover:not(:disabled), button:active:not(:disabled) { background: var(--interactive-hover); }
  button:disabled { opacity: .55; cursor: not-allowed; }
  a { color: var(--text-strong); overflow-wrap: anywhere; }
  a:hover, a:active { color: var(--text); }
  button:focus-visible, input:focus-visible, select:focus-visible, summary:focus-visible, a:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
</style>
