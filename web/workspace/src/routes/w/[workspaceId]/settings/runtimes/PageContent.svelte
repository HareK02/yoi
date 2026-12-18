<script lang="ts">
  import { getContext, onDestroy, tick } from 'svelte';
  import { browserSession } from '#lib/workspace/auth/session-state.ts';
  import { page } from '$app/state';
  import {
    RUNTIME_SIGNING_SCOPE, RuntimeSigningAttempt, type RuntimeSigningScope,
  } from '#lib/workspace/settings/runtime-signing.svelte.ts';
  import { refreshPageData } from '#lib/workspace/navigation/refresh.ts';
  import PendingRuntimeEnrollments from '#lib/workspace/settings/PendingRuntimeEnrollments.svelte';
  import type {
    RuntimeConnectionTestResponse,
    RuntimePublicIdentityBundle,
    WorkspaceRuntimeResource,
  } from '#lib/generated/runtime-api.ts';
  import {
    canonicalRuntimeRegistrationId,
    createRemoteRuntime,
    previewRuntimePublicKeyFingerprint,
    RuntimeManagementAccessDenied,
    RuntimeRegistrationUnresolved,
  } from '#lib/workspace/api/runtime-management.ts';
  import { RuntimeControlHttpError } from '#lib/workspace/failure/runtime-control.ts';
  import { testRuntimeConnection } from '#lib/workspace/api/runtime-connection.ts';
  import { provisionSigningIdentityForRuntimeSettings } from '#lib/workspace/settings/profile-api.ts';
  import type { PageData as GeneratedPageData } from './$types';
  import type { ResolvedPageData } from '#lib/workspace/navigation/deferred.ts';

  type PageData = ResolvedPageData<GeneratedPageData>;

  const runtimeBundlePlaceholder =
    '{"identity_id":"team-runtime","public_key":"yoi-ed25519-pub:v1:..."}';

  let { data }: { data: PageData } = $props();
  let runtimePublicBundle = $state('');
  let displayName = $state('');
  let endpoint = $state('');
  let runtimeFingerprint = $state<string | null>(null);
  let showAddRuntime = $state(false);
  let busyRuntimeId = $state<string | null>(null);
  let requestError = $state<string | null>(null);
  let registrationIssues = $state(new Map<string, RuntimeRegistrationUnresolved>());
  let managementDenied = $state<{ workspaceId: string; generation: number | null; message: string } | null>(null);
  let requestNotice = $state<string | null>(null);
  let testResults = $state<Record<string, RuntimeConnectionTestResponse>>({});
  let connectionTestGeneration = 0;

  const signingScope = getContext<RuntimeSigningScope | undefined>(RUNTIME_SIGNING_SCOPE);
  let signingRefreshError = $state(false);
  let refreshingSigning = $state(false);
  let disposed = false;
  onDestroy(() => { disposed = true; });

  // A same-session denial supersedes stale owner props until the view is re-entered.
  const currentManagementDenial = $derived(managementDenied?.workspaceId === data.workspaceId &&
    managementDenied.generation === browserSession.verifiedGeneration ? managementDenied : null);
  const canManage = $derived(signingScope?.allowed === true && data.workspace.permissions.manage_runtimes && !currentManagementDenial);
  const canShowSigning = $derived(canManage && !data.signingAccessLost);

  $effect(() => {
    if (!canManage) {
      clearRegistrationDraft();
      registrationIssues = new Map();
      requestNotice = null;
      requestError = null;
    }
  });

  function recordRegistrationIssue(runtimeId: string, issue: RuntimeRegistrationUnresolved) {
    registrationIssues = new Map(registrationIssues).set(runtimeId, issue);
  }

  function clearRegistrationDraft() {
    showAddRuntime = false;
    runtimePublicBundle = '';
    runtimeFingerprint = null;
    displayName = '';
    endpoint = '';
  }

  onDestroy(browserSession.subscribe(() => {
    if (browserSession.verifiedGeneration === null) {
      clearRegistrationDraft();
      registrationIssues = new Map();
      requestNotice = null;
      requestError = null;
    }
  }));
  const signing = $derived(canShowSigning ? signingScope?.attempt : null);
  const signingResult = $derived(signing?.result);
  const signingReadFailed = $derived(signingRefreshError || Boolean(data.signingIdentityError || data.runtimesError));
  const pendingSigning = $derived(data.signingIdentity?.identity.state === 'pending_provisioning');
  // A different read may still have started before the provisioning request.
  const signingReadChanged = $derived(signing != null && signing.beforeRead !== data.deferredRuntimeSigningDenial);
  const denialNeedsRead = $derived(signingResult === 'denied' &&
    (!signing?.denialRechecked || !data.signingIdentity));
  const signingNotReflected = $derived(signingResult === 'provisioned' && pendingSigning);

  function runtimePlatform(runtime: WorkspaceRuntimeResource): string {
    return runtime.os && runtime.arch ? `${runtime.os} / ${runtime.arch}` : 'Unknown';
  }

  function connectionTestSummary(result: RuntimeConnectionTestResponse): string {
    if (result.status === 'compatible') {
      return `Signed ping succeeded · protocol v${result.actual_protocol_version}`;
    }
    switch (result.failure_kind) {
      case 'authentication': return 'Authentication failed';
      case 'authorization': return 'Permission or Workspace scope rejected';
      case 'network_unreachable': return 'Runtime unreachable';
      case 'timeout': return 'Connection timed out';
      case 'tls_or_transport': return 'TLS or transport failed';
      case 'malformed_response': return 'Runtime returned an invalid ping response';
      case 'protocol_version_mismatch':
        return `Incompatible protocol · expected v${result.expected_protocol_version}, received v${result.actual_protocol_version ?? 'unknown'}`;
      case 'runtime_identity_mismatch': return 'Runtime identity mismatch';
      case 'configuration': return 'Runtime connection test is not configured';
      default: return 'Connection test failed';
    }
  }

  function managementLabel(runtime: WorkspaceRuntimeResource): string {
    if (runtime.management?.built_in) return 'Built-in';
    if (runtime.management?.config_managed) return 'Managed remote';
    return 'Observed';
  }

  function parseRuntimePublicBundle(value: string): RuntimePublicIdentityBundle {
    let parsed: unknown;
    try {
      parsed = JSON.parse(value);
    } catch {
      throw new Error('Runtime public bundle must be valid JSON');
    }
    if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
      throw new Error('Runtime public bundle must be a JSON object');
    }
    const item = parsed as Record<string, unknown>;
    if (
      Object.keys(item).length !== 2 ||
      typeof item.identity_id !== 'string' ||
      item.identity_id.length === 0 ||
      typeof item.public_key !== 'string' ||
      item.public_key.length === 0
    ) {
      throw new Error('Runtime public bundle must contain only identity_id and public_key');
    }
    return { identity_id: canonicalRuntimeRegistrationId(item.identity_id), public_key: item.public_key };
  }

  function workspacePublicBundle(): string {
    return data.signingIdentity?.public_bundle
      ? JSON.stringify(data.signingIdentity.public_bundle, null, 2)
      : '';
  }

  function workspaceBundleFilename(): string {
    return `workspace-${data.workspaceId}-public-bundle.json`;
  }

  async function provisionSigningIdentity(): Promise<void> {
    if (!signingScope || !canShowSigning || busyRuntimeId !== null || !pendingSigning ||
      (signingScope.attempt && (signingScope.attempt.result !== 'denied' || denialNeedsRead))) return;
    requestError = null;
    requestNotice = null;
    signingRefreshError = false;
    const attempt = new RuntimeSigningAttempt(data.workspaceId, data.deferredRuntimeSigningDenial);
    signingScope.attempt = attempt;
    busyRuntimeId = 'provision-workspace-identity';
    try {
      const result = await provisionSigningIdentityForRuntimeSettings(data.workspaceId);
      if (signingScope.attempt !== attempt) return;
      attempt.result = result;
      if (result === 'provisioned' && !disposed && canShowSigning) {
        await refreshSigningSettings(attempt);
      }
    } finally {
      if (!disposed) busyRuntimeId = null;
    }
  }

  async function refreshSigningSettings(attempt: RuntimeSigningAttempt): Promise<void> {
    if (refreshingSigning || !canShowSigning || signingScope?.attempt !== attempt) return;
    refreshingSigning = true;
    const before = page.data?.deferredRuntimeSigningDenial;
    try {
      await refreshPageData();
      const refreshed = page.data?.deferredRuntimeSigningDenial;
      await tick();
      if (!disposed && signingScope.attempt === attempt) {
        signingRefreshError = false;
        // Only a completed read initiated after the refusal lifts this fence.
        // Do not use the render's previous data while the router is refreshing.
        if (attempt.result === 'denied' && refreshed && refreshed !== before &&
          refreshed === page.data?.deferredRuntimeSigningDenial && refreshed === data.deferredRuntimeSigningDenial &&
          canShowSigning && data.signingIdentity) attempt.denialRechecked = true;
      }
    } catch {
      if (!disposed && signingScope.attempt === attempt) signingRefreshError = true;
    } finally {
      if (!disposed) refreshingSigning = false;
    }
  }

  async function copyWorkspaceBundle(): Promise<void> {
    if (!canShowSigning || denialNeedsRead) return;
    requestError = null;
    try {
      await navigator.clipboard.writeText(workspacePublicBundle());
    } catch {
      requestError = 'Workspace public bundle could not be copied';
    }
  }

  async function previewRuntimeFingerprint(): Promise<void> {
    requestError = null;
    runtimeFingerprint = null;
    busyRuntimeId = 'preview';
    try {
      const bundle = parseRuntimePublicBundle(runtimePublicBundle);
      runtimeFingerprint = await previewRuntimePublicKeyFingerprint(bundle.public_key);
    } catch (error) {
      requestError = error instanceof Error ? error.message : String(error);
    } finally {
      busyRuntimeId = null;
    }
  }

  async function addRuntime(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    const workspaceId = data.workspaceId;
    const generation = browserSession.verifiedGeneration;
    const current = () => !disposed && canManage && generation !== null &&
      generation === browserSession.verifiedGeneration && workspaceId === data.workspaceId;
    if (!current() || busyRuntimeId !== null) return;
    requestError = null;
    requestNotice = null;
    busyRuntimeId = 'create';
    let runtimeId: string | undefined;
    try {
      const publicBundle = parseRuntimePublicBundle(runtimePublicBundle);
      runtimeId = publicBundle.identity_id;
      if (registrationIssues.has(runtimeId)) {
        requestError = 'Check the previous registration result for this Runtime before registering it again.';
        return;
      }
      const expectedFingerprint = runtimeFingerprint;
      const request = { public_bundle: publicBundle, display_name: displayName || null, endpoint, expected_binding_id: null };
      const currentFingerprint = await previewRuntimePublicKeyFingerprint(publicBundle.public_key);
      if (!current()) return;
      if (expectedFingerprint !== currentFingerprint || runtimeFingerprint !== expectedFingerprint) {
        throw new Error('Preview the Runtime public key fingerprint before registration');
      }
      await createRemoteRuntime(workspaceId, request);
      if (!current()) return;
      clearRegistrationDraft();
      requestNotice = 'Runtime registered for this Workspace. Run Test to observe a signed ping.';
      try {
        await refreshPageData();
      } catch {
        if (current()) recordRegistrationIssue(runtimeId, new RuntimeRegistrationUnresolved('observation_unavailable'));
      }
    } catch (error) {
      if (!current()) return;
      if (error instanceof RuntimeManagementAccessDenied) {
        managementDenied = { workspaceId, generation, message: error.message };
        testResults = {};
        connectionTestGeneration += 1;
      } else if (runtimeId !== undefined && (error instanceof RuntimeRegistrationUnresolved ||
        (error instanceof RuntimeControlHttpError && error.status >= 500))) {
        clearRegistrationDraft();
        recordRegistrationIssue(runtimeId, error instanceof RuntimeRegistrationUnresolved
          ? error
          : new RuntimeRegistrationUnresolved('unknown', error.message));
      } else {
        requestError = error instanceof Error ? error.message : 'Runtime registration was not accepted.';
      }
    } finally {
      busyRuntimeId = null;
    }
  }

  function currentTestResult(
    runtime: WorkspaceRuntimeResource,
  ): RuntimeConnectionTestResponse | undefined {
    // 登録し直したRuntimeへ古い接続テストを流用しない。key一致やchecked_atではなく
    // 現在のWorkspaceとbinding identityを表示条件にする。
    const result = testResults[runtime.runtime_id];
    return result?.workspace_id === data.workspaceId &&
      result?.binding_id === runtime.management?.binding?.binding_id
      ? result
      : undefined;
  }

  async function testRuntime(runtime: WorkspaceRuntimeResource): Promise<void> {
    const bindingId = runtime.management?.binding?.binding_id;
    if (typeof bindingId !== 'string') return;
    const workspaceId = data.workspaceId;
    const generation = ++connectionTestGeneration;
    requestError = null;
    const { [runtime.runtime_id]: _previousResult, ...remainingResults } = testResults;
    testResults = remainingResults;
    busyRuntimeId = runtime.runtime_id;
    try {
      const result = await testRuntimeConnection(data.workspaceId, runtime.runtime_id);
      if (
        workspaceId !== data.workspaceId ||
        generation !== connectionTestGeneration ||
        result.binding_id !== bindingId
      ) {
        await refreshPageData();
        return;
      }
      testResults = { ...testResults, [runtime.runtime_id]: result };
      await refreshPageData();
    } catch (error) {
      if (generation === connectionTestGeneration) {
        requestError = error instanceof Error ? error.message : String(error);
      }
    } finally {
      if (generation === connectionTestGeneration) {
        busyRuntimeId = null;
      }
    }
  }
