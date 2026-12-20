<script lang="ts">
  // 接続テストはWorkspace／Runtime／現在bindingが一致する結果だけを表示する。
  // 同じpublic keyでも再登録したbindingへ古い成功を適用しない。route世代は遅延応答の
  // 除外用であり、binding identityやBackendの変更受理条件を代替しない。
  import { getContext, onDestroy, untrack } from 'svelte';
  import { loadJson, workspaceApiPath } from '#lib/workspace/api/http.ts';
  import { parseWorkspaceResponse } from '#lib/workspace/api/workspace-model.ts';
  import { dismissWorkspaceAlert, pushWorkspaceAlert } from '#lib/workspace/alerts/store.ts';
  import { RuntimeControlHttpError } from '#lib/workspace/failure/runtime-control.ts';
  import { AuthRequestError, loadWhoami } from '#lib/workspace/auth/api.ts';
  import { browserSession } from '#lib/workspace/auth/session-state.ts';
  import { _loadRuntimeDetail } from './+page.ts';
  import { goto } from '$app/navigation';
  import { RUNTIME_MANAGEMENT_SCOPE, type RuntimeManagementScope, type RuntimeManagementVisit, type TrustReceipt } from '#lib/workspace/settings/runtime-management-visit.svelte.ts';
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
    RuntimeManagementAccessDenied,
    RuntimeTrustConflictError,
    RuntimeRevocationObservationUnavailable,
    RuntimeRevocationUnresolved,
    RuntimeRegistrationUnresolved,
    RuntimeTrustRouteFence,
    RuntimeRemovalError,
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

  let { data: incoming }: { data: PageData } = $props();
  // 通常読取は親の認証から先に始まる。競合の検証が終わるまでに開始したものは
  // 遅着しても権限を戻せない。同じ刻みは先行扱い。別の認証への遷移は妨げない。
  let conflictRead = $state.raw<{ route: PageData; message: string; started: number; finished?: number } | null>(null);
  const routeData = $derived(conflictRead &&
    (conflictRead.finished === undefined || incoming.readStarted <= conflictRead.finished) &&
    incoming.workspaceId === conflictRead.route.workspaceId && incoming.runtimeId === conflictRead.route.runtimeId &&
    sameSession(conflictRead.route) ? conflictRead.route : incoming);
  let data = $derived(routeData);
  type Registration = { workspaceId: string; runtimeId: string; binding: string };
  function matchesRegistration(registration: Registration, detail: PageData['runtimeDetail']): boolean {
    return detail?.workspace_id === registration.workspaceId && detail.runtime.runtime_id === registration.runtimeId &&
      detail.runtime.management.binding?.binding_id === registration.binding && detail.trust_key.binding_id === registration.binding;
  }

  // 不明な結果の再DELETEと、世代条件のない設定更新は当該登録だけで抑止する。
  let pendingRemoval = $state.raw<Registration | null>(null);
  const removalLocked = $derived(pendingRemoval !== null && matchesRegistration(pendingRemoval, data.runtimeDetail));
  type OperationScope = Pick<PageData, 'workspaceId' | 'runtimeId' | 'generation' | 'authentication' | 'actor'>;
  const management = getContext<RuntimeManagementScope>(RUNTIME_MANAGEMENT_SCOPE);
  const ownerVisit = $derived(management.visit?.workspaceId === incoming.workspaceId &&
    management.visit.runtimeId === incoming.runtimeId ? management.visit : null);
  const trustReceipt = $derived(sameSession(data) ? ownerVisit?.trust ?? null : null);
  let trustRejection = $state.raw<{ scope: OperationScope; message: string } | null>(null);
  let denied = $state.raw<{ scope: OperationScope; message: string } | null>(null);
  // A same-session denial outlives ordinary reads, including a late owner projection from the parent.
  const accessDenial = $derived(denied && sameScope(denied.scope, incoming) ? denied : null);
  let hiddenDetail = $state.raw<PageData | null>(null);

  // GET establishes current detail only. It cannot settle an unknown outcome or revive a retired sender.
  const trustObservation = $derived.by(() => {
    const detail = data.runtimeDetail;
    const binding = detail?.runtime.management.binding;
    if (!trustReceipt || !detail || !binding || data.runtimeDetailError || data.readStarted <= trustReceipt.settledAt ||
        trustReceipt.retiredBindings.has(binding.binding_id) ||
        !matchesRegistration({ workspaceId: data.workspaceId, runtimeId: data.runtimeId, binding: binding.binding_id }, detail)) return null;
    const key = detail.trust_key;
    if (key.status === 'unconfigured' ||
        (key.status === 'revoked' ? !key.revoked_at || key.revoked_at !== binding.revoked_at : binding.revoked_at != null)) return null;
    if (trustReceipt.outcome === 'rejected') {
      return binding.binding_id === trustReceipt.rejectedBinding ? 'matching' : 'different';
    }
    const direct = trustReceipt.direct;
    if (binding.binding_id !== direct?.binding) return 'different';
    return key.status === direct.status && key.fingerprint === direct.fingerprint ? 'matching' : null;
  });
  // 親が先行しても、その待機中に競合を検証し終えることがある。親の古い認可で
  // 上書きせず、後から読んだ別登録や失権とも両立しない場合はどちらも採用しない。
  const inconsistent = $derived.by(() => {
    if (!conflictRead || routeData === incoming || hiddenDetail === data) return false;
    if (!incoming.workspace.permissions.manage_runtimes && data.workspace.permissions.manage_runtimes) return true;
    return incoming.detailStarted >= conflictRead.started &&
      (incoming.runtimeDetail?.trust_key.binding_id !== data.runtimeDetail?.trust_key.binding_id ||
        incoming.runtimeDetail?.runtime.management.binding?.binding_id !== data.runtimeDetail?.runtime.management.binding?.binding_id);
  });
  $effect(() => {
    if (inconsistent && conflictRead && sameSession(data)) {
      hiddenDetail = data;
      reportTrustFailure(conflictRead.message);
    }
  });
  // 表示中の通知の有無とは独立に、取得開始時の認証が失効した遅着詳細を除外する。
  const trustAuthorityBarrier = $derived(ownerVisit?.trustAuthorityBarrier ?? null);
  const trustAuthorityUnverified = $derived(trustAuthorityBarrier === 'checking' ||
    (trustAuthorityBarrier !== null && data.readStarted <= trustAuthorityBarrier));
  const authorityUnavailable = $derived(accessDenial !== null || ownerVisit?.detailDenied === true || trustAuthorityUnverified || incoming.runtimeDetailDenied || hiddenDetail === data || !sameSession(data) || inconsistent);
  const unavailable = $derived(authorityUnavailable || (trustReceipt !== null && !trustObservation));
  const manageAllowed = $derived(ownerVisit !== null && management.ready && !trustAuthorityUnverified && !accessDenial && !incoming.runtimeDetailDenied && incoming.workspace.permissions.manage_runtimes && data.workspace.permissions.manage_runtimes);
  const showTrustReceipt = $derived(trustReceipt !== null && !authorityUnavailable && manageAllowed);
  const visibleTrustRejection = $derived(trustRejection && !authorityUnavailable && manageAllowed &&
    sameScope(trustRejection.scope, incoming) && sameScope(trustRejection.scope, data) ? trustRejection : null);
  const title = $derived(unavailable ? 'Runtime' : data.runtimeDetail?.runtime.label ?? data.runtimeId);
  let disposed = false;
  onDestroy(() => { disposed = true; });
  let showPublicKey = $state(false);
  let revealedPublicKey = $state<string | null>(null);
  let publicKey = $state('');
  let draft = $state<(Registration & { displayName: string; endpoint: string }) | null>(null);
  let deleteRuntimeConfirmation = $state('');
  let busyAction = $state<'metadata' | 'trust' | 'revoke' | 'reveal' | 'copy' | 'delete' | 'test' | 'trust-check' | null>(null);
  const busy = $derived(busyAction !== null || !!ownerVisit?.trustWrite);
  let fieldError = $state<string | null>(null);
  let requestError = $state<string | null>(null);
  let successMessage = $state<string | null>(null);
  let replacementFingerprint = $state<string | null>(null);
  let replacementFingerprintError = $state<string | null>(null);
  let connectionResult = $state<RuntimeConnectionTestResponse | null>(null);
  let connectionError = $state<string | null>(null);
  let fingerprintGeneration = 0;
  const routeFence = new RuntimeTrustRouteFence();
  let previous: PageData | undefined;

  // query遷移や設定保存後も同じcomponentが残る。編集中の値を次の表示へ
  // 引き継ぐのは、本人・認証参照・登録・管理権限が連続している間だけ。
  $effect.pre(() => {
    const from = previous;
    previous = data;
    routeFence.enter(data.runtimeId);
    const sameTarget = from && from.workspaceId === data.workspaceId && from.runtimeId === data.runtimeId;
    const continuing = sameTarget && sameSession(from) && sameSession(data);
    const binding = from?.runtimeDetail?.runtime.management.binding?.binding_id;
    if (continuing && !unavailable && binding && from.runtimeDetail?.trust_key.binding_id === binding &&
        manageAllowed &&
        matchesRegistration({ workspaceId: from.workspaceId, runtimeId: from.runtimeId, binding }, data.runtimeDetail)) return;
    if (!sameTarget) busyAction = null;
    if (!continuing || !incoming.workspace.permissions.manage_runtimes || ownerVisit?.denied) successMessage = null;
    fingerprintGeneration += 1;
    connectionResult = null;
    connectionError = null;
    showPublicKey = false;
    revealedPublicKey = null;
    publicKey = '';
    draft = null;
    deleteRuntimeConfirmation = '';
    fieldError = null;
    requestError = null;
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
    if (!bindingId || !canSend('The connection test was not sent. Reload the page.')) return;
    const source = data;
    const operation = routeFence.capture(source.runtimeId);
    const workspaceId = source.workspaceId;
    busyAction = 'test';
    connectionResult = null;
    connectionError = null;
    try {
      const result = await testRuntimeConnection(workspaceId, operation.runtimeId);
      if (!isCurrentRoute(operation) || !currentMutation(source) || unavailable || !manageAllowed ||
        result.binding_id !== bindingId) return;
      connectionResult = result;
    } catch (error) {
      if (handleAccessDenial(error, source, operation)) return;
      if (isCurrentRoute(operation) && currentMutation(source) && !unavailable && manageAllowed) {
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

  function currentResult(source: PageData): boolean {
    if (disposed || source !== data || accessDenial || ownerVisit?.detailDenied || incoming.runtimeDetailDenied) return false;
    if (sameSession(source)) return true;
    hiddenDetail = source;
    reportDetail('Your session changed. Reload the page.');
    return false;
  }

  function canSend(message: string): boolean {
    if (busy || !manageAllowed) return false;
    if (!sameSession(data)) {
      hiddenDetail = data;
      reportDetail(message);
      return false;
    }
    if (unavailable) return false;
    clearDetailAlert();
    return true;
  }

  function canChangeTrust(): boolean {
    if (!canSend('Trust change was not sent. Reload the page.')) return false;
    const detail = data.runtimeDetail;
    if (detail && detail.trust_key.status !== 'unconfigured' &&
        detail.trust_key.binding_id !== detail.runtime.management.binding?.binding_id) {
      hiddenDetail = data;
      reportDetail('The Runtime registration could not be verified. Reload the page.');
      return false;
    }
    return true;
  }

  // 同じ本人の同じ登録なら、先行GETによるオブジェクト差替えは登録交代ではない。
  // これは登録に紐づく表示・再確認の条件であり、書込み結果の帰属条件ではない。
  function currentMutation(sent: PageData): boolean {
    if (sent !== data) {
      const { workspaceId, runtimeId } = sent;
      const binding = sent.runtimeDetail?.runtime.management.binding?.binding_id;
      if (!sameSession(sent) || !binding ||
          !matchesRegistration({ workspaceId, runtimeId, binding }, data.runtimeDetail)) return false;
    }
    return currentResult(data);
  }

  function scopeOf({ workspaceId, runtimeId, generation, authentication, actor }: PageData): OperationScope {
    return { workspaceId, runtimeId, generation, authentication, actor };
  }

  function sameScope(a: OperationScope, b: OperationScope): boolean {
    return a.workspaceId === b.workspaceId && a.runtimeId === b.runtimeId &&
      a.generation === b.generation && a.authentication === b.authentication &&
      a.actor?.account_id === b.actor?.account_id && a.actor?.user_id === b.actor?.user_id;
  }

  function currentOperation(source: PageData, operation: RuntimeTrustRouteOperation): boolean {
    return isCurrentRoute(operation) && sameScope(source, incoming) && sameScope(source, data) && sameSession(source);
  }

  function handleAccessDenial(error: unknown, source: PageData, operation: RuntimeTrustRouteOperation,
    sentBy?: RuntimeManagementVisit): boolean {
    let message: string;
    if (error instanceof RuntimeManagementAccessDenied) message = error.message;
    else if ((error instanceof RuntimeControlHttpError || error instanceof RuntimeRemovalError) &&
      (error.status === 401 || error.status === 403)) message = 'Access denied. Reload the page to verify Runtime management access.';
    else return false;
    const local = currentOperation(source, operation);
    const owner = sentBy ?? (local ? ownerVisit : null);
    if (owner && management.visit === owner) owner.deny({ detail: true });
    if (local) denied = { scope: scopeOf(source), message };
    return true;
  }

  // The write owns an in-memory visit slot, not the component lifetime. A parent
  // read failure can destroy this UI before the server response arrives.
  function beginTrustWrite() {
    const owner = ownerVisit;
    if (!owner || owner.denied || owner.trustWrite) return null;
    const token = {};
    owner.trustWrite = token;
    // A read-only visit cannot settle a write receipt or start another write,
    // but the started identity check can still withhold the old detail.
    const ownsRead = () => management.visit === owner && !owner.detailDenied && owner.trustWrite === token;
    return {
      owner,
      ownsRead,
      current: () => ownsRead() && !owner.denied,
      finish: () => { if (owner.trustWrite === token) owner.trustWrite = null; },
    };
  }

  type TrustWrite = NonNullable<ReturnType<typeof beginTrustWrite>>;
  function settleTrust(write: TrustWrite, senderBinding: string,
    action: TrustReceipt['action'], outcome: TrustReceipt['outcome'], message: string, direct: TrustReceipt['direct'] = null,
    rejectedBinding?: string): boolean {
    if (!write.current()) return false;
    const retiredBindings = new Set(write.owner.trust?.retiredBindings);
    if (outcome === 'rejected' ? rejectedBinding === undefined : senderBinding !== direct?.binding) {
      retiredBindings.add(senderBinding);
    }
    write.owner.trust = { action, retiredBindings, settledAt: performance.now(), outcome, message, direct, rejectedBinding };
    return true;
  }

  function reportTrustFailure(message: string) {
    reportDetail(`${message} Could not verify Runtime trust. Reload the page.`);
  }

  async function handleTrustConflict(source: PageData, operation: RuntimeTrustRouteOperation,
    write: TrustWrite, senderBinding: string, action: TrustReceipt['action'], reason: RuntimeTrustConflictKind): Promise<void> {
    if (!write.current()) return;
    const message = reason === 'stale_binding'
      ? 'The Runtime binding changed.' : 'The key fingerprint is already in use.';
    const change = action === 'revoke' ? 'revocation' : 'trust change';
    const rejected = `The earlier ${change} was rejected. ${message}`;
    if (!currentOperation(source, operation) || !manageAllowed) {
      // Do not start a read under unconfirmed authority. Retain the refusal and
      // require a post-verdict observation before showing the controls again.
      settleTrust(write, senderBinding, action, 'rejected', rejected, null,
        reason === 'stale_binding' ? undefined : senderBinding);
      return;
    }
    // The refusal belongs to the submitted operation. Only the sender's still-current
    // binding needs the conflict recheck; never fence, re-read, or replace its successor here.
    if (currentMutation(source)) {
      // Retain the rejection before starting the existing read sequence. Its
      // response may arrive after the layout has destroyed this component.
      settleTrust(write, senderBinding, action, 'rejected', rejected, null, senderBinding);
      return reloadTrust(message, write);
    }
    trustRejection = { scope: scopeOf(source), message: rejected };
  }

  async function reloadTrust(message: string, write: TrustWrite): Promise<void> {
    const read = { route: routeData, message, started: performance.now() };
    conflictRead = read;
    try {
      await verifyTrust(data, message, write);
    } finally {
      if (!disposed) conflictRead = { ...read, finished: performance.now() };
    }
  }

  async function verifyTrust(source: PageData, message: string, write: TrustWrite): Promise<void> {
    const { workspaceId, runtimeId } = source;
    hiddenDetail = source;
    publicKey = '';
    deleteRuntimeConfirmation = '';
    showPublicKey = false;
    revealedPublicKey = null;
    connectionResult = null;
    connectionError = null;
    reportDetail(message);

    // 詳細だけでは管理権限は分からず、どちらの応答にも認証参照はない。
    // 全体のinvalidate（catalog・repositoriesを含む）を重ねず、失敗した時点で打ち切る。
    const init: RequestInit = { cache: 'no-store', signal: AbortSignal.timeout(30000) };
    const readStarted = performance.now();
    const denied = (status?: number) => {
      if (status !== 401 && status !== 403) return false;
      if (!write.ownsRead()) return true;
      if (currentResult(source)) reportDetail('Could not verify Runtime trust: access denied. Reload the page.');
      write.owner.deny({ detail: true });
      return true;
    };
    const detailResult = await _loadRuntimeDetail(fetch, workspaceId, runtimeId, init);
    if (denied(detailResult.status)) return;
    const detail = detailResult.data;
    if (!currentResult(source)) return;
    if (!detail || detail.trust_key.binding_id !== detail.runtime.management.binding?.binding_id) return reportTrustFailure(message);
    const workspaceResult = await loadJson(
      fetch, workspaceApiPath(workspaceId, '/workspace'), init, parseWorkspaceResponse,
      { diagnosticLabel: 'Workspace API', maxResponseBytes: 1024 * 1024 },
    );
    if (denied(workspaceResult.status)) return;
    const canRenderWorkspace = currentResult(source);
    if (!write.ownsRead()) return;
    const workspace = workspaceResult.data;
    if (workspace?.workspace_id !== workspaceId) {
      if (canRenderWorkspace) reportTrustFailure(message);
      return;
    }
    const accessLost = !workspace.permissions.manage_runtimes;
    // A read-only response must be attributed to the sending visit even if
    // the old UI was destroyed. Never continue a positive projection for it.
    if (!accessLost && (!canRenderWorkspace || !write.current())) return;
    if (accessLost) {
      write.owner.trustAuthorityBarrier = 'checking';
      if (canRenderWorkspace) clearDetailAlert();
    }
    const session = await loadWhoami(init.signal ?? undefined).catch((error: unknown) => {
      if (error instanceof AuthRequestError) denied(error.status);
      return null;
    });
    const render = currentResult(source);
    if (!write.ownsRead()) return;
    if (!session) {
      write.owner.trustAuthorityBarrier = performance.now();
      if (render) clearDetailAlert();
      return;
    }
    if (!sameActor(source, session)) {
      // Retire the sender, not a replacement visit created by the new login.
      write.owner.deny({ detail: true });
      if (render) reportDetail('Your session changed. Reload the page.');
      return;
    }
    if (accessLost) {
      if (write.owner.trustAuthorityBarrier === 'checking') write.owner.trustAuthorityBarrier = null;
      write.owner.deny();
    }
    if (!render || (!accessLost && write.owner.denied)) return;
    if (accessLost) reportDetail('Runtime management access is no longer available.');
    data = { ...source, workspace, readStarted, detailStarted: readStarted, runtimeDetail: detail, runtimeDetailError: null };
  }

  function editRuntimeMetadata(): void {
    const { workspaceId, runtimeId, runtimeDetail } = data;
    const binding = runtimeDetail?.runtime.management.binding?.binding_id;
    if (!runtimeDetail || !binding || binding !== runtimeDetail.trust_key.binding_id || removalLocked ||
        unavailable || !manageAllowed || !sameSession(data) || busy) return;
    draft = { workspaceId, runtimeId, binding, displayName: runtimeDetail.runtime.label, endpoint: runtimeDetail.endpoint ?? '' };
  }

  function cancelRuntimeMetadataEdit(): void {
    draft = null;
    requestError = null;
  }

  async function saveRuntimeMetadata(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (removalLocked || !draft || !matchesRegistration(draft, data.runtimeDetail) ||
        !canSend('Settings were not sent. Reload the page.')) return;
    const source = data;

    requestError = null;
    successMessage = null;
    const normalizedDisplayName = draft.displayName.trim();
    const normalizedEndpoint = draft.endpoint.trim();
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
      if (!currentMutation(source)) return;
      successMessage = 'Runtime settings were updated.';
      draft = null;
      await reloadAuthority();
    } catch (error) {
      if (handleAccessDenial(error, source, operation) || !currentMutation(source) || !manageAllowed) return;
      requestError = error instanceof Error ? error.message : 'Runtime settings update failed.';
    } finally {
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }

  function registrationUnresolved(error: unknown): RuntimeRegistrationUnresolved | null {
    if (error instanceof RuntimeRegistrationUnresolved) return error;
    // The verified Problem supplies a public cause, not proof of the POST's save outcome.
    if (error instanceof RuntimeControlHttpError && error.status >= 500 && error.receipt.kind === 'problem') {
      return new RuntimeRegistrationUnresolved('unknown', error.message);
    }
    return null;
  }

  async function saveTrustKey(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (!data.runtimeDetail || !canChangeTrust()) return;
    const detail = data.runtimeDetail;
    const source = data;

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

    const trust = detail.trust_key;
    const action = trustAction(trust.status);
    const fingerprint = replacementFingerprint;
    const binding = detail.runtime.management.binding;
    if (!binding || !detail.endpoint) {
      requestError = 'The Runtime binding and authoritative endpoint are required.';
      return;
    }

    const operation = routeFence.capture(source.runtimeId);
    const write = beginTrustWrite();
    if (!write) return;
    trustRejection = null;
    busyAction = 'trust';
    try {
      const observed = await createRemoteRuntime(source.workspaceId, {
        public_bundle: { identity_id: operation.runtimeId, public_key: key },
        display_name: detail.runtime.label,
        endpoint: detail.endpoint,
        expected_binding_id: binding.binding_id,
      });
      const next = observed.management.binding;
      const unchanged = action === 'replace' && next?.binding_id === binding.binding_id && trust.fingerprint === fingerprint;
      if (!next || (next.binding_id === binding.binding_id && !unchanged)) throw new RuntimeRegistrationUnresolved('unknown');
      const message = unchanged ? 'Workspace trust was already using this key.'
        : action === 'create' ? 'Workspace trust was created.'
        : action === 'replace' ? 'The trusted Runtime key was replaced.'
        : 'Workspace trust was reactivated.';
      if (settleTrust(write, binding.binding_id, action, 'confirmed', message,
        { binding: next.binding_id, status: 'active', fingerprint }) && currentOperation(source, operation) && showTrustReceipt) await refreshTrustObservation();
    } catch (error) {
      if (handleAccessDenial(error, source, operation, write.owner)) return;
      if (error instanceof RuntimeTrustConflictError) return await handleTrustConflict(source, operation, write, binding.binding_id, action, error.conflict.error);
      const unresolved = registrationUnresolved(error);
      if (unresolved) {
        settleTrust(write, binding.binding_id, action, unresolved.outcome === 'unknown' ? 'unknown' : 'confirmed', unresolved.message);
        return;
      }
      if (!isCurrentRoute(operation) || !currentMutation(source) || !manageAllowed) return;
      if (error instanceof RuntimeTrustRequestError && error.field === 'public_key') {
        fieldError = error.message;
      } else {
        requestError = error instanceof Error ? error.message : 'Runtime trust update failed.';
      }
    } finally {
      write.finish();
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }

  async function revokeTrust(): Promise<void> {
    if (!data.runtimeDetail || !canChangeTrust()) return;
    const source = data;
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
    const write = beginTrustWrite();
    if (!write) return;
    trustRejection = null;
    busyAction = 'revoke';
    const request: RevokeRuntimeTrustKeyRequest = {
      expected_binding_id: trust.binding_id,
    };

    try {
      const observed = await revokeRuntimeTrustKey(
        source.workspaceId, operation.runtimeId, request, trust.fingerprint, trust.fingerprint,
      );
      if (settleTrust(write, request.expected_binding_id, 'revoke', 'confirmed', 'Workspace trust was revoked.',
        { binding: observed.trust_key.binding_id, status: 'revoked', fingerprint: trust.fingerprint }) && currentOperation(source, operation) && showTrustReceipt) await refreshTrustObservation();
    } catch (error) {
      if (handleAccessDenial(error, source, operation, write.owner)) return;
      if (error instanceof RuntimeTrustConflictError) return await handleTrustConflict(source, operation, write, request.expected_binding_id, 'revoke', error.conflict.error);
      if (error instanceof RuntimeRevocationObservationUnavailable) {
        settleTrust(write, request.expected_binding_id, 'revoke', 'confirmed', 'Workspace trust was revoked.');
        return;
      }
      if (error instanceof RuntimeRevocationUnresolved) {
        settleTrust(write, request.expected_binding_id, 'revoke', 'unknown', error.message);
        return;
      }
      if (!isCurrentRoute(operation) || !currentMutation(source) || !manageAllowed) return;
      requestError = error instanceof Error ? error.message : 'Runtime trust revoke failed.';
    } finally {
      write.finish();
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }

  async function refreshTrustObservation(): Promise<void> {
    try {
      await reloadAuthority();
    } catch {
      // A failed or superseded read cannot erase a receipt or re-admit a retired binding.
    }
  }

  async function checkCurrentTrust(): Promise<void> {
    if (busy || !showTrustReceipt || !sameSession(data)) return;
    const operation = routeFence.capture(data.runtimeId);
    busyAction = 'trust-check';
    try {
      await refreshTrustObservation();
    } finally {
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }

  function sameActor(source: PageData, session: Awaited<ReturnType<typeof loadWhoami>>): boolean {
    return !!session.actor && session.authentication_reference === source.authentication &&
      session.actor.account_id === source.actor?.account_id && session.actor.user_id === source.actor?.user_id;
  }

  function sameSession(source: PageData): boolean {
    const session = browserSession.snapshot;
    return source.generation !== null && source.generation === browserSession.verifiedGeneration &&
      session.kind === 'ready' && sameActor(source, session.value);
  }

  let detailAlert: string | undefined;
  function clearDetailAlert() {
    if (detailAlert) dismissWorkspaceAlert(detailAlert);
    detailAlert = undefined;
  }

  function reportDetail(message: string, title = 'Runtime settings') {
    clearDetailAlert();
    detailAlert = pushWorkspaceAlert('error', message, { title });
  }

  function reportRemoval(message: string) {
    reportDetail(message, 'Runtime registration');
  }

  $effect(() => {
    // 通知はrouteの再取得・離脱時に破棄し、同一画面での詳細差替えでは残す。
    const source = routeData;
    const denial = accessDenial;
    const unsubscribe = browserSession.subscribe(() => {
      if (!sameSession(source)) {
        hiddenDetail = untrack(() => data);
        reportDetail('Your session changed. Reload the page.');
      }
    });
    if (sameSession(source) && denial) reportDetail(denial.message);
    return () => { unsubscribe(); clearDetailAlert(); };
  });

  async function deleteRegistration(): Promise<void> {
    if (busy || removalLocked || unavailable || !data.runtimeDetail ||
        !manageAllowed || data.runtimeDetail.runtime.management.built_in ||
        deleteRuntimeConfirmation.trim() !== data.runtimeId) return;
    const source = data;
    const { workspaceId, runtimeId } = source;
    const { runtime, trust_key: trust } = data.runtimeDetail;
    deleteRuntimeConfirmation = '';
    if (!sameSession(source)) {
      hiddenDetail = source;
      reportRemoval('Your session changed. Removal was not sent.');
      return;
    }
    if (!trust.binding_id || trust.binding_id !== runtime.management.binding?.binding_id) {
      reportRemoval('The Runtime registration could not be verified. Reload before removal.');
      return;
    }
    function current(): boolean {
      if (disposed || source !== data) return false;
      if (sameSession(source)) return true;
      hiddenDetail = source;
      reportRemoval('Your session changed. Cannot display the removal result.');
      return false;
    }
    clearDetailAlert();
    const operation = routeFence.capture(runtimeId);
    busyAction = 'delete';
    pendingRemoval = { workspaceId, runtimeId, binding: trust.binding_id };
    try {
      // 現在の所有権と登録条件はDELETE自体が検査する。
      try {
        await removeRemoteRuntime(workspaceId, runtimeId, {
          operation_id: crypto.randomUUID(),
          expected_binding_id: trust.binding_id,
        });
      } catch (error) {
        if (handleAccessDenial(error, source, operation) || !current()) return;
        // 登録交代後は世代条件のない設定更新も後継登録に届くため、旧詳細を使わせない。
        if (error instanceof RuntimeRemovalError && error.issue === 'stale_binding') hiddenDetail = source;
        // 一般の拒否は既定Runtimeの検査など、登録世代の照合前にも返る。
        // Workerによる拒否の両経路だけはexpected_binding_idの照合後に到達する。
        if (error instanceof RuntimeRemovalError && error.issue === 'active_workers') pendingRemoval = null;
        reportRemoval(removalNotice(error));
        return;
      }
      if (!current()) return;
      hiddenDetail = source;
      try {
        await goto(`/w/${encodeURIComponent(workspaceId)}/settings/runtimes`, { replace: true });
      } catch {
        if (current()) reportRemoval('Registration removed. Could not open the Runtime list. Use the Runtimes link.');
      }
    } finally {
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }

  async function togglePublicKeyReveal(): Promise<void> {
    if (showPublicKey) {
      showPublicKey = false;
      revealedPublicKey = null;
      return;
    }
    if (!canSend('The public key was not requested. Reload the page.')) return;
    const source = data;
    const operation = routeFence.capture(data.runtimeId);
    busyAction = 'reveal';
    requestError = null;
    successMessage = null;
    try {
      const response = await revealRuntimeTrustKey(data.workspaceId, operation.runtimeId);
      if (!currentResult(source) || unavailable || !manageAllowed) return;
      revealedPublicKey = response.public_key;
      showPublicKey = true;
    } catch (error) {
      if (handleAccessDenial(error, source, operation) || !currentResult(source) || !manageAllowed) return;
      requestError = error instanceof Error ? error.message : 'Public key reveal failed.';
    } finally {
      if (isCurrentRoute(operation)) busyAction = null;
    }
  }

  async function copyPublicKey(): Promise<void> {
    if (!canSend('The public key was not requested. Reload the page.')) return;
    const source = data;
    const operation = routeFence.capture(data.runtimeId);
    busyAction = 'copy';
    requestError = null;
    successMessage = null;
    try {
      const response = await revealRuntimeTrustKey(data.workspaceId, operation.runtimeId);
      if (!currentResult(source) || unavailable || !manageAllowed) return;
      await navigator.clipboard.writeText(response.public_key);
      if (!currentResult(source) || unavailable || !manageAllowed) return;
      successMessage = 'Public key copied.';
    } catch (error) {
      if (handleAccessDenial(error, source, operation) || !currentResult(source) || !manageAllowed) return;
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
      {#if !unavailable}<p><code>{data.runtimeId}</code></p>{/if}
    </div>
    {#if !unavailable}
      <a class="button-link" href={`/w/${encodeURIComponent(data.workspaceId)}/settings/runtimes/${encodeURIComponent(data.runtimeId)}/workdirs`}>
        Workdirs
      </a>
    {/if}
  </header>

  {#if visibleTrustRejection}
    <p class="section-state error" role="alert">{visibleTrustRejection.message}</p>
  {/if}

  {#if showTrustReceipt && trustReceipt}
    <p class="section-state" class:success={trustReceipt.outcome === 'confirmed'} class:warning={trustReceipt.outcome !== 'confirmed'} role="status">{trustReceipt.message}</p>
    {#if trustObservation === 'different'}
      <p class="section-state">Current details are for a different Runtime binding, not evidence of the earlier {trustReceipt.action === 'revoke' ? 'revocation' : 'trust change'}.</p>
    {:else if !trustObservation}
      {#if busy}
        <p class="section-state" role="status">Checking current Runtime details…</p>
      {:else}
        <p class="section-state" class:error={!!data.runtimeDetailError}>Current Runtime details could not be verified.</p>
      {/if}
      <button type="button" class="secondary" disabled={busy} onclick={checkCurrentTrust}>
        Check current Runtime details
      </button>
    {/if}
  {/if}

  {#if trustAuthorityUnverified}
    {#if trustAuthorityBarrier === 'checking'}
      <p class="section-state" role="status">Verifying Runtime management access…</p>
    {:else}
      <p class="section-state error" role="alert">Could not verify Runtime management access. Reload the page.</p>
    {/if}
  {:else if unavailable}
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
        <div><dt>Connection test</dt><dd>{runtime.management.binding?.revoked_at ? 'Revoked' : manageAllowed && latestResult ? latestResult.status === 'compatible' ? 'Signed ping succeeded' : `Signed ping failed · ${latestResult.failure_kind}` : 'Not tested'}</dd></div>
        <div><dt>Runtime key status</dt><dd>{trust.status}</dd></div>
        <div><dt>Fingerprint</dt><dd><code>{trust.fingerprint ?? '—'}</code></dd></div>
        <div><dt>Created</dt><dd>{formatTimestamp(trust.created_at)}</dd></div>
        <div><dt>Updated</dt><dd>{formatTimestamp(trust.updated_at)}</dd></div>
        <div><dt>Revoked</dt><dd>{formatTimestamp(trust.revoked_at)}</dd></div>
      </dl>
      {#if manageAllowed && trustObservation !== 'different' && runtime.management.config_managed && !runtime.management.binding?.revoked_at}
        <div class="settings-action-row">
          <button type="button" disabled={busy} onclick={testConnection}>
            {busyAction === 'test' ? 'Testing…' : 'Test'}
          </button>
        </div>
      {/if}
      {#if manageAllowed && latestResult}
        <p class="section-state" class:error={latestResult.status === 'failed'}>
          Checked {formatTimestamp(latestResult.checked_at)}
          {#each latestResult.diagnostics ?? [] as diagnostic}
            <span>{diagnostic.message}</span>
          {/each}
        </p>
      {/if}
      {#if manageAllowed && connectionError}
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

    {#if manageAllowed && !runtime.management.built_in}
      <section class="runtime-detail-section" aria-labelledby="runtime-settings-heading">
        <h2 id="runtime-settings-heading">Runtime settings</h2>
        {#if draft && matchesRegistration(draft, detail)}
          <form class="runtime-trust-form" onsubmit={saveRuntimeMetadata}>
            <label for="runtime-display-name-input">Label</label>
            <input
              id="runtime-display-name-input"
              bind:value={draft.displayName}
              autocomplete="off"
              disabled={busy || removalLocked}
            />
            <label for="runtime-endpoint-input">Endpoint</label>
            <input
              id="runtime-endpoint-input"
              bind:value={draft.endpoint}
              inputmode="url"
              autocomplete="url"
              spellcheck="false"
              disabled={busy || removalLocked}
            />
            <div class="settings-action-row">
              <button type="submit" disabled={busy || removalLocked}>
                {busyAction === 'metadata' ? 'Saving…' : 'Save Runtime settings'}
              </button>
              <button
                class="settings-secondary-action"
                type="button"
                onclick={cancelRuntimeMetadataEdit}
                disabled={busy}
              >Cancel</button>
            </div>
          </form>
        {:else}
          <div class="settings-action-row">
            <button
              class="settings-secondary-action"
              type="button"
              onclick={editRuntimeMetadata}
              disabled={busy || removalLocked || !trust.binding_id || trust.binding_id !== runtime.management.binding?.binding_id}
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
              disabled={busy}
              onclick={togglePublicKeyReveal}
            >
              {busyAction === 'reveal' ? 'Loading…' : showPublicKey ? 'Hide public key' : 'Reveal public key'}
            </button>
            <button type="button" class="secondary" disabled={busy} onclick={copyPublicKey}>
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
            <button type="submit" disabled={busy}>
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
            disabled={busy || trust.status !== 'active'}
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

    {#if manageAllowed && !runtime.management.built_in}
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
          disabled={busy || removalLocked}
          placeholder={data.runtimeId}
        />
        <small>Enter <code>{data.runtimeId}</code> exactly.</small>
        <div class="settings-action-row">
          <button
            type="button"
            class="danger"
            disabled={busy || removalLocked || deleteRuntimeConfirmation.trim() !== data.runtimeId}
            onclick={deleteRegistration}
          >{busyAction === 'delete' ? 'Removing…' : 'Remove Runtime registration'}</button>
        </div>
      </section>
    {/if}
  {/if}
</section>
