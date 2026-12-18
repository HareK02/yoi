<script lang="ts">
  import { getContext, onDestroy, tick } from 'svelte';
  import { browserSession } from '#lib/workspace/auth/session-state.ts';
  import { page } from '$app/state';
  import {
    RUNTIME_SIGNING_SCOPE, RuntimeSigningAttempt, type RuntimeSigningScope,
  } from '#lib/workspace/settings/runtime-signing.svelte.ts';
  import {
    RUNTIME_MANAGEMENT_SCOPE, observeBinding, type RegistrationReceipt,
    type RuntimeManagementScope, type RuntimeManagementVisit,
  } from '#lib/workspace/settings/runtime-management-visit.svelte.ts';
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
    RuntimeTrustConflictError,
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
  type ManagementScope = { workspaceId: string; generation: number | null; visit: RuntimeManagementVisit | null | undefined };
  type ManagementOperation = { scope: ManagementScope; id: string };
  let activeOperation = $state.raw<ManagementOperation | null>(null);
  let requestError = $state<string | null>(null);
  let deniedScope = $state.raw<ManagementScope | null>(null);
  let testResults = $state<Record<string, RuntimeConnectionTestResponse>>({});
  let authGeneration = $state(browserSession.verifiedGeneration);

  const management = getContext<RuntimeManagementScope | undefined>(RUNTIME_MANAGEMENT_SCOPE);
  const visit = $derived(management?.visit);
  const signingScope = getContext<RuntimeSigningScope | undefined>(RUNTIME_SIGNING_SCOPE);
  let signingRefreshError = $state(false);
  let refreshingSigning = $state(false);
  let disposed = false;
  onDestroy(() => { disposed = true; });

  onDestroy(browserSession.subscribe(() => { authGeneration = browserSession.verifiedGeneration; }));

  // One owner UI scope for this visit, Workspace and verified auth generation.
  // A newer route data snapshot is not evidence to lift an explicit denial.
  const managementWorkspaceId = $derived(data.workspaceId);
  const managementScope: ManagementScope = $derived({ workspaceId: managementWorkspaceId, generation: authGeneration, visit });
  const currentManagementDenial = $derived(deniedScope === managementScope);
  const canManage = $derived(authGeneration !== null && signingScope?.allowed === true &&
    data.workspace.permissions.manage_runtimes && !!visit && !visit.denied && !currentManagementDenial);
  const showOwnerContent = $derived(canManage && management?.ready === true);
  const canShowSigning = $derived(canManage && !data.signingAccessLost);
  const busyRuntimeId = $derived(canManage && activeOperation?.scope === managementScope ? activeOperation.id : null);

  function currentManagement(scope: ManagementScope): boolean {
    return !disposed && scope === managementScope && scope.generation !== null &&
      scope.generation === browserSession.verifiedGeneration && canManage;
  }

  function clearManagementObservations() {
    clearRegistrationDraft();
    requestError = null;
    testResults = {};
    activeOperation = null;
    signingRefreshError = false;
    refreshingSigning = false;
  }

  let lastScope: ManagementScope | undefined;
  $effect(() => {
    const scope = managementScope;
    if (!canManage || (lastScope && lastScope !== scope)) clearManagementObservations();
    lastScope = scope;
  });

  function withholdManagement(scope: ManagementScope) {
    if (!scope.visit || management?.visit !== scope.visit || scope.visit.denied) return;
    scope.visit.deny();
    if (signingScope) signingScope.attempt = null;
    if (disposed) return;
    deniedScope = scope;
    clearManagementObservations();
  }

  function beginManagementOperation(id: string): ManagementOperation | null {
    const scope = managementScope;
    if (!showOwnerContent || !currentManagement(scope) || busyRuntimeId !== null) return null;
    const operation = { scope, id };
    activeOperation = operation;
    return operation;
  }

  function currentOperation(operation: ManagementOperation): boolean {
    return activeOperation === operation && currentManagement(operation.scope);
  }

  function finishManagementOperation(operation: ManagementOperation) {
    if (activeOperation === operation) activeOperation = null;
  }

  async function refreshAfterDecision(scope: ManagementScope): Promise<void> {
    if (!currentManagement(scope)) return;
    try {
      await refreshPageData();
    } catch {
      if (currentManagement(scope)) requestError = 'Enrollment decision saved, but the registered Runtime list could not be refreshed. Reload this page to inspect the current binding.';
    }
  }

  function recordRegistration(owner: RuntimeManagementVisit, runtimeId: string, receipt: RegistrationReceipt) {
    owner.registrations = new Map(owner.registrations).set(runtimeId, receipt);
  }

  function registrationObservation(runtimeId: string, receipt: Extract<RegistrationReceipt, { kind: 'saved' }>) {
    return data.listReadStarted > receipt.settledAt
      ? observeBinding(data.runtimes?.items, runtimeId, receipt.binding)
      : 'unavailable';
  }

  const enrollmentApproval = $derived(visit?.enrollments.last?.approval);
  const enrollmentObservation = $derived(enrollmentApproval && data.listReadStarted > enrollmentApproval.settledAt
    ? observeBinding(data.runtimes?.items, enrollmentApproval.runtimeId, enrollmentApproval.binding)
    : 'unavailable');

  function testAllowed(runtimeId: string) {
    const registration = visit?.registrations.get(runtimeId);
    const approved = visit?.enrollments.approvalFor(runtimeId);
    return (!approved || (data.listReadStarted > approved.settledAt &&
      observeBinding(data.runtimes?.items, runtimeId, approved.binding) === 'matching')) &&
      (!registration || registration.kind === 'rejected' || registration.kind === 'saved' && registrationObservation(runtimeId, registration) === 'matching');
  }

  function clearRegistrationDraft() {
    showAddRuntime = false;
    runtimePublicBundle = '';
    runtimeFingerprint = null;
    displayName = '';
    endpoint = '';
  }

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
    if (!signingScope || !canShowSigning || !pendingSigning ||
      (signingScope.attempt && (signingScope.attempt.result !== 'denied' || denialNeedsRead))) return;
    const operation = beginManagementOperation('provision-workspace-identity');
    if (!operation) return;
    requestError = null;
    signingRefreshError = false;
    const attempt = new RuntimeSigningAttempt(operation.scope.workspaceId, data.deferredRuntimeSigningDenial);
    signingScope.attempt = attempt;
    try {
      const result = await provisionSigningIdentityForRuntimeSettings(operation.scope.workspaceId);
      // The context intentionally retains this receipt across a same-route error
      // boundary. Management denial synchronously discards the context attempt.
      if (signingScope.attempt !== attempt || operation.scope.generation !== browserSession.verifiedGeneration) return;
      attempt.result = result;
      if (result === 'provisioned' && currentManagement(operation.scope) && canShowSigning) {
        await refreshSigningSettings(attempt);
      }
    } finally {
      finishManagementOperation(operation);
    }
  }

  async function refreshSigningSettings(attempt: RuntimeSigningAttempt): Promise<void> {
    const scope = managementScope;
    const current = () => currentManagement(scope) && signingScope?.attempt === attempt;
    if (!current() || refreshingSigning || !canShowSigning) return;
    refreshingSigning = true;
    const before = page.data?.deferredRuntimeSigningDenial;
    try {
      await refreshPageData();
      const refreshed = page.data?.deferredRuntimeSigningDenial;
      await tick();
      if (current()) {
        signingRefreshError = false;
        // Only a completed read initiated after the refusal lifts this fence.
        // Do not use the render's previous data while the router is refreshing.
        if (attempt.result === 'denied' && refreshed && refreshed !== before &&
          refreshed === page.data?.deferredRuntimeSigningDenial && refreshed === data.deferredRuntimeSigningDenial &&
          canShowSigning && data.signingIdentity) attempt.denialRechecked = true;
      }
    } catch {
      if (current()) signingRefreshError = true;
    } finally {
      if (current()) refreshingSigning = false;
    }
  }

  async function copyWorkspaceBundle(): Promise<void> {
    const scope = managementScope;
    if (!currentManagement(scope) || !canShowSigning || denialNeedsRead) return;
    requestError = null;
    try {
      await navigator.clipboard.writeText(workspacePublicBundle());
    } catch {
      if (currentManagement(scope) && canShowSigning) requestError = 'Workspace public bundle could not be copied';
    }
  }

  async function previewRuntimeFingerprint(): Promise<void> {
    const operation = beginManagementOperation('preview');
    if (!operation) return;
    requestError = null;
    runtimeFingerprint = null;
    const draft = runtimePublicBundle;
    try {
      const bundle = parseRuntimePublicBundle(draft);
      const fingerprint = await previewRuntimePublicKeyFingerprint(bundle.public_key);
      if (currentOperation(operation) && runtimePublicBundle === draft) runtimeFingerprint = fingerprint;
    } catch (error) {
      if (currentOperation(operation)) requestError = error instanceof Error ? error.message : String(error);
    } finally {
      finishManagementOperation(operation);
    }
  }

  function blocksRegistration(owner: RuntimeManagementVisit, runtimeId: string): boolean {
    const previous = owner.registrations.get(runtimeId);
    return (!!previous && (previous.kind !== 'rejected' || !data.runtimes || data.listReadStarted <= previous.settledAt)) ||
      owner.enrollments.approvalFor(runtimeId) !== undefined;
  }

  async function addRuntime(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    const operation = beginManagementOperation('create');
    if (!operation || !operation.scope.visit) return;
    const { scope } = operation;
    const owner = operation.scope.visit;
    const current = () => currentOperation(operation);
    requestError = null;
    let runtimeId: string | undefined;
    let sentId: string | undefined;
    const ownsResult = () => management?.visit === owner && !owner.denied;
    try {
      const publicBundle = parseRuntimePublicBundle(runtimePublicBundle);
      runtimeId = publicBundle.identity_id;
      if (blocksRegistration(owner, runtimeId)) {
        requestError = 'Check the previous registration result for this Runtime before registering it again.';
        return;
      }
      const expectedFingerprint = runtimeFingerprint;
      const request = { public_bundle: publicBundle, display_name: displayName || null, endpoint, expected_binding_id: null };
      const currentFingerprint = await previewRuntimePublicKeyFingerprint(publicBundle.public_key);
      if (!current() || !showOwnerContent) return;
      if (expectedFingerprint !== currentFingerprint || runtimeFingerprint !== expectedFingerprint) {
        throw new Error('Preview the Runtime public key fingerprint before registration');
      }
      // No await between checking both paths to a receipt and reserving the send.
      if (blocksRegistration(owner, runtimeId)) {
        requestError = 'Check the previous registration result for this Runtime before registering it again.';
        return;
      }
      if (owner.registrationPending.has(runtimeId)) {
        requestError = 'Registration for this Runtime is still pending.';
        return;
      }
      sentId = runtimeId;
      owner.registrationPending.add(sentId);
      const registered = await createRemoteRuntime(scope.workspaceId, request);
      if (!ownsResult()) return;
      // The adapter only returns a confirmed active binding for the requested Runtime.
      recordRegistration(owner, runtimeId, { kind: 'saved', binding: registered.management.binding!.binding_id, settledAt: performance.now() });
      if (!current()) return;
      clearRegistrationDraft();
      try { await refreshPageData(); } catch { /* The receipt survives; a failed read is not a failed write. */ }
    } catch (error) {
      if (sentId !== undefined && error instanceof RuntimeManagementAccessDenied) {
        withholdManagement(scope);
      } else if (sentId !== undefined && ownsResult() && (error instanceof RuntimeRegistrationUnresolved ||
        (error instanceof RuntimeControlHttpError && error.status >= 500))) {
        if (current()) clearRegistrationDraft();
        recordRegistration(owner, sentId, { kind: 'unresolved', issue: error instanceof RuntimeRegistrationUnresolved
          ? error
          : new RuntimeRegistrationUnresolved('unknown', error.message) });
      } else if (sentId !== undefined && ownsResult() && error instanceof RuntimeTrustConflictError) {
        if (current()) clearRegistrationDraft();
        recordRegistration(owner, sentId, { kind: 'rejected', message: `Registration was rejected. ${error.message}`, settledAt: performance.now() });
      } else if (current()) {
        requestError = error instanceof Error ? error.message : 'Runtime registration was not accepted.';
      }
    } finally {
      if (sentId !== undefined) owner.registrationPending.delete(sentId);
      finishManagementOperation(operation);
    }
  }

  function currentTestResult(
    runtime: WorkspaceRuntimeResource,
  ): RuntimeConnectionTestResponse | undefined {
    // 登録し直したRuntimeへ古い接続テストを流用しない。key一致やchecked_atではなく
    // 現在のWorkspaceとbinding identityを表示条件にする。
    if (!showOwnerContent) return undefined;
    const result = testResults[runtime.runtime_id];
    return result?.workspace_id === data.workspaceId &&
      result?.binding_id === runtime.management?.binding?.binding_id
      ? result
      : undefined;
  }

  async function testRuntime(runtime: WorkspaceRuntimeResource): Promise<void> {
    const bindingId = runtime.management?.binding?.binding_id;
    if (typeof bindingId !== 'string' || !testAllowed(runtime.runtime_id)) return;
    const operation = beginManagementOperation(runtime.runtime_id);
    if (!operation) return;
    const current = () => currentOperation(operation);
    requestError = null;
    const { [runtime.runtime_id]: _previousResult, ...remainingResults } = testResults;
    testResults = remainingResults;
    try {
      const result = await testRuntimeConnection(operation.scope.workspaceId, runtime.runtime_id);
      if (!current()) return;
      if (result.binding_id !== bindingId) {
        await refreshPageData();
        return;
      }
      testResults = { ...testResults, [runtime.runtime_id]: result };
      await refreshPageData();
    } catch (error) {
      if (error instanceof RuntimeControlHttpError && (error.status === 401 || error.status === 403)) {
        withholdManagement(operation.scope);
      } else if (current()) {
        requestError = error instanceof Error ? error.message : String(error);
      }
    } finally {
      finishManagementOperation(operation);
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
    {#if showOwnerContent}
      <button type="button" onclick={() => {
        if (currentManagement(managementScope)) showAddRuntime = !showAddRuntime;
      }}>
        {showAddRuntime ? 'Close' : 'Add Runtime'}
      </button>
    {/if}
  </header>

  {#if showOwnerContent && signing && signingResult && signingResult !== 'sending'}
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
    {@const scope = managementScope}
    {#key scope}
      <PendingRuntimeEnrollments
        workspaceId={scope.workspaceId}
        hasAccess={() => currentManagement(scope)}
        visible={!!showOwnerContent}
        receipts={scope.visit?.enrollments}
        ownsReceipts={() => !!scope.visit && management?.visit === scope.visit && !scope.visit.denied}
        onAccessDenied={() => withholdManagement(scope)}
        onDecision={() => void refreshAfterDecision(scope)}
      />
    {/key}
  {/if}

  {#if showAddRuntime && showOwnerContent}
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
    <p class="section-state error" role="alert">Runtime management access denied. Managing Runtimes requires Workspace owner permission.</p>
  {:else if showOwnerContent && requestError}
    <p class="section-state error">{requestError}</p>
  {/if}
  {#if showOwnerContent && visit}
    {#each Array.from(visit.registrations) as [runtimeId, receipt] (runtimeId)}
      {#if receipt.kind === 'unresolved'}
        <p class="section-state error" role="alert"><strong>{runtimeId}</strong> — {receipt.issue.message}</p>
      {:else if receipt.kind === 'rejected'}
        <p class="section-state error" role="alert"><strong>{runtimeId}</strong> — {receipt.message}</p>
      {:else}
        {@const observation = registrationObservation(runtimeId, receipt)}
        <p class="section-state" role="status"><strong>{runtimeId}</strong> — Runtime registered for this Workspace.
          {#if observation === 'matching'}
            The registered binding is current. {testAllowed(runtimeId) ? 'Run Test to observe a signed ping.' : ''}
          {:else if observation === 'different'}
            The list shows a different binding, not the one registered by this request.
          {:else}
            The registered binding could not be verified in the current list.
          {/if}
        </p>
      {/if}
    {/each}
    {#if enrollmentApproval && enrollmentObservation !== 'matching' && data.listReadStarted > enrollmentApproval.settledAt}
      <p class="section-state" role="status">{enrollmentObservation === 'different'
        ? 'The list shows a different binding, not the one from the earlier enrollment approval.'
        : 'The binding from the earlier enrollment approval could not be verified in the current list.'}</p>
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
                  {#if showOwnerContent && testAllowed(runtime.runtime_id) && runtime.management?.config_managed && !runtime.management.binding?.revoked_at}
                    <button
                      type="button"
                      disabled={busyRuntimeId !== null}
                      onclick={() => testRuntime(runtime)}
                    >Test</button>
                  {:else}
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
