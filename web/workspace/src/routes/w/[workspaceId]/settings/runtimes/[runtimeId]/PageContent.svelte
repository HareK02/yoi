<script lang="ts">
  // 接続テストはWorkspace／Runtime／現在bindingが一致する結果だけを表示する。
  // 同じpublic keyでも再登録したbindingへ古い成功を適用しない。route世代は遅延応答の
  // 除外用であり、binding identityやBackendの変更受理条件を代替しない。
  import { onDestroy, tick } from 'svelte';
  import { loadJson, workspaceApiPath } from '#lib/workspace/api/http.ts';
  import { parseWorkspaceResponse } from '#lib/workspace/api/workspace-model.ts';
  import { parseWhoamiResponse } from '#lib/workspace/auth/model.ts';
  import { RuntimeControlHttpError } from '#lib/workspace/failure/runtime-control.ts';
  import { loadWhoami } from '#lib/workspace/auth/api.ts';
  import { browserSession } from '#lib/workspace/auth/session-state.ts';
  import { _loadRuntimeDetail } from './+page.ts';
  import { goto } from '$app/navigation';
  import { refreshPageData } from '#lib/workspace/navigation/refresh.ts';
  import type {
    RevokeRuntimeTrustKeyRequest,
    RuntimeConnectionTestResponse,
    RuntimeTrustKeyStatus,
  } from '#lib/generated/runtime-api.ts';
  import {
    createRemoteRuntime,
    removeRemoteRuntime,
    previewRuntimePublicKeyFingerprint,
    revealRuntimeTrustKey,
    revokeRuntimeTrustKey,
    updateRemoteRuntime,
    RuntimeTrustConflictError,
    RuntimeTrustRouteFence,
    RuntimeRemovalError,
    readRemovalSnapshot,
    parseWorkspaceRuntimeDetail,
    removalNotice,
    RuntimeTrustRequestError,
    type RuntimeTrustConflictKind,
    type RuntimeTrustRouteOperation,
  } from '#lib/workspace/api/runtime-management.ts';
  import { testRuntimeConnection } from '#lib/workspace/api/runtime-connection.ts';
  import type { PageData as GeneratedPageData } from './$types';
  import type { ResolvedPageData } from '#lib/workspace/navigation/deferred.ts';

  type PageData = ResolvedPageData<GeneratedPageData>;
  type TrustAction = 'create' | 'replace' | 'reactivate';

  let { data: routeData }: { data: PageData } = $props();
  function captureAuth() {
    const snapshot = browserSession.snapshot;
    return {
      generation: browserSession.authenticationGeneration,
      stamp: browserSession.authenticationStamp,
      session: snapshot.kind === 'ready' ? snapshot.value : null,
    };
  }

  type TrustAuth = ReturnType<typeof captureAuth>;
  function changed(auth: TrustAuth): boolean {
    return auth.generation !== browserSession.authenticationGeneration ||
      auth.stamp !== browserSession.authenticationStamp;
  }

  type Conflict = {
    auth: TrustAuth;
    source: PageData;
    reason: RuntimeTrustConflictKind;
  } & (
    | { state: 'loading' | 'failed' | 'session-changed'; fresh?: never }
    | { state: 'loaded' | 'dismissed'; fresh: PageData }
  );
  let recovery = $state.raw<Conflict | null>(null);
  const conflict = $derived(recovery?.source === routeData ? recovery : null);
  const data = $derived(conflict?.fresh ?? routeData);
  // 元の要求と受信結果はこの画面のメモリだけに置く。現登録の再読取りは
  // 操作結果の照会ではなく、失権時にも以前の情報を表示し続けない。
  type Removal = {
    source: PageData;
    auth: TrustAuth;
    operationId: string;
    binding: string;
  };
  let removal = $state.raw<Removal | null>(null);
  const attempt = $derived(removal?.source === data ? removal : null);
  let receipt = $state('');
  let navigationFailed = $state(false);
  let inspection = $state('');
  let access = $state<'checking' | 'verified' | 'unavailable' | 'denied'>('checking');
  let outcome = $state<HTMLDivElement>();

  const unavailable = $derived(attempt || (conflict && !conflict.fresh));
  const title = $derived(unavailable ? 'Runtime' : data.runtimeDetail?.runtime.label ?? data.runtimeId);
  let notice = $state<HTMLDivElement>();
  let disposed = false;
  onDestroy(() => { disposed = true; });
  let showPublicKey = $state(false);
  let revealedPublicKey = $state<string | null>(null);
  let publicKey = $state('');
  let displayName = $state('');
  let endpoint = $state('');
  let editingMetadata = $state(false);
  let deleteRuntimeConfirmation = $state('');
  let busyAction = $state<'metadata' | 'trust' | 'revoke' | 'reveal' | 'copy' | 'delete' | 'test' | null>(null);
  let fieldError = $state<string | null>(null);
  let deleteRuntimeError = $state<string | null>(null);
  let requestError = $state<string | null>(null);
  let successMessage = $state<string | null>(null);
  let replacementFingerprint = $state<string | null>(null);
  let replacementFingerprintError = $state<string | null>(null);
  let connectionResult = $state<RuntimeConnectionTestResponse | null>(null);
  let connectionError = $state<string | null>(null);
  let fingerprintGeneration = 0;
  const routeFence = new RuntimeTrustRouteFence();
  let routeGeneration = 0;

  $effect(() => {
    const nextGeneration = routeFence.enter(data.runtimeId);
    if (nextGeneration === routeGeneration) return;
    routeGeneration = nextGeneration;
    fingerprintGeneration += 1;
    connectionResult = null;
    connectionError = null;
    showPublicKey = false;
    revealedPublicKey = null;
    publicKey = '';
    displayName = data.runtimeDetail?.runtime.label ?? '';
    endpoint = data.runtimeDetail?.endpoint ?? '';
    editingMetadata = false;
    deleteRuntimeConfirmation = '';
    busyAction = null;
    fieldError = null;
    deleteRuntimeError = null;
    requestError = null;
    successMessage = null;
    replacementFingerprint = null;
    replacementFingerprintError = null;
  });

  $effect(() => {
    const key = publicKey.trim();
    const generation = ++fingerprintGeneration;
    replacementFingerprint = null;
    replacementFingerprintError = null;
    if (!key) return;
    void previewRuntimePublicKeyFingerprint(key).then(
      (fingerprint) => {
        if (generation === fingerprintGeneration) replacementFingerprint = fingerprint;
      },
      (error) => {
        if (generation === fingerprintGeneration) {
          replacementFingerprintError = error instanceof Error
            ? error.message
            : String(error);
        }
      },
    );
  });

  function trustAction(status: RuntimeTrustKeyStatus): TrustAction {
    if (status === 'unconfigured') return 'create';
    if (status === 'revoked') return 'reactivate';
    return 'replace';
  }

  function actionLabel(action: TrustAction): string {
    switch (action) {
      case 'create': return 'Create Workspace trust';
      case 'replace': return 'Replace trusted key';
      case 'reactivate': return 'Reactivate with this key';
    }
  }

  function formatTimestamp(value: string | null | undefined): string {
    if (!value) return '—';
    const parsed = new Date(value);
    return Number.isNaN(parsed.getTime()) ? value : parsed.toLocaleString();
  }

  function utf8Bytes(value: string): number {
    return new TextEncoder().encode(value).byteLength;
  }

  async function testConnection(): Promise<void> {
    const bindingId = data.runtimeDetail?.runtime.management.binding?.binding_id;
    if (busyAction !== null || !bindingId) return;
    const operation = routeFence.capture(data.runtimeId);
    const workspaceId = data.workspaceId;
    busyAction = 'test';
    connectionResult = null;
    connectionError = null;
    try {
      const result = await testRuntimeConnection(workspaceId, operation.runtimeId);
      if (!isCurrentRoute(operation) || workspaceId !== data.workspaceId ||
        result.binding_id !== data.runtimeDetail?.runtime.management.binding?.binding_id) return;
      connectionResult = result;
    } catch (error) {
      if (isCurrentRoute(operation) && workspaceId === data.workspaceId) {
        connectionError = error instanceof Error ? error.message : String(error);
      }
    } finally {
      if (isCurrentRoute(operation) && workspaceId === data.workspaceId) busyAction = null;
    }
  }

  async function reloadAuthority(): Promise<void> {
    await refreshPageData();
  }

  function isCurrentRoute(operation: RuntimeTrustRouteOperation): boolean {
    return !disposed && routeFence.isCurrent(operation, data.runtimeId);
  }

  // 全体のinvalidateではWorkspace失敗時にこの画面ごと破棄される。
  // 競合の確認は詳細と権限の読取りに限定し、以前の値やエラー本文を表示しない。
  async function reloadTrust(reason: RuntimeTrustConflictKind, auth: TrustAuth): Promise<void> {
    const source = routeData;
    const { workspaceId, runtimeId } = source;
    const request = { source, reason, auth, state: 'loading' } as const;
    recovery = request;
    deleteRuntimeConfirmation = '';
    deleteRuntimeError = null;
    showPublicKey = false;
    revealedPublicKey = null;
    connectionResult = null;
    connectionError = null;
    // 409や読取りの待機中に別タブで認証が変わった場合、元の操作に新主体の結果を結合しない。
    function current(): boolean {
      if (disposed || recovery !== request || routeData !== source) return false;
      if (!changed(auth)) return true;
      publicKey = '';
      recovery = { ...request, state: 'session-changed' };
      return false;
    }
    await tick();
    if (!disposed && recovery === request) notice?.focus();
    if (!current()) return;
    const init: RequestInit = { cache: 'no-store', signal: AbortSignal.timeout(30000) };
    const detail = await _loadRuntimeDetail(fetch, workspaceId, runtimeId, init);
    if (!current()) return;
    const workspace = detail.data && await loadJson(
      fetch, workspaceApiPath(workspaceId, '/workspace'), init, parseWorkspaceResponse,
      { diagnosticLabel: 'Workspace API', maxResponseBytes: 1024 * 1024 },
    );
    if (!current()) return;
    const session = workspace?.data && await loadWhoami(init.signal ?? undefined).catch(() => null);
    if (!current()) return;
    if (!detail.data || workspace?.data?.workspace_id !== workspaceId || !session) {
      publicKey = '';
      recovery = { ...request, state: 'failed' };
      return;
    }
    if (!session.actor || !auth.session?.actor ||
        session.authentication_reference !== auth.session.authentication_reference ||
        session.actor.account_id !== auth.session.actor.account_id ||
        session.actor.user_id !== auth.session.actor.user_id) {
      publicKey = '';
      recovery = { ...request, state: 'session-changed' };
      return;
    }
    if (!workspace.data.permissions.manage_runtimes) publicKey = '';
    if (!editingMetadata || !workspace.data.permissions.manage_runtimes) {
      displayName = detail.data.runtime.label;
      endpoint = detail.data.endpoint ?? '';
      editingMetadata = false;
    }
    recovery = {
      source, reason, auth, state: 'loaded',
      fresh: { ...source, workspace: workspace.data, runtimeDetail: detail.data, runtimeDetailError: null },
    };
  }

  function cancelRuntimeMetadataEdit(): void {
    displayName = data.runtimeDetail?.runtime.label ?? '';
    endpoint = data.runtimeDetail?.endpoint ?? '';
    editingMetadata = false;
    requestError = null;
  }

  async function saveRuntimeMetadata(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (busyAction !== null || !data.runtimeDetail) return;

    requestError = null;
    successMessage = null;
    const normalizedDisplayName = displayName.trim();
    const normalizedEndpoint = endpoint.trim();
    if (!normalizedDisplayName) {
      requestError = 'Enter a Runtime label.';
      return;
    }
    if (!normalizedEndpoint) {
      requestError = 'Enter the Runtime endpoint.';
      return;
    }

    const operation = routeFence.capture(data.runtimeId);
    busyAction = 'metadata';
    try {
      await updateRemoteRuntime(data.workspaceId, operation.runtimeId, {
        display_name: normalizedDisplayName,
        endpoint: normalizedEndpoint,
      });
      if (!isCurrentRoute(operation)) return;
      successMessage = 'Runtime settings were updated.';
      editingMetadata = false;
      await reloadAuthority();
    } catch (error) {
      if (!isCurrentRoute(operation)) return;
      requestError = error instanceof Error ? error.message : 'Runtime settings update failed.';
    } finally {
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }

  async function saveTrustKey(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (busyAction !== null || !data.runtimeDetail) return;

    fieldError = null;
    requestError = null;
    successMessage = null;

    const key = publicKey.trim();
    if (!key) {
      fieldError = 'Enter the Runtime public key.';
      return;
    }
    if (utf8Bytes(key) > 16 * 1024) {
      fieldError = 'Public key must be at most 16 KiB of UTF-8 text.';
      return;
    }
    if (replacementFingerprintError) {
      fieldError = replacementFingerprintError;
      return;
    }
    if (!replacementFingerprint) {
      fieldError = 'Wait for the replacement fingerprint preview before saving.';
      return;
    }

    const trust = data.runtimeDetail.trust_key;
    const action = trustAction(trust.status);

    const operation = routeFence.capture(data.runtimeId);
    const auth = captureAuth();
    if (conflict?.state === 'loaded') recovery = { ...conflict, state: 'dismissed' };
    busyAction = 'trust';
    try {
      const binding = data.runtimeDetail.runtime.management.binding;
      if (!binding || !data.runtimeDetail.endpoint) {
        throw new RuntimeTrustRequestError(
          'The Runtime binding and authoritative endpoint are required.',
        );
      }
      await createRemoteRuntime(data.workspaceId, {
        public_bundle: {
          identity_id: operation.runtimeId,
          public_key: key,
        },
        display_name: data.runtimeDetail.runtime.label,
        endpoint: data.runtimeDetail.endpoint,
        expected_binding_id: binding.binding_id,
      });
      if (!isCurrentRoute(operation)) return;
      publicKey = '';
      showPublicKey = false;
      revealedPublicKey = null;
      successMessage = action === 'create'
        ? 'Workspace trust was created.'
        : action === 'replace'
        ? 'The trusted Runtime key was replaced.'
        : 'Workspace trust was reactivated.';
      await reloadAuthority();
    } catch (error) {
      if (!isCurrentRoute(operation)) return;
      if (error instanceof RuntimeTrustConflictError) {
        await reloadTrust(error.conflict.error, auth);
      } else if (error instanceof RuntimeTrustRequestError && error.field === 'public_key') {
        fieldError = error.message;
      } else {
        requestError = error instanceof Error ? error.message : 'Runtime trust update failed.';
      }
    } finally {
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }

  async function revokeTrust(): Promise<void> {
    if (busyAction !== null || !data.runtimeDetail) return;
    const trust = data.runtimeDetail.trust_key;
    if (trust.binding_id == null || trust.status !== 'active') {
      requestError = 'Only active Workspace trust can be revoked.';
      return;
    }
    if (!trust.fingerprint) {
      requestError = 'The authoritative fingerprint is unavailable. Reload before revoking trust.';
      return;
    }

    fieldError = null;
    requestError = null;
    successMessage = null;
    const operation = routeFence.capture(data.runtimeId);
    const auth = captureAuth();
    if (conflict?.state === 'loaded') recovery = { ...conflict, state: 'dismissed' };
    busyAction = 'revoke';
    const request: RevokeRuntimeTrustKeyRequest = {
      expected_binding_id: trust.binding_id,
    };

    try {
      await revokeRuntimeTrustKey(
        data.workspaceId,
        operation.runtimeId,
        request,
        trust.fingerprint,
        trust.fingerprint,
      );
      if (!isCurrentRoute(operation)) return;
      publicKey = '';
      showPublicKey = false;
      revealedPublicKey = null;
      successMessage = 'Workspace trust was revoked.';
      await reloadAuthority();
    } catch (error) {
      if (!isCurrentRoute(operation)) return;
      if (error instanceof RuntimeTrustConflictError) {
        await reloadTrust(error.conflict.error, auth);
      } else {
        requestError = error instanceof Error ? error.message : 'Runtime trust revoke failed.';
      }
    } finally {
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }

  function sameSession(request: Removal, session: TrustAuth['session']) {
    const original = request.auth.session;
    return !changed(request.auth) && original?.actor && session?.actor &&
      original.authentication_reference === session.authentication_reference &&
      original.actor.account_id === session.actor.account_id && original.actor.user_id === session.actor.user_id;
  }

  $effect(() => browserSession.subscribe((snapshot) => {
    if (attempt && !sameSession(attempt, snapshot.kind === 'ready' ? snapshot.value : null)) {
      access = 'unavailable';
    }
  }));

  function inactive(request: Removal) {
    return disposed || attempt !== request;
  }

  async function canShow(request: Removal): Promise<boolean> {
    if (inactive(request)) return false;
    access = 'checking';
    try {
      const signal = AbortSignal.timeout(15000);
      const { workspaceId } = request.source;
      const workspace = parseWorkspaceResponse(await readRemovalSnapshot(workspaceApiPath(workspaceId, '/workspace'), signal));
      const session = parseWhoamiResponse(await readRemovalSnapshot('/api/auth/whoami', signal));
      if (inactive(request)) return false;
      if (workspace.workspace_id === workspaceId && workspace.permissions.manage_runtimes && sameSession(request, session)) {
        access = 'verified';
        return true;
      }
    } catch { /* 権限を確認できない場合も以前の情報は表示しない。 */ }
    if (!inactive(request)) access = 'unavailable';
    return false;
  }

  async function checkRegistration(request: Removal) {
    if (access === 'checking' || attempt !== request) return;
    access = 'checking';
    inspection = '';
    const { workspaceId, runtimeId } = request.source;
    let current = 'The current registration could not be verified.';
    try {
      const path = workspaceApiPath(workspaceId, `/runtimes/${encodeURIComponent(runtimeId)}`);
      const detail = parseWorkspaceRuntimeDetail(await readRemovalSnapshot(path, AbortSignal.timeout(15000)));
      const binding = detail.trust_key.binding_id;
      if (detail.workspace_id === workspaceId && detail.runtime.runtime_id === runtimeId &&
          binding && binding === detail.runtime.management.binding?.binding_id) {
        current = binding === request.binding ? 'The original registration is present.' : 'A different registration is present.';
      }
    } catch (error) {
      if (error instanceof RuntimeRemovalError && (error.status === 401 || error.status === 403)) {
        if (!inactive(request)) access = 'unavailable';
        return;
      }
    }
    if (await canShow(request) && !inactive(request)) inspection = current;
  }

  async function deleteRegistration(): Promise<void> {
    if (busyAction !== null || attempt || !data.runtimeDetail || !data.workspace.permissions.manage_runtimes) return;
    const runtime = data.runtimeDetail.runtime;
    if (runtime.management.built_in) return;
    if (deleteRuntimeConfirmation.trim() !== data.runtimeId) {
      deleteRuntimeError = 'Enter the Runtime ID exactly to confirm deletion.';
      return;
    }
    const trust = data.runtimeDetail.trust_key;
    if (!trust.binding_id || trust.binding_id !== runtime.management.binding?.binding_id) {
      deleteRuntimeError = 'The Runtime registration could not be verified. Reload before removal.';
      return;
    }
    const operationId = crypto.randomUUID();
    const request = { source: data, auth: captureAuth(), operationId, binding: trust.binding_id };
    removal = request;
    receipt = inspection = '';
    navigationFailed = false;
    access = 'checking';
    deleteRuntimeConfirmation = '';
    busyAction = 'delete';
    await tick();
    outcome?.focus();
    try {
      if (!await canShow(request) || inactive(request)) return;
      access = 'checking';
      let result: string;
      let succeeded = false;
      try {
        await removeRemoteRuntime(data.workspaceId, data.runtimeId, {
          operation_id: request.operationId,
          expected_binding_id: trust.binding_id,
        });
        result = 'Registration removed (HTTP 200).';
        succeeded = true;
      } catch (error) {
        if (inactive(request)) return;
        if ((error instanceof RuntimeRemovalError || error instanceof RuntimeControlHttpError) &&
            (error.status === 401 || error.status === 403)) {
          access = error instanceof RuntimeRemovalError && error.issue === 'denied' ? 'denied' : 'unavailable';
          return;
        }
        result = removalNotice(error);
      }
      if (inactive(request)) return;
      receipt = result;
      if (!await canShow(request) || inactive(request) || !succeeded) return;
      try {
        await goto(`/w/${encodeURIComponent(request.source.workspaceId)}/settings/runtimes`, { replace: true });
      } catch {
        if (inactive(request)) return;
        navigationFailed = true;
        access = 'checking';
        await canShow(request);
      }
    } finally {
      if (!inactive(request)) busyAction = null;
    }
  }

  async function togglePublicKeyReveal(): Promise<void> {
    if (showPublicKey) {
      showPublicKey = false;
      revealedPublicKey = null;
      return;
    }
    if (busyAction !== null) return;
    const operation = routeFence.capture(data.runtimeId);
    busyAction = 'reveal';
    requestError = null;
    successMessage = null;
    try {
      const response = await revealRuntimeTrustKey(data.workspaceId, operation.runtimeId);
      if (!isCurrentRoute(operation)) return;
      revealedPublicKey = response.public_key;
      showPublicKey = true;
    } catch (error) {
      if (!isCurrentRoute(operation)) return;
      requestError = error instanceof Error ? error.message : 'Public key reveal failed.';
    } finally {
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }

  async function copyPublicKey(): Promise<void> {
    if (busyAction !== null) return;
    const operation = routeFence.capture(data.runtimeId);
    busyAction = 'copy';
    requestError = null;
    successMessage = null;
    try {
      const response = await revealRuntimeTrustKey(data.workspaceId, operation.runtimeId);
      if (!isCurrentRoute(operation)) return;
      await navigator.clipboard.writeText(response.public_key);
      if (!isCurrentRoute(operation)) return;
      successMessage = 'Public key copied.';
    } catch (error) {
      if (!isCurrentRoute(operation)) return;
      requestError = error instanceof Error
        ? error.message
        : 'The browser could not copy the public key.';
    } finally {
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }
</script>

<svelte:head>
  <title>{title} · Runtime Settings · Yoi Workspace</title>
  <meta name="description" content="Runtime identity and Workspace trust settings" />
</svelte:head>

<section class="runtime-detail-page" aria-labelledby="runtime-detail-heading">
  <header class="page-header-row">
    <div>
      <a class="inline-link" href={`/w/${encodeURIComponent(data.workspaceId)}/settings/runtimes`}>Runtimes</a>
      <h1 id="runtime-detail-heading">{title}</h1>
      {#if !unavailable || (attempt && access === 'verified')}<p><code>{data.runtimeId}</code></p>{/if}
    </div>
    {#if !unavailable}
      <a class="button-link" href={`/w/${encodeURIComponent(data.workspaceId)}/settings/runtimes/${encodeURIComponent(data.runtimeId)}/workdirs`}>
        Workdirs
      </a>
    {/if}
  </header>

  {#if attempt}
    <div class="runtime-detail-section" bind:this={outcome} tabindex="-1">
      <h2>Registration removal</h2>
      {#if access === 'denied'}
        <p class="section-state error" role="alert">Access denied. Reload the page to check your permissions.</p>
      {:else if access === 'unavailable'}
        <p class="section-state error" role="alert">Cannot verify access for the original session. Reload the page to check your permissions.</p>
        {#if receipt}
          <div class="settings-action-row">
            <button type="button" onclick={() => attempt && canShow(attempt)}>Check access</button>
          </div>
        {/if}
      {:else if access === 'checking'}
        <p class="section-state" role="status">{busyAction ? 'Checking removal…' : 'Checking current registration…'}</p>
      {:else}
        <p class="section-state" role="status">{receipt}</p>
        {#if navigationFailed}
          <p class="section-state error" role="alert">Could not open the Runtime list. Use the Runtimes link above.</p>
        {/if}
        <p>This result is only available on this page. Checking the current registration does not repeat or confirm the removal.</p>
        {#if inspection}<p class="section-state" role="status">{inspection}</p>{/if}
        <div class="settings-action-row">
          <button type="button" disabled={busyAction !== null} onclick={() => attempt && checkRegistration(attempt)}>Check current registration</button>
        </div>
      {/if}
    </div>
  {:else if conflict && conflict.state !== 'dismissed'}
    <div class="runtime-detail-section" bind:this={notice} tabindex="-1">
      <p class="section-state error" role="alert">Trust conflict: {conflict.reason === 'stale_binding'
        ? 'The Runtime binding changed.' : 'The key fingerprint is already in use.'}</p>
      <p class="section-state" role="status">
        {#if conflict.state === 'loading'}Reloading Runtime trust…
        {:else if conflict.state === 'loaded'}Runtime trust has been reloaded.
        {:else if conflict.state === 'session-changed'}Your session changed. Reload the page to check Runtime trust.
        {:else}Runtime trust could not be reloaded.{/if}
      </p>
      {#if conflict.state === 'failed'}
        <div class="settings-action-row">
          <button type="button" onclick={() => conflict && reloadTrust(conflict.reason, conflict.auth)}>Reload Runtime trust</button>
        </div>
      {:else if conflict.state === 'session-changed'}
        <div class="settings-action-row">
          <button type="button" onclick={() => location.reload()}>Reload page</button>
        </div>
      {/if}
    </div>
  {/if}

  {#if unavailable}
    <!-- Do not present pre-mutation detail as current. -->
  {:else if data.runtimeDetailError}
    <p class="section-state error">{data.runtimeDetailError}</p>
  {:else if !data.runtimeDetail}
    <p class="section-state">Loading Runtime…</p>
  {:else}
    {@const detail = data.runtimeDetail}
    {@const runtime = detail.runtime}
    {@const trust = detail.trust_key}
    {@const currentAction = trustAction(trust.status)}
    {@const latestResult = connectionResult?.workspace_id === data.workspaceId && connectionResult?.runtime_id === data.runtimeId && connectionResult?.binding_id === runtime.management.binding?.binding_id ? connectionResult : null}

    <section class="runtime-detail-section" aria-labelledby="runtime-identity-heading">
      <h2 id="runtime-identity-heading">Identity and binding</h2>
      <dl class="runtime-detail-grid">
        <div><dt>Runtime ID</dt><dd><code>{runtime.runtime_id}</code></dd></div>
        <div><dt>Kind</dt><dd>{runtime.kind}</dd></div>
        <div><dt>Endpoint</dt><dd>{detail.endpoint ?? 'Not configured'}</dd></div>
        <div><dt>Connection test</dt><dd>{runtime.management.binding?.revoked_at ? 'Revoked' : latestResult ? latestResult.status === 'compatible' ? 'Signed ping succeeded' : `Signed ping failed · ${latestResult.failure_kind}` : 'Not tested'}</dd></div>
        <div><dt>Runtime key status</dt><dd>{trust.status}</dd></div>
        <div><dt>Fingerprint</dt><dd><code>{trust.fingerprint ?? '—'}</code></dd></div>
        <div><dt>Created</dt><dd>{formatTimestamp(trust.created_at)}</dd></div>
        <div><dt>Updated</dt><dd>{formatTimestamp(trust.updated_at)}</dd></div>
        <div><dt>Revoked</dt><dd>{formatTimestamp(trust.revoked_at)}</dd></div>
      </dl>
      {#if runtime.management.config_managed && !runtime.management.binding?.revoked_at}
        <div class="settings-action-row">
          <button type="button" disabled={busyAction !== null} onclick={testConnection}>
            {busyAction === 'test' ? 'Testing…' : 'Test'}
          </button>
        </div>
      {/if}
      {#if latestResult}
        <p class="section-state" class:error={latestResult.status === 'failed'}>
          Checked {formatTimestamp(latestResult.checked_at)}
          {#each latestResult.diagnostics ?? [] as diagnostic}
            <span>{diagnostic.message}</span>
          {/each}
        </p>
      {/if}
      {#if connectionError}
        <p class="section-state error" role="alert">{connectionError}</p>
      {/if}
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
    </section>

    {#if data.workspace.permissions.manage_runtimes && !runtime.management.built_in}
      <section class="runtime-detail-section" aria-labelledby="runtime-settings-heading">
        <h2 id="runtime-settings-heading">Runtime settings</h2>
        {#if editingMetadata}
          <form class="runtime-trust-form" onsubmit={saveRuntimeMetadata}>
            <label for="runtime-display-name-input">Label</label>
            <input
              id="runtime-display-name-input"
              bind:value={displayName}
              autocomplete="off"
              disabled={busyAction !== null}
            />
            <label for="runtime-endpoint-input">Endpoint</label>
            <input
              id="runtime-endpoint-input"
              bind:value={endpoint}
              inputmode="url"
              autocomplete="url"
              spellcheck="false"
              disabled={busyAction !== null}
            />
            <div class="settings-action-row">
              <button type="submit" disabled={busyAction !== null}>
                {busyAction === 'metadata' ? 'Saving…' : 'Save Runtime settings'}
              </button>
              <button
                class="settings-secondary-action"
                type="button"
                onclick={cancelRuntimeMetadataEdit}
                disabled={busyAction !== null}
              >Cancel</button>
            </div>
          </form>
        {:else}
          <div class="settings-action-row">
            <button
              class="settings-secondary-action"
              type="button"
              onclick={() => (editingMetadata = true)}
              disabled={busyAction !== null}
            >Edit Runtime</button>
          </div>
        {/if}
      </section>

      <section class="runtime-detail-section" aria-labelledby="runtime-trust-heading">
        <h2 id="runtime-trust-heading">Workspace trust</h2>

        {#if trust.status !== 'unconfigured'}
          <div class="runtime-public-key-actions">
            <button
              type="button"
              class="secondary"
              disabled={busyAction !== null}
              onclick={togglePublicKeyReveal}
            >
              {busyAction === 'reveal' ? 'Loading…' : showPublicKey ? 'Hide public key' : 'Reveal public key'}
            </button>
            <button type="button" class="secondary" disabled={busyAction !== null} onclick={copyPublicKey}>
              {busyAction === 'copy' ? 'Copying…' : 'Copy public key'}
            </button>
          </div>
          {#if showPublicKey && revealedPublicKey}
            <pre class="runtime-public-key"><code>{revealedPublicKey}</code></pre>
          {/if}
        {/if}

        <form class="runtime-trust-form" onsubmit={saveTrustKey}>
          <label for="runtime-public-key-input">Runtime public key</label>
          <textarea
            id="runtime-public-key-input"
            bind:value={publicKey}
            rows="5"
            autocomplete="off"
            spellcheck="false"
            aria-describedby={fieldError ? 'runtime-public-key-error' : undefined}
            aria-invalid={fieldError ? 'true' : undefined}
            placeholder="yoi-ed25519-pub:v1:…"
          ></textarea>

          <dl class="runtime-trust-comparison">
            <div>
              <dt>Current fingerprint</dt>
              <dd><code>{trust.fingerprint ?? 'Not configured'}</code></dd>
            </div>
            <div>
              <dt>Replacement fingerprint</dt>
              <dd><code>{replacementFingerprint ?? 'Enter a valid public key'}</code></dd>
            </div>
          </dl>
          {#if replacementFingerprintError}
            <p class="field-error">{replacementFingerprintError}</p>
          {/if}

          {#if fieldError}
            <p id="runtime-public-key-error" class="field-error">{fieldError}</p>
          {/if}
          <div class="settings-action-row">
            <button type="submit" disabled={busyAction !== null}>
              {busyAction === 'trust' ? 'Saving…' : actionLabel(currentAction)}
            </button>
          </div>
        </form>

        <div class="runtime-revoke-row">
          <div>
            <strong>Revoke Workspace trust</strong>
            <p>Workspace trust only; this does not delete the Runtime process, Workers, or Workdirs.</p>
          </div>
          <button
            type="button"
            class="danger"
            disabled={busyAction !== null || trust.status !== 'active'}
            onclick={revokeTrust}
          >{busyAction === 'revoke' ? 'Revoking…' : 'Revoke trust'}</button>
        </div>

        {#if requestError}
          <p class="section-state error" role="alert">{requestError}</p>
        {/if}
        {#if successMessage}
          <p class="section-state success" role="status">{successMessage}</p>
        {/if}
      </section>
    {/if}

    <section class="runtime-detail-section" aria-labelledby="runtime-audit-heading">
      <h2 id="runtime-audit-heading">Recent trust audit</h2>
      {#if detail.recent_audit.length === 0}
        <p class="section-state">No trust changes are recorded.</p>
      {:else}
        <div class="runtime-audit-table-wrap">
          <table class="runtime-audit-table">
            <thead>
              <tr><th>Action</th><th>Fingerprint</th><th>Actor</th><th>Time</th></tr>
            </thead>
            <tbody>
              {#each detail.recent_audit as entry}
                <tr>
                  <td>{entry.action}</td>
                  <td><code>{entry.new_fingerprint ?? entry.old_fingerprint ?? '—'}</code></td>
                  <td><code>{entry.actor_account_id}</code></td>
                  <td>{formatTimestamp(entry.at)}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </section>

    {#if data.workspace.permissions.manage_runtimes && !runtime.management.built_in}
      <section class="runtime-detail-section runtime-danger-zone" aria-labelledby="runtime-delete-heading">
        <h2 id="runtime-delete-heading">Delete Runtime registration</h2>
        <p>
          The Backend removes Workspace trust and this Runtime registration as one guarded operation.
          Active Workers, Workdirs, pending create or removal work, configuration references,
          or another Workspace binding block the operation without changing trust.
        </p>
        <p class="section-state warning">
          This does not stop the Runtime process or delete its Workers or Workdirs.
        </p>
        <label for="runtime-delete-confirmation">Confirm Runtime ID</label>
        <input
          id="runtime-delete-confirmation"
          bind:value={deleteRuntimeConfirmation}
          autocomplete="off"
          spellcheck="false"
          disabled={busyAction !== null}
          placeholder={data.runtimeId}
        />
        <small>Enter <code>{data.runtimeId}</code> exactly.</small>
        {#if deleteRuntimeError}
          <p class="section-state error" role="alert">{deleteRuntimeError}</p>
        {/if}
        <div class="settings-action-row">
          <button
            type="button"
            class="danger"
            disabled={busyAction !== null || deleteRuntimeConfirmation.trim() !== data.runtimeId}
            onclick={deleteRegistration}
          >{busyAction === 'delete' ? 'Removing…' : 'Remove Runtime registration'}</button>
        </div>
      </section>
    {/if}
  {/if}
</section>