</script>

<svelte:head>
  <title>Runtimes · Settings · Yoi Workspace</title>
  <meta name="description" content="Workspace Runtime resources" />
</svelte:head>

<section class="runtimes-page" aria-labelledby="runtimes-heading">
  <header class="page-header-row">
    <div>
      <h1 id="runtimes-heading">Runtimes</h1>
      <p>Register and inspect the execution backends available to this Workspace.</p>
    </div>
    {#if canManage}
      <button type="button" onclick={() => showAddRuntime = !showAddRuntime}>
        {showAddRuntime ? 'Close' : 'Add Runtime'}
      </button>
    {/if}
  </header>

  {#if signing && signingResult && signingResult !== 'sending'}
    {#if signingResult === 'provisioned'}
      <p class="section-state" role="status">Workspace identity provisioned.</p>
    {:else if signingResult === 'denied'}
      <p class="section-state error" role="alert">Workspace identity provisioning was denied. This action requires Workspace owner permission.</p>
    {:else}
      <p class="section-state error" role="alert">Workspace identity provisioning outcome is unknown because no conclusive response was received. Refresh to see the current state, not to confirm the original request.</p>
    {/if}
    {#if signingReadFailed && !refreshingSigning}
      <p class="section-state error" role="alert">Runtime settings could not be refreshed.</p>
    {/if}
    {#if denialNeedsRead || signingResult === 'unknown' || (signingResult === 'provisioned' && (signingReadFailed || signingNotReflected))}
      <button class="workspace-secondary-button" type="button" disabled={refreshingSigning || busyRuntimeId !== null} onclick={() => signing && void refreshSigningSettings(signing)}>
        {refreshingSigning ? 'Refreshing…' : 'Refresh Runtime settings'}
      </button>
    {/if}
  {/if}

  {#if canManage}
    <PendingRuntimeEnrollments workspaceId={data.workspaceId} hasAccess={() => canManage} onDecision={() => {
      void refreshPageData().catch(() => {
        if (canManage) requestError = 'Enrollment decision saved, but the registered Runtime list could not be refreshed. Reload this page to inspect the current binding.';
      });
    }} />
  {/if}

  {#if showAddRuntime && canManage}
    <form class="settings-runtime-form" onsubmit={addRuntime}>
      <header>
        <h2>Connect a remote Runtime</h2>
        <p>
          This creates a binding for this Workspace. The Runtime can remain connected to other Workspaces;
          their trust entries are not replaced.
        </p>
      </header>

      <section class="settings-runtime-trust-instructions" aria-labelledby="workspace-to-runtime-heading">
        <h3 id="workspace-to-runtime-heading">1. Trust this Workspace on the Runtime</h3>
        <p>
          Each Workspace has its own signing identity. Add this Workspace public bundle to the same store used
          when starting the Runtime.
        </p>
        {#if !canShowSigning || denialNeedsRead}
          <p class="section-state">Workspace signing identity is unavailable.</p>
        {:else if data.signingIdentityError}
          <p class="section-state error">{data.signingIdentityError}</p>
        {:else if pendingSigning}
          {#if signingResult === 'provisioned'}
            <p>{signingReadChanged ? 'The latest read does not yet show the provisioned identity.' : 'The current signing identity has not been read since provisioning.'}</p>
          {:else if signingResult === 'unknown'}
            <p>{signingReadChanged ? 'The last read showed no active signing identity and may predate the provisioning request.' : 'The current signing identity has not been read since the provisioning request.'}</p>
          {:else if signingResult !== 'sending'}
            <p>This Workspace does not have an active signing identity yet.</p>
          {/if}
          {#if signingResult !== 'provisioned' && signingResult !== 'unknown'}
            <button
              type="button"
              disabled={busyRuntimeId !== null || signingResult === 'sending'}
              onclick={() => void provisionSigningIdentity()}
            >
              {busyRuntimeId === 'provision-workspace-identity' ? 'Provisioning…' : 'Provision Workspace identity'}
            </button>
          {/if}
        {:else if canShowSigning && data.signingIdentity?.public_bundle}
          <p>
            Save the bundle as <code>{workspaceBundleFilename()}</code> on the Runtime host. It contains no
            private key material.
          </p>
          <pre>{workspacePublicBundle()}</pre>
          <button type="button" disabled={busyRuntimeId !== null} onclick={copyWorkspaceBundle}>
            Copy Workspace public bundle
          </button>
          <pre>yoi-runtime trust-workspace add --bundle {workspaceBundleFilename()}</pre>
          <small>
            Pass the same <code>--fs-root</code> and <code>--fs-runtime-dir</code> options used by the Runtime
            service. Existing Workspace trust entries are preserved.
          </small>
        {:else}
          <p class="section-state">Loading Workspace public identity…</p>
        {/if}
      </section>

      <section class="settings-runtime-trust-instructions" aria-labelledby="runtime-to-workspace-heading">
        <h3 id="runtime-to-workspace-heading">2. Verify the Runtime identity</h3>
        <p>
          On the Runtime host, run <code>yoi-runtime identity show --json</code> with the same Runtime storage
          options, then paste the public bundle below.
        </p>
        <div class="settings-form-grid">
          <label class="settings-form-wide">
            Runtime public bundle
            <textarea
              bind:value={runtimePublicBundle}
              oninput={() => {
                runtimeFingerprint = null;
              }}
              required
              rows="5"
              spellcheck="false"
              placeholder={runtimeBundlePlaceholder}
            ></textarea>
          </label>
          <button class="settings-form-wide" type="button" disabled={busyRuntimeId !== null} onclick={previewRuntimeFingerprint}>
            Preview fingerprint
          </button>
          {#if runtimeFingerprint}
            <dl class="runtime-facts">
              <div>
                <dt>Runtime fingerprint</dt>
                <dd><code>{runtimeFingerprint}</code></dd>
              </div>
            </dl>
          {/if}
        </div>
      </section>

      <section class="settings-runtime-trust-instructions" aria-labelledby="runtime-connection-heading">
        <h3 id="runtime-connection-heading">3. Register the connection</h3>
        <div class="settings-form-grid">
          <label>
            Display name
            <input bind:value={displayName} autocomplete="off" />
          </label>
          <label>
            Endpoint
            <input bind:value={endpoint} type="url" required placeholder="https://runtime.example" />
          </label>
        </div>
        <p>
          Registration stores this Workspace-scoped binding. After it appears in the list, run
          <strong>Test</strong> to observe a signed ping. Each request authenticates independently.
        </p>
      </section>

      <div class="settings-action-row">
        <button
          type="submit"
          disabled={busyRuntimeId !== null || !runtimeFingerprint}
        >Register Runtime</button>
        <button type="button" disabled={busyRuntimeId !== null} onclick={() => showAddRuntime = false}>
          Cancel
        </button>
      </div>
    </form>
  {/if}

  {#if currentManagementDenial}
    <p class="section-state error" role="alert">{currentManagementDenial.message}</p>
  {:else if requestError}
    <p class="section-state error">{requestError}</p>
  {/if}
  {#if canManage}
    {#each Array.from(registrationIssues) as [runtimeId, issue] (runtimeId)}
      <p class="section-state error" role="alert"><strong>{runtimeId}</strong> — {issue.message}</p>
    {/each}
    {#if requestNotice}
      <p class="section-state" role="status">{requestNotice}</p>
    {/if}
  {/if}

  {#if data.runtimesError}
    <p class="section-state error">{data.runtimesError}</p>
  {:else if !data.runtimes}
    <p class="section-state">Loading Runtimes…</p>
  {:else if data.runtimes.items.length === 0}
    <p class="section-state">No Runtimes are visible.</p>
  {:else}
    <div class="settings-runtime-table-wrap">
      <table class="settings-runtime-table">
        <thead>
          <tr>
            <th>Runtime</th>
            <th>Kind</th>
            <th>Status</th>
            <th>Platform</th>
            <th>Management</th>
            <th>Workdirs</th>
            <th>Actions</th>
          </tr>
        </thead>
        <tbody>
          {#each data.runtimes.items as runtime}
            <tr class:inactive={Boolean(runtime.management?.binding?.revoked_at) || currentTestResult(runtime)?.status === 'failed'}>
              <td>
                <strong>
                  <a class="inline-link" href={`/w/${encodeURIComponent(data.workspaceId)}/settings/runtimes/${encodeURIComponent(runtime.runtime_id)}`}>
                    {runtime.label}
                  </a>
                </strong>
                <small><code>{runtime.runtime_id}</code></small>
              </td>
              <td>{runtime.kind}</td>
              <td>
                {runtime.management?.binding?.revoked_at ? 'Revoked' : currentTestResult(runtime) ? connectionTestSummary(currentTestResult(runtime)!) : 'Not tested'}
              </td>
              <td>{runtimePlatform(runtime)}</td>
              <td>{managementLabel(runtime)}</td>
              <td>
                <a class="inline-link" href={`/w/${data.workspaceId}/settings/runtimes/${encodeURIComponent(runtime.runtime_id)}/workdirs`}>
                  Open workdirs
                </a>
              </td>
              <td>
                <div class="settings-action-row">
                  {#if runtime.management?.config_managed && !runtime.management.binding?.revoked_at}
                    <button
                      type="button"
                      disabled={busyRuntimeId !== null}
                      onclick={() => testRuntime(runtime)}
                    >Test</button>
                  {/if}
                  {#if !runtime.management?.config_managed}
                    <span class="settings-muted-action">Test unavailable</span>
                  {/if}
                </div>
              </td>
            </tr>
            {@const currentResult = currentTestResult(runtime)}
            {#if (runtime.diagnostics ?? []).length > 0 || currentResult}
              <tr class="settings-runtime-detail-row">
                <td colspan="7">
                  {#if (runtime.diagnostics ?? []).length > 0}
                    <ul class="settings-diagnostics-list">
                      {#each runtime.diagnostics ?? [] as diagnostic}
                        <li class:error={diagnostic.severity === 'error'} class:warning={diagnostic.severity === 'warning'}>
                          <strong>{diagnostic.code}</strong>
                          <span>{diagnostic.message}</span>
                        </li>
                      {/each}
                    </ul>
                  {/if}
                  {#if currentResult}
                    <div class:failed={currentResult.status === 'failed'} class="settings-test-result">
                      <strong>Connection test: {connectionTestSummary(currentResult)}</strong>
                      {#if (currentResult.diagnostics ?? [])[0]}
                        <span>{(currentResult.diagnostics ?? [])[0].message}</span>
                      {/if}
                      <small>Checked {new Date(currentResult.checked_at).toLocaleString()}</small>
                    </div>
                  {/if}
                </td>
              </tr>
            {/if}
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
</section>
