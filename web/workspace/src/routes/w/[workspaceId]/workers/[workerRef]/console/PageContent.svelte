<script lang="ts">
    import "#lib/workspace/composer/composer-shell.css";
    import JumpToLatest from "#lib/workspace/transcript/JumpToLatest.svelte";
    // transcriptの表示対象と操作対象を分離する。direct SubWorkerを閲覧しても、
    // Composerとrun controlはrouteの親Workerへ送る。表示切替で操作権限を変えない。
    import { invalidateAll } from "$app/navigation";
    import { tick, untrack, type SvelteComponent } from "svelte";
    import ConsoleLineItem from "#lib/workspace/console/ConsoleLineItem.svelte";
    import { captureTranscriptAnchor, restoreTranscriptAnchor, isNearTranscriptBottom, followTranscriptTail, observeTranscriptSize, type TranscriptAnchor } from "#lib/workspace/transcript/scroll.ts";
    import ConsoleTurnNavigation from "#lib/workspace/console/ConsoleTurnNavigation.svelte";
    import ConsoleDisplayStateView from "#lib/workspace/console/ConsoleDisplayState.svelte";
    import ConsoleTasks from "#lib/workspace/console/ConsoleTasks.svelte";
    import { namePastedImage } from "#lib/workspace/console/composer-paste.ts";
    import ComposerInput from "#lib/workspace/console/ComposerInput.svelte";
    import type { ComposerDraftSnapshot } from "#lib/workspace/console/composer-draft.ts";
    import {
        ComposerAdmissions,
        type ComposerAdmission,
        canDeliverComposerDraft,
        sendComposerDelivery,
        type ComposerDelivery,
    } from "#lib/workspace/console/composer-delivery.ts";
    import {
        buildComposerSegmentsRequest,
        type WorkerConsoleInputRequest,
    } from "#lib/workspace/console/composer-command.ts";
    import { FileCompletions } from "#lib/workspace/console/file-completions.ts";
    import {
        WorkerConfigClient, WorkerModelSettings, configValueLabel,
        type ModelSettingsSnapshot,
    } from "#lib/workspace/console/worker-config.ts";
    import WorkerRunStatus from "#lib/workspace/console/WorkerRunStatus.svelte";
    import WorkerContextStatus from "#lib/workspace/console/WorkerContextStatus.svelte";
    import { resolveWorkerControlShortcut } from "#lib/workspace/console/worker-control-shortcuts.ts";
    import {
        beginCancelAttempt,
        canStartNewCancellation,
        failCancelAttempt,
        settleCancelAttempt,
        cancelOperationPath,
        cancelRequestInit,
        cancelTargetKey,
        createCancelOperation,
        readCancelObservationToken,
        readCancelResult,
        type CancelAttempt,
        type CancelOperation,
    } from "#lib/workspace/console/cancel-operation.ts";
    import {
        consoleWorkerViews,
        createConsoleProjector,
        isConsoleProjectionEvent,
        mergeCommittedHistoryLines,
        projectConsoleLines,
        projectSessionHistoryEntries,
        resolveConsoleViewScrollTop,
        resolveConsoleWorkerView,
        type ConsoleEventInput,
        type ConsoleProjection,
        type ConsoleViewMode,
        type ConsoleViewScroll,
    } from "#lib/workspace/console/model.ts";
    import type {
        CompletionContext,
        Event as ProtocolEvent,
        Method as ProtocolMethod,
        PendingSubmissionsSnapshot,
        Segment,
        SessionToolAttachment,
    } from "#lib/generated/protocol.ts";
    import {
        MAX_FILES_PER_SUBMISSION,
        uploadAttachment,
        validateAttachmentFile,
        type ComposerAttachment,
    } from "#lib/workspace/console/composer-attachments.ts";
    import { pushWorkspaceAlert } from "#lib/workspace/alerts/store.ts";
    import {
        boundedConsoleReason,
        displayedConsoleSource,
        type ConsoleDisplaySource,
        type ConsoleDisplayState,
    } from "#lib/workspace/console/console-display-state.ts";
    import { workspaceApiPath } from "#lib/workspace/api/http.ts";
    import { subscribeInternalConsole } from "#lib/workspace/console/internal-subscription.ts";
    import { workspaceMultiplexer, type WorkspaceMultiplexerSubscription } from "#lib/workspace/multiplexer.ts";
    import {
        isCurrentWorkerSessionRequest,
        resolveWorkerSessionTarget,
        workerSessionAction,
        workerSessionRequestInit,
        type WorkerSessionObservation,
        type WorkerSessionRequestIdentity,
        type WorkerSessionTarget,
    } from "#lib/workspace/session-observation.ts";
    import {
        applyConsoleHistoryPage,
        CONSOLE_HISTORY_PAGE_TURNS,
        beginConsoleHistoryRequest,
        conversationTurnPreviewsFromLines,
        emptyConsoleHistoryState,
        failConsoleHistoryRequest,
        historyEntries,
        setConsoleHistoryTopEdge,
        shouldLoadHistoryAtTop,
        type ConsoleHistoryState,
    } from "#lib/workspace/console/history.ts";
    import { receiveHistoryPage } from "#lib/workspace/console/history-response.ts";
    import type { TurnNavigationItem } from "#lib/workspace/console/turn-navigation.ts";
    import type { Diagnostic, Worker } from "#lib/workspace/sidebar/types.ts";

    type Props = {
        data: {
            workspaceId: string;
            runtimeId: string | null;
            workerId: string | null;
            worker: Worker | null;
            workerError: string | null;
        };
    };

    let { data }: Props = $props();

    const workspaceId = $derived(data.workspaceId);
    const runtimeId = $derived(data.runtimeId);
    const workerId = $derived(data.workerId);

    function workerApiPath(path: string): string {
        return workspaceApiPath(workspaceId, path);
    }

    let worker = $state<Worker | null>(untrack(() => data.worker));
    let liveWorkerState = $state<string | null>(
        untrack(() => data.worker?.state ?? null),
    );
    let workerError = $state<string | null>(untrack(() => data.workerError));
    type ComposerInputHandle = {
        snapshot(): ComposerDraftSnapshot;
        closeCompletion(): void;
        focus(): void;
        containsTarget(target: EventTarget | null): boolean;
        cursor(): number;
        replaceRange(from: number, to: number, content: string): void;
        insertSegment(segment: Segment, cleanup?: boolean): boolean;
        reserveUpload(fileName: string): number | null;
        completeUpload(key: number, segment: Segment): boolean;
        cancelUpload(key: number): void;
        clear(acceptedTypedResources?: boolean): void;
        restoreSegments(
            segments: readonly Segment[],
            preserveExactText?: boolean,
            ownStagedUploads?: boolean,
        ): void;
    };

    type ComposerDraftCache = {
        segments: Segment[];
        preserveExactText: boolean;
    };

    const EMPTY_DRAFT: ComposerDraftSnapshot = {
        document: "",
        content: "",
        segments: [],
        pastes: [],
        textPastes: [],
    };

    let draft = $state<ComposerDraftSnapshot>(EMPTY_DRAFT);
    let attachments = $state<ComposerAttachment[]>([]);
    let nextAttachmentId = 1;
    const stagedAttachmentPaths = new Map<string, string>();
    const uploadReservations = new Map<number, number>();
    let fileInput: HTMLInputElement | null = null;
    let isDraggingFiles = $state(false);
    const admissions = new ComposerAdmissions();
    let admission = $state.raw<ComposerAdmission | null>(null);
    let sending = $state(false);

    function syncAdmission() {
        admission = admissions.get(activeComposerTargetKey);
        sending = admission !== null && admission.status !== "rejected";
    }

    function admissionDisconnected(targetKey = activeComposerTargetKey) {
        admissions.disconnected(targetKey);
        syncAdmission();
    }

    async function retryAdmission() {
        if (!(await beforeModelRun())) return;
        const retry = admissions.retry(activeComposerTargetKey);
        if (!retry || protocolState !== "open") return;
        syncAdmission();
        try {
            sendProtocolMethod(retry.method);
        } catch (error) {
            admissionDisconnected();
            reportComposerError(error instanceof Error ? error.message : String(error));
        }
    }
    let rewindEntryId = $state<string | null>(null);
    let rewindApplying = $state(false);
    let rewindLoadingEarlier = false;
    let protocolState = $state<"connecting" | "open" | "closed" | "error">(
        "connecting",
    );
    let consoleDisplayState = $state<ConsoleDisplayState>({
        kind: "loading",
        stage: "session",
    });
    let protocolSubscription: WorkspaceMultiplexerSubscription | null = null;
    const configClient = new WorkerConfigClient((method) => sendProtocolMethod(method));
    const modelSettings = new WorkerModelSettings(configClient, (snapshot) => { modelConfig = snapshot; });
    let modelConfig = $state.raw<ModelSettingsSnapshot>(modelSettings.snapshot());
    let configRunWaiting = $state(false);
    const modelChoices = $derived(modelConfig.descriptor?.choices.filter(choice => typeof choice.value === "string") ?? []);
    const selectedModel = $derived(modelConfig.requested ?? modelConfig.current?.pending ?? modelConfig.current?.effective ?? "");

    async function beforeModelRun(): Promise<boolean> {
        if (configRunWaiting) return false;
        configRunWaiting = true;
        const targetKey = activeComposerTargetKey;
        try {
            const ready = await modelSettings.beforeRun();
            if (targetKey !== activeComposerTargetKey || protocolState !== "open") return false;
            if (!ready) reportComposerError("Model configuration is not confirmed. Refresh model settings or resolve the failure before sending or continuing.");
            return ready;
        } finally {
            configRunWaiting = false;
        }
    }
    let pendingSubmissions = $state<PendingSubmissionsSnapshot>({

        notification_count: 0,
        head_id: null,
        submissions: [],
    });
    let pendingSubmissionItems = $derived(pendingSubmissions.submissions ?? []);
    const fileCompletions = new FileCompletions((prefix, request_id) => sendProtocolMethod({
        method: "list_completions", params: { kind: "file", prefix, request_id },
    }));
    const featureCompletions = new FileCompletions((prefix, request_id) => sendProtocolMethod({
        method: "list_completions", params: { kind: "feature", prefix, request_id },
    }));
    const featureArgumentCompletions = new Map<string, FileCompletions>();

    function completionContextKey(context: CompletionContext): string {
        return JSON.stringify([context.invocation, context.argument ?? null]);
    }

    function featureArgumentCompletionLane(context: CompletionContext): FileCompletions {
        const key = completionContextKey(context);
        let lane = featureArgumentCompletions.get(key);
        if (!lane) {
            lane = new FileCompletions((prefix, request_id) => sendProtocolMethod({
                method: "list_completions",
                params: { kind: "feature_argument", prefix, context, request_id },
            }));
            featureArgumentCompletions.set(key, lane);
        }
        return lane;
    }
    let streamDiagnostics = $state<Diagnostic[]>([]);
    let workerDetailsOpen = $state(false);
    let taskPaneOpen = $state(false);
    let selectedWorkerViewSessionId = $state<string | null>(null);
    let internalDisplayState = $state<ConsoleDisplayState>({ kind: "loading", stage: "snapshot" });
    let internalReload = $state(0);
    let workerViewSelectionGeneration = 0;
    let consoleViewMode = $state<ConsoleViewMode>("overview");
    let consoleBodyElement = $state<HTMLElement | null>(null);
    let turnNavigationElement = $state<HTMLElement | null>(null);
    let composerInputElement = $state<
        (SvelteComponent & ComposerInputHandle) | null
    >(null);
    const composerDrafts = new Map<string, ComposerDraftCache>();
    let activeComposerTargetKey = $state(untrack(() =>
        runtimeId && workerId ? `${workspaceId}:${runtimeId}:${workerId}` : "",
    ));
    let autoFollowConsole = $state(true);
    const consoleViewScroll = new Map<string, ConsoleViewScroll>();
    const CONSOLE_BOTTOM_THRESHOLD_PX = 48;
    const consoleProjector = createConsoleProjector();
    let consoleProjection = $state.raw<ConsoleProjection>(
        consoleProjector.snapshot(),
    );
    let historyByView = $state.raw<Record<string, ConsoleHistoryState>>({});
    const pendingHistoryRefreshes = new Set<string>();
    let pendingObservationEvents: ConsoleEventInput[] = [];
    let pendingInitialSnapshotApplication: {
        eventId: string;
        token: number;
        source: ConsoleDisplaySource;
    } | null = null;
    let protocolEventSequence = 0;
    let pendingStreamDiagnostics: Diagnostic[] = [];
    let observationFlushHandle: number | null = null;
    let nextReloadToken = 0;
    let reloadToken = $state(0);

    type ConsoleTarget = WorkerSessionTarget;
    let cancellations = $state.raw<Record<string, CancelAttempt>>({});
    let cancellationHistory = $state.raw<Record<string, CancelAttempt[]>>({});
    let preparingCancellation = $state.raw<string[]>([]);
    const consoleTarget = $derived(
        resolveWorkerSessionTarget(workspaceId, runtimeId, workerId),
    );
    const cancellationKey = $derived(consoleTarget ? cancelTargetKey(consoleTarget) : "");
    const cancellation = $derived(cancellations[cancellationKey] ?? null);
    const cancellationPreparing = $derived(preparingCancellation.includes(cancellationKey));
    const controlAlertId = $derived(
        `worker-console-control:${runtimeId ?? "unresolved"}:${workerId ?? "unresolved"}`,
    );

    const workerViews = $derived(consoleWorkerViews(consoleProjection));
    const selectedWorkerView = $derived(
        resolveConsoleWorkerView(
            consoleProjection,
            selectedWorkerViewSessionId,
        ),
    );
    const selectedConsoleProjection = $derived(selectedWorkerView.console);
    const selectedDisplayState = $derived(selectedWorkerViewSessionId === null
        ? consoleDisplayState
        : internalDisplayState.kind === "ready" && selectedWorkerView.retained
        ? { kind: "ready" as const, source: "retained" as const }
        : internalDisplayState);
    function retrySelectedConsole() {
        if (selectedWorkerViewSessionId === null) retryConsoleLoad();
        else internalReload += 1;
    }
    const selectedHistoryKey = $derived(
        JSON.stringify([workspaceId, runtimeId, workerId, selectedWorkerViewSessionId]),
    );
    const selectedHistory = $derived(
        historyByView[selectedHistoryKey] ?? emptyConsoleHistoryState(),
    );
    const selectedAttachmentSessionId = $derived(
        selectedWorkerView.sessionId ?? selectedHistory.sessionId,
    );
    function attachmentUrl(attachment: SessionToolAttachment): string | null {
        if (!runtimeId || !workerId || !selectedAttachmentSessionId) return null;
        return workerApiPath(
            `runtimes/${encodeURIComponent(runtimeId)}/workers/${encodeURIComponent(workerId)}` +
            `/sessions/${encodeURIComponent(selectedAttachmentSessionId)}` +
            `/attachments/${encodeURIComponent(attachment.attachment_id)}`,
        );
    }
    const committedHistoryLines = $derived(
        projectSessionHistoryEntries(
            historyEntries(selectedHistory),
            selectedConsoleProjection.cwd,
        ),
    );
    const lines = $derived(
        projectConsoleLines(
            mergeCommittedHistoryLines(
                committedHistoryLines,
                selectedConsoleProjection.lines,
            ),
            consoleViewMode,
        ),
    );
    const turnNavigationItems = $derived(
        conversationTurnPreviewsFromLines(lines),
    );
    const rewindEntries = $derived(lines.filter((line) => line.kind === "user" && line.entryId));
    const tasks = $derived(selectedConsoleProjection.tasks);
    const diagnostics = $derived(
        mergeDiagnostics(worker?.diagnostics ?? [], streamDiagnostics),
    );
    const workerState = $derived(
        liveWorkerState ?? (worker?.state === "stopped" ? "stopped" : "loading"),
    );
    const workerRunning = $derived(workerState === "running");
    const workerPaused = $derived(workerState === "paused");
    const canSendComposerControl = $derived(protocolState === "open" && !sending && !rewindApplying);
    const canUploadAttachments = $derived(consoleTarget !== null);
    const draftHasText = $derived(draft.content.trim().length > 0);
    const draftHasAttachments = $derived(
        attachments.length > 0 || draft.segments.some((segment) => segment.kind === "uploaded_file"),
    );
    const canSubmitDraft = $derived(
        canDeliverComposerDraft({
            delivery: "submit",
            workerState,
            protocolOpen: protocolState === "open",
            sending: sending || rewindApplying || configRunWaiting,
            hasText: draftHasText,
            hasAttachments: draftHasAttachments,
        }),
    );
    const canQueueDraft = $derived(
        canDeliverComposerDraft({
            delivery: "queue",
            workerState,
            protocolOpen: protocolState === "open",
            sending: sending || rewindApplying || configRunWaiting,
            hasText: draftHasText,
            hasAttachments: draftHasAttachments,
        }),
    );
    const canNotifyDraft = $derived(
        canDeliverComposerDraft({
            delivery: "notify",
            workerState,
            protocolOpen: protocolState === "open",
            sending: sending || rewindApplying || configRunWaiting,
            hasText: draftHasText,
            hasAttachments: draftHasAttachments,
        }),
    );
    const canStopFromComposer = $derived(workerRunning && consoleTarget !== null && !cancellation && !cancellationPreparing);
    const composerSubmitDisabled = $derived(
        rewindEntryId ? !canSendComposerControl : workerRunning ? !canStopFromComposer : workerPaused ? !canNotifyDraft : !canSubmitDraft,
    );

    async function getJson<T>(path: string): Promise<T> {
        const response = await fetch(path);
        if (!response.ok) {
            throw new Error(`GET ${path} failed: ${response.status}`);
        }
        return response.json() as Promise<T>;
    }

    function mainHistoryKey(target: ConsoleTarget): string {
        return JSON.stringify([target.workspaceId, target.runtimeId, target.workerId, null]);
    }

    function historyStateFor(key: string): ConsoleHistoryState {
        return historyByView[key] ?? emptyConsoleHistoryState();
    }

    function setHistoryState(key: string, state: ConsoleHistoryState) {
        historyByView = { ...historyByView, [key]: state };
    }

    async function requestHistoryPage(
        target: ConsoleTarget,
        key: string,
        cursor: string | null,
        token: number,
    ) {
        const started = beginConsoleHistoryRequest(historyStateFor(key), cursor);
        if (!started) return;
        setHistoryState(key, started);

        const anchors = cursor === null ? null : captureHistoryAnchors();
        const query = new URLSearchParams({ limit: String(CONSOLE_HISTORY_PAGE_TURNS) });
        if (cursor !== null) query.set("cursor", cursor);
        const path = workspaceApiPath(target.workspaceId,
            `/runtimes/${encodeURIComponent(target.runtimeId)}/workers/${encodeURIComponent(target.workerId)}/session/history?${query}`,
        );
        try {
            const response = await fetch(path, {
                credentials: "same-origin",
                cache: "no-store",
                redirect: "error",
                signal: AbortSignal.timeout(30000),
                headers: { accept: "application/json" },
            });
            const payload = await receiveHistoryPage(response, target, cursor);
            if (token !== reloadToken || mainHistoryKey(target) !== key) return;
            if (pendingHistoryRefreshes.has(key)) return;
            if ("error" in payload) {
                setHistoryState(
                    key,
                    failConsoleHistoryRequest(historyStateFor(key), payload.error),
                );
                return;
            }
            setHistoryState(
                key,
                applyConsoleHistoryPage(historyStateFor(key), payload.page, cursor),
            );
            await tick();
            restoreHistoryAnchors(anchors);
        } catch {
            if (
                token !== reloadToken ||
                mainHistoryKey(target) !== key ||
                pendingHistoryRefreshes.has(key)
            )
                return;
            setHistoryState(
                key,
                failConsoleHistoryRequest(
                    historyStateFor(key),
                    "History request could not be completed.",
                ),
            );
        } finally {
            const refreshAgain = token === reloadToken && pendingHistoryRefreshes.delete(key);
            if (
                refreshAgain &&
                token === reloadToken &&
                mainHistoryKey(target) === key
            ) {
                const stale = historyStateFor(key);
                setHistoryState(key, {
                    ...stale,
                    status: stale.turns.length > 0 ? "ready" : "idle",
                    error: null,
                    requestedCursor: null,
                });
                void requestHistoryPage(target, key, null, token);
            }
        }
    }

    type HistoryAnchor = TranscriptAnchor;
    type HistoryAnchors = {
        transcript: HistoryAnchor | null;
        navigation: HistoryAnchor | null;
    };

    const captureElementAnchor = captureTranscriptAnchor;

    function captureHistoryAnchors(): HistoryAnchors {
        return {
            transcript: captureElementAnchor(
                consoleBodyElement,
                "[data-console-line-id]",
                "consoleLineId",
            ),
            navigation: captureElementAnchor(
                turnNavigationElement,
                "[data-turn-id]",
                "turnId",
            ),
        };
    }

    const restoreElementAnchor = restoreTranscriptAnchor;

    function restoreHistoryAnchors(anchors: HistoryAnchors | null) {
        if (!anchors) return;
        restoreElementAnchor(
            consoleBodyElement,
            `[data-console-line-id="${CSS.escape(anchors.transcript?.id ?? "")}"]`,
            anchors.transcript,
        );
        restoreElementAnchor(
            turnNavigationElement,
            `[data-turn-id="${CSS.escape(anchors.navigation?.id ?? "")}"]`,
            anchors.navigation,
        );
    }

    function loadEarlierHistory() {
        const target = consoleTarget;
        if (!target || selectedWorkerViewSessionId !== null) return;
        const key = mainHistoryKey(target);
        const state = historyStateFor(key);
        if (!state.hasMore || !state.cursor) return;
        void requestHistoryPage(target, key, state.cursor, reloadToken);
    }

    function retryHistoryLoad() {
        const target = consoleTarget;
        if (!target || selectedWorkerViewSessionId !== null) return;
        const key = mainHistoryKey(target);
        const state = historyStateFor(key);
        void requestHistoryPage(
            target,
            key,
            state.retryCursor,
            reloadToken,
        );
    }

    function fenceCurrentHistoryForRewind() {
        const target = consoleTarget;
        if (!target) return;
        const key = mainHistoryKey(target);
        const current = historyStateFor(key);
        const loading = current.status === "loading";
        const reset = emptyConsoleHistoryState();
        setHistoryState(key, {
            ...reset,
            status: loading ? "loading" : "idle",
            requestedCursor: loading ? current.requestedCursor : null,
            topEdgeArmed: current.topEdgeArmed,
        });
        if (loading) pendingHistoryRefreshes.add(key);
    }

    function refreshCurrentHistory() {
        const target = consoleTarget;
        if (!target) return;
        const key = mainHistoryKey(target);
        if (historyStateFor(key).status === "loading") {
            pendingHistoryRefreshes.add(key);
            return;
        }
        void requestHistoryPage(target, key, null, reloadToken);
    }

    function handleHistoryTopEdge(atTop: boolean) {
        if (selectedWorkerViewSessionId !== null) return;
        const key = selectedHistoryKey;
        const state = historyStateFor(key);
        if (shouldLoadHistoryAtTop(state, atTop)) {
            loadEarlierHistory();
        } else if (!atTop) {
            const rearmed = setConsoleHistoryTopEdge(state, false);
            if (rearmed !== state) setHistoryState(key, rearmed);
        }
    }

    function jumpToConversationTurn(item: TurnNavigationItem) {
        const line = lines.find(
            (candidate) => candidate.entryId === item.lineId || candidate.id === item.lineId,
        );
        const target = line
            ? consoleBodyElement?.querySelector(
                `[data-console-line-id="${CSS.escape(line.id)}"]`,
            )
            : null;
        if (target instanceof HTMLElement && line) {
            selectConsoleTurn(line.id);
        }
    }

    async function loadWorker(target: ConsoleTarget, token: number) {
        workerError = null;
        try {
            const payload = await getJson<Worker>(
                workspaceApiPath(
                    target.workspaceId,
                    `/runtimes/${encodeURIComponent(target.runtimeId)}/workers/${encodeURIComponent(target.workerId)}`,
                ),
            );
            if (token !== reloadToken) return;
            worker = payload;
            liveWorkerState = payload.state;
        } catch (error) {
            if (token !== reloadToken) return;
            workerError =
                error instanceof Error ? error.message : String(error);
            worker = null;
            liveWorkerState = null;
        }
    }

    function advanceReloadToken(): number {
        // A request from the previous view cannot finish a new generation,
        // including when A is selected again before its old GET settles.
        pendingHistoryRefreshes.clear();
        untrack(() => {
            for (const [key, state] of Object.entries(historyByView)) {
                if (state.status === "loading") {
                    setHistoryState(key, {
                        ...state,
                        status: "idle",
                        requestedCursor: null,
                    });
                }
            }
        });
        nextReloadToken += 1;
        reloadToken = nextReloadToken;
        return nextReloadToken;
    }

    function beginConsoleLoad(reason = "Waiting for a fresh conversation snapshot.") {
        const source = displayedConsoleSource(consoleDisplayState);
        consoleDisplayState = source
            ? {
                kind: "stale",
                source,
                phase: "reconnecting",
                reason: boundedConsoleReason(reason, "Reconnecting to live updates."),
            }
            : { kind: "loading", stage: "session" };
        protocolState = "connecting";
    }

    function waitForInitialSnapshot() {
        if (displayedConsoleSource(consoleDisplayState) === null) {
            consoleDisplayState = { kind: "loading", stage: "snapshot" };
        }
    }

    function completeInitialSnapshot(
        token: number,
        source: ConsoleDisplaySource,
    ) {
        if (token !== reloadToken) return;
        consoleDisplayState = { kind: "ready", source };
    }

    function showConsoleUnavailable(message: string) {
        const reason = boundedConsoleReason(
            message,
            "The Worker Session is not available.",
        );
        const source = displayedConsoleSource(consoleDisplayState);
        consoleDisplayState = source
            ? { kind: "stale", source, phase: "disconnected", reason }
            : { kind: "unavailable", reason };
    }

    function showConsoleFailure(message?: string) {
        const reason = boundedConsoleReason(
            message,
            "The Worker Session connection ended before a snapshot was received.",
        );
        const source = displayedConsoleSource(consoleDisplayState);
        consoleDisplayState = source
            ? { kind: "stale", source, phase: "disconnected", reason }
            : { kind: "failed", reason };
    }

    function showConsoleReconnecting(message?: string) {
        const source = displayedConsoleSource(consoleDisplayState);
        if (!source) return;
        consoleDisplayState = {
            kind: "stale",
            source,
            phase: "reconnecting",
            reason: boundedConsoleReason(
                message,
                "Waiting for a fresh conversation snapshot.",
            ),
        };
    }

    function retryConsoleLoad() {
        if (displayedConsoleSource(consoleDisplayState) === null) {
            resetObservedEvents();
        }
        const target = consoleTarget;
        beginConsoleLoad();
        const token = advanceReloadToken();
        if (!target) {
            void invalidateAll();
            return;
        }
        if (!worker) void loadWorker(target, token);
    }

    function resetObservedEvents() {
        cancelObservationFlush();
        consoleProjection = consoleProjector.reset();
    }

    function cancelObservationFlush() {
        if (observationFlushHandle !== null) {
            window.cancelAnimationFrame(observationFlushHandle);
            observationFlushHandle = null;
        }
        pendingObservationEvents = [];
        pendingInitialSnapshotApplication = null;
        pendingStreamDiagnostics = [];
    }

    function scheduleObservationFlush() {
        if (observationFlushHandle !== null) {
            return;
        }
        observationFlushHandle = window.requestAnimationFrame(() => {
            flushObservationBatch();
        });
    }

    function flushObservationBatch() {
        observationFlushHandle = null;
        const eventBatch = pendingObservationEvents;
        const initialSnapshotApplication = pendingInitialSnapshotApplication;
        const diagnosticBatch = pendingStreamDiagnostics;
        pendingObservationEvents = [];
        pendingInitialSnapshotApplication = null;
        pendingStreamDiagnostics = [];

        if (eventBatch.length > 0) {
            consoleProjection = consoleProjector.append(eventBatch);
            liveWorkerState = consoleProjection.status === "shutdown"
                ? "shutdown"
                : workerStateFromSnapshot(consoleProjection.workerState);
            if (
                eventBatch.some((event) => !event.internalSessionId && event.event.event === "rewind_applied")
            ) {
                fenceCurrentHistoryForRewind();
            }
            if (
                eventBatch.some((event) => !event.internalSessionId && (
                    event.event.event === "snapshot" ||
                    event.event.event === "segment_rotated" ||
                    event.event.event === "rewind_applied" ||
                    event.event.event === "user_message" ||
                    event.event.event === "run_end" ||
                    event.event.event === "session_entry_committed"
                ))
            ) {
                refreshCurrentHistory();
            }
            if (
                initialSnapshotApplication &&
                eventBatch.some(
                    (event) => event.eventId === initialSnapshotApplication.eventId,
                )
            ) {
                completeInitialSnapshot(
                    initialSnapshotApplication.token,
                    initialSnapshotApplication.source,
                );
            }
        }

        if (diagnosticBatch.length > 0) {
            streamDiagnostics = [...streamDiagnostics, ...diagnosticBatch];
        }
    }

    function handleIncomingProtocolEvent(
        payload: ProtocolEvent,
        initialSnapshot?: { token: number; source: ConsoleDisplaySource },
    ) {
        handleProtocolCommandEvent(payload);
        if (protocolState === "open" && (payload.event === "snapshot" || payload.event === "greeting" ||
            (payload.event === "config_result" && payload.data.request_id === "" &&
                payload.data.result.kind === "value" && payload.data.result.state.key === "core.model") ||
            (payload.event === "session_entry_committed" && payload.data.entry.kind === "config_applied"))) {
            void modelSettings.refresh();
        }
        if (payload.event === "rewind_applied") {
            rewindApplying = false;
            rewindEntryId = null;
            if (draft.segments.length === 0 && attachments.length === 0) {
                composerInputElement?.restoreSegments(payload.data.input);
            } else {
                pushWorkspaceAlert(
                    "info",
                    "Rewind restored Session history but kept the non-empty Composer unchanged.",
                    { id: controlAlertId, title: "Rewind" },
                );
            }
        }
        if (payload.event === "snapshot") {
            pendingSubmissions = payload.data.session.pending_submissions;
        } else if (payload.event === "segment_rotated") {
            pendingSubmissions = payload.data.session.pending_submissions;
        } else if (payload.event === "pending_submissions_changed") {
            pendingSubmissions = payload.data.pending;
        }
        if (payload.event === "error") {
            queueObservationDiagnostic({
                code: payload.data.code,
                severity: "error",
                message: payload.data.message,
            });
        }
        if (!isConsoleProjectionEvent(payload)) {
            return;
        }

        const eventId = `protocol-${++protocolEventSequence}`;
        const observedAtMs = Date.now();
        pendingObservationEvents.push({
            eventId,
            event: payload,
            observedAtMs,
        });
        if (initialSnapshot && payload.event === "snapshot") {
            pendingInitialSnapshotApplication = {
                eventId,
                token: initialSnapshot.token,
                source: initialSnapshot.source,
            };
        }
        scheduleObservationFlush();
    }

    function queueObservationDiagnostic(diagnostic: Diagnostic) {
        pendingStreamDiagnostics.push(diagnostic);
        scheduleObservationFlush();
    }

    function handleComposerKeydown(event: KeyboardEvent) {
        if (handleRewindKeydown(event)) return;
        if (event.key === "PageUp" || event.key === "PageDown") {
            event.preventDefault();
            scrollConsoleByPage(event.key === "PageDown" ? 1 : -1);
        }
    }

    function scrollConsoleByPage(direction: 1 | -1) {
        if (!consoleBodyElement) {
            return;
        }
        consoleBodyElement.scrollBy({
            top: direction * Math.max(consoleBodyElement.clientHeight * 0.86, 1),
            behavior: "auto",
        });
    }

    function sendControl(method: ProtocolMethod, label: string) {
        try {
            sendProtocolMethod(method);
            pushWorkspaceAlert(
                "info",
                `${label} sent through Worker protocol.`,
                { id: controlAlertId, title: "Worker control" },
            );
        } catch (error) {
            const message = error instanceof Error ? error.message : String(error);
            pushWorkspaceAlert("error", message, {
                id: controlAlertId,
                title: "Worker control failed",
            });
        }
    }

    let nextWorkerCommandId = 1;

    function lifecycleMethod(
        command: "pause" | "resume" | "compact",
    ): ProtocolMethod | null {
        const state = consoleProjection.workerState;
        if (!state) {
            reportComposerError("Worker state snapshot is not available; reconnect before sending control.");
            return null;
        }
        const commandId = Math.max(
            nextWorkerCommandId,
            state.last_command_id + 1,
        );
        nextWorkerCommandId = commandId + 1;
        const envelope = {
            command_id: commandId,
        };
        switch (command) {
            case "pause":
                return { method: "pause", params: { command: envelope } };
            case "resume":
                return { method: "resume", params: { command: envelope } };
            case "compact":
                return { method: "compact", params: { command: envelope } };
        }
    }

    async function requestCancellation(operation: CancelOperation, lookupOnly: boolean) {
        const key = operation.targetKey;
        const previous = cancellations[key];
        if (previous?.busy) return;
        const attempt = beginCancelAttempt(operation, previous ?? null, lookupOnly);
        cancellations = { ...cancellations, [key]: attempt };
        try {
            const response = await fetch(cancelOperationPath(operation, lookupOnly), cancelRequestInit(operation));
            const result = await readCancelResult(response, operation.request.request_id);
            cancellations = { ...cancellations, [key]: settleCancelAttempt(attempt, result) };
        } catch (error) {
            cancellations = { ...cancellations, [key]: failCancelAttempt(attempt, error, lookupOnly) };
        }
    }

    async function startCancellation() {
        const target = consoleTarget;
        if (!target) return;
        const key = cancelTargetKey(target);
        if (cancellations[key] || preparingCancellation.includes(key)) return;
        preparingCancellation = [...preparingCancellation, key];
        try {
            // Obtain the current fence from Backend details, not the WS state snapshot.
            const detailsPath = workspaceApiPath(target.workspaceId,
                `/runtimes/${encodeURIComponent(target.runtimeId)}/workers/${encodeURIComponent(target.workerId)}`);
            const observation = await readCancelObservationToken(await fetch(detailsPath, {
                credentials: "same-origin", headers: { accept: "application/json" },
            }));
            if (consoleTarget === null || cancelTargetKey(consoleTarget) !== key) return;
            const operation = createCancelOperation(target, observation, crypto.randomUUID());
            // Save before dispatch. All further reconciliation uses this exact body and path.
            await requestCancellation(operation, false);
        } catch {
            if (consoleTarget && cancelTargetKey(consoleTarget) === key) {
                pushWorkspaceAlert("error", "Could not obtain the current cancellation fence or request identity. No cancellation request was sent.", {
                    id: controlAlertId, title: "Worker cancellation",
                });
            }
        } finally {
            preparingCancellation = preparingCancellation.filter((candidate) => candidate !== key);
        }
    }

    function allowNewCancellation() {
        if (!cancellation || !canStartNewCancellation(cancellation)) return;
        cancellationHistory = { ...cancellationHistory,
            [cancellationKey]: [...(cancellationHistory[cancellationKey] ?? []), cancellation] };
        const next = { ...cancellations };
        delete next[cancellationKey];
        cancellations = next;
    }

    async function sendWorkerControl(command: "pause" | "cancel" | "resume") {
        if (command === "resume" && (!(await beforeModelRun()) || !workerPaused)) return;
        if (command === "cancel") {
            void startCancellation();
            return;
        }
        const label = command[0].toUpperCase() + command.slice(1);
        const method = lifecycleMethod(command);
        if (method) sendControl(method, label);
    }

    function isEditableTarget(target: EventTarget | null): boolean {
        return (
            target instanceof HTMLInputElement ||
            target instanceof HTMLTextAreaElement ||
            target instanceof HTMLSelectElement ||
            (target instanceof HTMLElement && target.isContentEditable)
        );
    }

    function targetHasSelection(target: EventTarget | null): boolean {
        if (
            target instanceof HTMLInputElement ||
            target instanceof HTMLTextAreaElement
        ) {
            return (
                target.selectionStart !== null &&
                target.selectionEnd !== null &&
                target.selectionStart !== target.selectionEnd
            );
        }
        return Boolean(window.getSelection()?.toString());
    }

    function handleWorkerControlShortcut(event: KeyboardEvent) {
        const composerFocused = composerInputElement?.containsTarget(event.target) ?? false;
        const command = resolveWorkerControlShortcut(event, {
            protocolOpen: protocolState === "open",
            running: workerRunning,
            paused: workerPaused,
            composerFocused,
            draftBlank: draft.content.trim().length === 0,
            editableTarget: isEditableTarget(event.target) && !composerFocused,
            hasSelection: targetHasSelection(event.target),
        });
        if (!command) return;

        event.preventDefault();
        event.stopPropagation();
        sendWorkerControl(command);
    }

    async function startRewindSelection(): Promise<void> {
        if (rewindApplying) return;
        const targetKey = activeComposerTargetKey;
        await selectConsoleWorkerView(null);
        if (activeComposerTargetKey !== targetKey) return;
        const target = rewindEntries.at(-1);
        if (!target?.entryId) {
            reportComposerError("No user input is loaded. Load earlier conversation to select a rewind point.");
            return;
        }
        composerInputElement?.clear();
        rewindEntryId = target.entryId;
        autoFollowConsole = false;
        await tick();
        if (rewindEntryId !== target.entryId) return;
        selectConsoleTurn(target.id);
        autoFollowConsole = false;
        composerInputElement?.focus();
    }

    async function moveRewindSelection(direction: -1 | 1): Promise<void> {
        if (!rewindEntryId || rewindApplying || rewindLoadingEarlier) return;
        const targetKey = activeComposerTargetKey;
        const selected = rewindEntryId;
        let index = rewindEntries.findIndex((entry) => entry.entryId === selected);
        if (index === 0 && direction === -1 && selectedHistory.hasMore && selectedHistory.cursor && consoleTarget) {
            rewindLoadingEarlier = true;
            try {
                await requestHistoryPage(consoleTarget, selectedHistoryKey, selectedHistory.cursor, reloadToken);
                await tick();
            } finally { rewindLoadingEarlier = false; }
            if (activeComposerTargetKey !== targetKey || rewindEntryId !== selected) return;
            index = rewindEntries.findIndex((entry) => entry.entryId === selected);
        }
        if (index < 0) { rewindEntryId = null; return; }
        const target = rewindEntries[Math.max(0, Math.min(rewindEntries.length - 1, index + direction))];
        rewindEntryId = target.entryId!;
        await tick();
        if (rewindEntryId !== target.entryId) return;
        selectConsoleTurn(target.id);
        autoFollowConsole = false;
    }

    function applySelectedRewind(): void {
        if (!rewindEntryId || rewindApplying) return;
        if (!canSendComposerControl) {
            reportComposerError("Cannot send rewind while disconnected or another input is awaiting admission.");
            return;
        }
        if (!rewindEntries.some((entry) => entry.entryId === rewindEntryId)) {
            reportComposerError("The selected input is no longer in the displayed history.");
            rewindEntryId = null;
            return;
        }
        rewindApplying = true;
        try {
            sendProtocolMethod({ method: "rewind_to", params: { entry_id: rewindEntryId } });
        } catch (error) {
            rewindApplying = false;
            reportComposerError(error instanceof Error ? error.message : String(error));
        }
    }

    function handleRewindKeydown(event: KeyboardEvent): boolean {
        if (!rewindEntryId || event.isComposing || event.keyCode === 229 ||
            event.ctrlKey || event.metaKey || event.altKey || event.shiftKey) return false;
        if (["ArrowUp", "ArrowDown", "Enter", "Escape"].includes(event.key)) {
            event.preventDefault();
            event.stopPropagation();
            if (event.key === "Escape") rewindEntryId = null;
            else if (event.key === "Enter") { if (!event.repeat) applySelectedRewind(); }
            else void moveRewindSelection(event.key === "ArrowUp" ? -1 : 1);
            return true;
        }
        // Typing resumes normal draft editing without disabling the composer.
        if (event.key.length === 1 || event.key === "Backspace" || event.key === "Delete") rewindEntryId = null;
        return false;
    }

    function handleConsoleKeydown(event: KeyboardEvent): void {
        if (!event.defaultPrevented && !isEditableTarget(event.target) && handleRewindKeydown(event)) return;
        handleWorkerControlShortcut(event);
    }

    function composerRequestToProtocolMethod(
        request: WorkerConsoleInputRequest,
    ): ProtocolMethod {
        switch (request.kind) {
            case "user":
                return {
                    method: "submit",
                    params: {
                        submission_request_id: crypto.randomUUID(),
                        input: request.segments ?? [
                            { kind: "text", content: request.content },
                        ],
                    },
                };
            case "notify":
                return {
                    method: "notify",
                    params: {
                        notification_request_id: crypto.randomUUID(),
                        message: request.content,
                    },
                };
            case "compact": {
                const method = lifecycleMethod("compact");
                if (!method) throw new Error("Worker state snapshot is not available");
                return method;
            }
            case "register_peer":
                return {
                    method: "register_peer",
                    params: { name: request.content },
                };
        }
    }

    function cachedComposerDraft(snapshot: ComposerDraftSnapshot): ComposerDraftCache {
        return {
            segments: [...snapshot.segments],
            preserveExactText: snapshot.textPastes.length > 0,
        };
    }

    function handleComposerChange(snapshot: ComposerDraftSnapshot) {
        if (snapshot.document !== draft.document) rewindEntryId = null;
        draft = snapshot;
        composerDrafts.set(activeComposerTargetKey, cachedComposerDraft(snapshot));
    }

    function discardAllAttachments(): void {
        const discarded = attachments;
        attachments = [];
        uploadReservations.clear();
        for (const attachment of discarded) {
            attachment.request?.abort();
            if (attachment.reference) {
                void fetch(
                    `${attachment.uploadPath}/attachments/${encodeURIComponent(attachment.reference.artifact_id)}`,
                    { method: "DELETE" },
                ).catch(() => undefined);
            }
        }
    }

    function switchComposerTarget(target: ConsoleTarget) {
        const nextKey = `${target.workspaceId}:${target.runtimeId}:${target.workerId}`;
        if (nextKey === activeComposerTargetKey) return;
        if (activeComposerTargetKey) discardAllAttachments();
        if (composerInputElement) {
            const cached = cachedComposerDraft(draft);
            const pending = admissions.get(activeComposerTargetKey);
            if (!pending || pending.status === "rejected") {
                cached.segments = cached.segments.filter((segment) => segment.kind !== "uploaded_file" && segment.kind !== "unknown");
            }
            composerDrafts.set(activeComposerTargetKey, cached);
        }
        activeComposerTargetKey = nextKey;
        syncAdmission();
        const pending = admissions.get(nextKey);
        // A pending request owns its snapshot, not subsequent edits to the draft.
        const restored = composerDrafts.get(nextKey) ?? (
            pending && pending.status !== "rejected"
                ? cachedComposerDraft(pending.snapshot)
                : { segments: [], preserveExactText: false }
        );
        void tick().then(() => {
            if (activeComposerTargetKey !== nextKey) return;
            composerInputElement?.restoreSegments(
                restored.segments,
                restored.preserveExactText,
                true,
            );
        });
    }

    function composerSnapshotOrReport(): ComposerDraftSnapshot | null {
        try {
            return composerInputElement?.snapshot() ?? draft;
        } catch (error) {
            reportComposerError(error instanceof Error ? error.message : String(error));
            return null;
        }
    }

    function handleComposerCommand() {
        const value = composerSnapshotOrReport();
        if (value) void submitDraft(value);
    }

    function handleComposerSubmit(source: "shortcut" | "form") {
        if (rewindEntryId) { applySelectedRewind(); return; }
        const value = composerSnapshotOrReport();
        if (!value) return;
        if (value.document.trimStart().startsWith(":")) {
            handleComposerCommand();
            return;
        }
        if (workerRunning && source === "form") {
            if (canStopFromComposer) sendWorkerControl("cancel");
            return;
        }
        if (!canSendComposerControl) return;
        if (workerPaused) {
            void submitDraft(value, "notify");
            return;
        }
        if (workerRunning) {
            void submitDraft(value, "notify");
            return;
        }
        void submitDraft(value);
    }

    function handleQueueSubmit() {
        const value = composerSnapshotOrReport();
        if (value) void submitDraft(value, "queue");
    }

    function handleNotifySubmit() {
        const value = composerSnapshotOrReport();
        if (value) void submitDraft(value, "notify");
    }

    function attachmentPath(): string {
        const target = consoleTarget;
        if (!target) {
            throw new Error("Worker execution target is unavailable.");
        }
        return `/api/w/${encodeURIComponent(target.workspaceId)}/runtimes/${encodeURIComponent(target.runtimeId)}/workers/${encodeURIComponent(target.workerId)}`;
    }

    function updateAttachment(id: number, update: Partial<ComposerAttachment>): void {
        attachments = attachments.map((attachment) =>
            attachment.id === id ? { ...attachment, ...update } : attachment,
        );
    }

    function cancelComposerUpload(reservation: number): void {
        const attachment = attachments.find((candidate) =>
            uploadReservations.get(candidate.id) === reservation);
        if (!attachment) return;
        // The editor already cancelled/tombstoned its reservation. Do not call
        // cancelUpload here: this may run inside a CodeMirror update listener.
        uploadReservations.delete(attachment.id);
        attachments = attachments.filter((candidate) => candidate.id !== attachment.id);
        attachment.request?.abort();
    }

    function completeAttachmentUpload(
        attachment: ComposerAttachment,
        reference: NonNullable<ComposerAttachment["reference"]>,
    ): void {
        if (!attachments.some((candidate) => candidate.id === attachment.id) ||
            !composerInputElement || !consoleTarget || attachment.uploadPath !== attachmentPath()) {
            const reservation = uploadReservations.get(attachment.id);
            uploadReservations.delete(attachment.id);
            if (reservation !== undefined) composerInputElement?.cancelUpload(reservation);
            attachments = attachments.filter((candidate) => candidate.id !== attachment.id);
            void fetch(
                `${attachment.uploadPath}/attachments/${encodeURIComponent(reference.artifact_id)}`,
                { method: "DELETE" },
            ).catch(() => undefined);
            return;
        }
        attachments = attachments.filter((candidate) => candidate.id !== attachment.id);
        stagedAttachmentPaths.set(reference.artifact_id, attachment.uploadPath);
        const segment: Segment = { kind: "uploaded_file", file: reference };
        const reservation = uploadReservations.get(attachment.id);
        uploadReservations.delete(attachment.id);
        if (reservation === undefined || !composerInputElement.completeUpload(reservation, segment)) {
            void releaseComposerAtom(segment);
        }
    }

    function startAttachmentUpload(attachment: ComposerAttachment): void {
        const error = validateAttachmentFile(attachment.file);
        if (error) {
            updateAttachment(attachment.id, { state: "failed", error, request: null });
            return;
        }
        updateAttachment(attachment.id, {
            state: "uploading",
            progress: 0,
            reference: null,
            error: null,
            request: null,
        });
        const request = uploadAttachment(
            attachment.uploadPath,
            attachment.file,
            attachment.uploadId,
            {
            progress: (progress) => updateAttachment(attachment.id, { progress }),
            complete: (reference) => completeAttachmentUpload(attachment, reference),
            failed: (message) =>
                updateAttachment(attachment.id, {
                    state: "failed",
                    error: message,
                    request: null,
                }),
        });
        updateAttachment(attachment.id, { request });
    }

    function addPastedImages(files: File[]): void {
        addAttachmentFiles(files.map(namePastedImage));
    }

    function addAttachmentFiles(files: Iterable<File>): void {
        if (!canUploadAttachments) return;
        const stagedFiles = draft.segments.filter((segment) => segment.kind === "uploaded_file").length;
        const available = Math.max(0, MAX_FILES_PER_SUBMISSION - attachments.length - stagedFiles);
        for (const file of Array.from(files).slice(0, available)) {
            const attachment: ComposerAttachment = {
                id: nextAttachmentId++,
                file,
                uploadPath: attachmentPath(),
                uploadId: crypto.randomUUID(),
                state: "uploading",
                progress: 0,
                reference: null,
                error: null,
                request: null,
            };
            const reservation = composerInputElement?.reserveUpload(file.name);
            if (reservation === null || reservation === undefined) continue;
            uploadReservations.set(attachment.id, reservation);
            attachments = [...attachments, attachment];
            startAttachmentUpload(attachment);
        }
    }

    async function releaseComposerAtom(segment: Segment): Promise<void> {
        if (segment.kind !== "uploaded_file" || admissions.protects(segment)) return;
        const path = stagedAttachmentPaths.get(segment.file.artifact_id);
        if (!path) return; // Restored references are Session-owned, not client staging.
        stagedAttachmentPaths.delete(segment.file.artifact_id);
        await fetch(
            `${path}/attachments/${encodeURIComponent(segment.file.artifact_id)}`,
            { method: "DELETE" },
        ).catch(() => undefined);
    }

    async function removeAttachment(attachment: ComposerAttachment): Promise<void> {
        attachment.request?.abort();
        const reservation = uploadReservations.get(attachment.id);
        uploadReservations.delete(attachment.id);
        if (reservation !== undefined) composerInputElement?.cancelUpload(reservation);
        attachments = attachments.filter((candidate) => candidate.id !== attachment.id);
        if (attachment.reference) {
            await fetch(`${attachment.uploadPath}/attachments/${encodeURIComponent(attachment.reference.artifact_id)}`, {
                method: "DELETE",
            }).catch(() => undefined);
        }
    }

    function retryAttachment(attachment: ComposerAttachment): void {
        startAttachmentUpload(attachment);
    }

    function handleFileInput(event: Event): void {
        const input = event.currentTarget as HTMLInputElement;
        if (input.files) addAttachmentFiles(input.files);
        input.value = "";
    }

    function handleFileDragOver(event: DragEvent): void {
        if (!event.dataTransfer?.types.includes("Files")) return;
        event.preventDefault();
        isDraggingFiles = true;
    }

    function handleFileDrop(event: DragEvent): void {
        if (!event.dataTransfer?.types.includes("Files")) return;
        event.preventDefault();
        isDraggingFiles = false;
        if (event.dataTransfer?.files) addAttachmentFiles(event.dataTransfer.files);
    }

    function reportComposerError(message: string) {
        pushWorkspaceAlert("error", message, {
            id: controlAlertId,
            title: "Console input",
        });
    }

    async function submitDraft(
        value: ComposerDraftSnapshot,
        delivery: ComposerDelivery = "submit",
    ) {
        if (
            delivery === "notify" &&
            (attachments.length > 0 || value.segments.some((segment) =>
                segment.kind !== "text" && segment.kind !== "paste"
            ))
        ) {
            reportComposerError("Notify accepts text only; remove attachments or Feature invocations or queue a Submit.");
            return;
        }
        const incompleteAttachment = attachments.find((attachment) =>
            attachment.state !== "uploaded" || !attachment.reference
        );
        if (incompleteAttachment) {
            reportComposerError(incompleteAttachment.state === "uploading"
                ? "Wait for file uploads to finish before sending."
                : incompleteAttachment.error ?? "Retry or remove the failed attachment.");
            return;
        }
        const command = buildComposerSegmentsRequest(
            value.segments,
            {
            preserveExactText: value.textPastes.length > 0,
        });
        if (!command.ok) {
            reportComposerError(command.message);
            return;
        }
        if (command.action === "rewind") {
            if (delivery !== "submit") { reportComposerError("Rewind is a local Console action, not queued input or a notification."); return; }
            await startRewindSelection();
            return;
        }
        if (!command.request) {
            if (command.notice) pushWorkspaceAlert("info", command.notice, { title: "Console command" });
            composerInputElement?.clear();
            return;
        }
        const deliveryState = {
            delivery,
            workerState,
            protocolOpen: protocolState === "open",
            sending: sending || rewindApplying || configRunWaiting,
            hasText: value.content.trim().length > 0,
            hasAttachments: attachments.length > 0 ||
                value.segments.some((segment) => segment.kind === "uploaded_file"),
        };
        // Commands are controls, not idle-only chat submissions. Keep the
        // removed header controls available while the Worker is busy too.
        const isCommand = delivery === "submit" && command.request.kind !== "user";
        if (isCommand ? !canSendComposerControl : !canDeliverComposerDraft(deliveryState)) {
            return;
        }

        let request: WorkerConsoleInputRequest = command.request;
        if (delivery === "queue" && request.kind !== "user") {
            reportComposerError("Queue accepts ordinary input, not a Composer command.");
            return;
        }
        if (delivery === "notify") {
            if (request.kind !== "user") {
                reportComposerError("Notify accepts ordinary text, not a Composer command.");
                return;
            }
            request = { kind: "notify", content: request.content };
        }
        if (request.kind !== "register_peer") {
            if (!(await beforeModelRun())) return;
            // The Worker can change state while the config response is pending.
            deliveryState.workerState = workerState;
            deliveryState.protocolOpen = protocolState === "open";
            deliveryState.sending = sending || rewindApplying;
            if (isCommand ? !canSendComposerControl : !canDeliverComposerDraft(deliveryState)) return;
        }
        sending = true;
        try {
            let method = composerRequestToProtocolMethod(request);
            if (method.method === "submit" || method.method === "notify") {
                // Store before send: even a synchronous acknowledgement must correlate.
                const pending = admissions.begin(activeComposerTargetKey, method, value, delivery);
                method = pending.method;
                syncAdmission();
            }
            if (isCommand) {
                sendProtocolMethod(method);
            } else if (!sendComposerDelivery(deliveryState, method, sendProtocolMethod)) {
                return;
            }
            if (method.method !== "submit" && method.method !== "notify") {
                composerInputElement?.recordHistory(value);
                composerInputElement?.clear();
            }
            // Submit/Notify retain the editor, history and upload leases until ack.
        } catch (error) {
            admissionDisconnected();
            reportComposerError(error instanceof Error ? error.message : String(error));
        } finally {
            syncAdmission();
        }
    }

    function sendMessage(event: SubmitEvent) {
        event.preventDefault();
        handleComposerSubmit("form");
    }

    function workerStateFromSnapshot(
        snapshot: ConsoleProjection["workerState"],
    ): string | null {
        if (!snapshot) return null;
        return snapshot.state.kind === "idle"
            ? "idle"
            : snapshot.state.state.kind === "run" &&
                  snapshot.state.state.state === "paused"
              ? "paused"
              : "running";
    }

    function connectProtocolTransport(
        targetWorker: Worker | null,
        token: number,
        target: ConsoleTarget,
    ) {
        protocolState = "connecting";
        const controller = new AbortController();
        let closeLiveSubscription: (() => void) | undefined;
        const requestIdentity: WorkerSessionRequestIdentity = {
            token,
            workspaceId: target.workspaceId,
            runtimeId: target.runtimeId,
            workerId: target.workerId,
        };
        void fetch(
            workerApiPath(
                `/runtimes/${encodeURIComponent(target.runtimeId)}/workers/${encodeURIComponent(target.workerId)}/session`,
            ),
            workerSessionRequestInit(controller.signal),
        )
            .then(async (response) => {
                if (!response.ok) {
                    throw new Error(`failed to observe Worker Session (${response.status})`);
                }
                return (await response.json()) as WorkerSessionObservation;
            })
            .then((observation) => {
                if (controller.signal.aborted || token !== reloadToken) return;
                const currentTarget = consoleTarget;
                if (!currentTarget) return;
                const currentIdentity: WorkerSessionRequestIdentity = {
                    token: reloadToken,
                    ...currentTarget,
                };
                if (
                    !isCurrentWorkerSessionRequest(requestIdentity, currentIdentity) ||
                    controller.signal.aborted
                )
                    return;
                const action = workerSessionAction(observation);
                if (action.kind === "show_unavailable") {
                    protocolState = "closed";
                    showConsoleUnavailable(action.message);
                    streamDiagnostics = [
                        ...streamDiagnostics,
                        {
                            code: "retained_session_unavailable",
                            severity: "warning",
                            message: action.message,
                        },
                    ];
                    return;
                }
                if (
                    action.kind === "subscribe_live" &&
                    targetWorker &&
                    targetWorker.state === "stopped"
                ) {
                    protocolState = "closed";
                    const message =
                        "The Session is live but the Worker is stopped. Reload to refresh its state.";
                    showConsoleFailure(message);
                    streamDiagnostics = [
                        ...streamDiagnostics,
                        {
                            code: "worker_session_state_changed",
                            severity: "warning",
                            message,
                        },
                    ];
                    return;
                }
                if (action.kind === "subscribe_live") {
                    waitForInitialSnapshot();
                    closeLiveSubscription = connectLiveProtocolTransport(token, target);
                    return;
                }
                handleIncomingProtocolEvent({
                    event: "snapshot",
                    data: {
                        session: action.snapshot,
                        greeting: {
                            worker_name: "retained worker",
                            cwd: "",
                            provider: "retained session",
                            model: "",
                            scope_summary: "read-only retained session",
                            tools: [],
                            context_window: 0,
                            context_tokens: 0,
                        },
                        state: { flow: { kind: "unavailable" }, state_sequence: 0, last_command_id: 0, state: { kind: "idle" } },
                        in_flight: { blocks: [], commands: [] },
                        internal_workers: [],
                    },
                }, { token, source: "retained" });
                protocolState = "closed";
                streamDiagnostics = [
                    ...streamDiagnostics,
                    {
                        code: "retained_session_read_only",
                        severity: "info",
                        message: "Showing a read-only retained Session snapshot.",
                    },
                ];
            })
            .catch((error) => {
                if (token !== reloadToken || controller.signal.aborted) return;
                protocolState = "error";
                const message = error instanceof Error ? error.message : String(error);
                showConsoleFailure(message);
                streamDiagnostics = [
                    ...streamDiagnostics,
                    {
                        code: "worker_session_observation_failed",
                        severity: "warning",
                        message,
                    },
                ];
            });
        return () => {
            controller.abort();
            closeLiveSubscription?.();
        };
    }

    function connectLiveProtocolTransport(token: number, target: ConsoleTarget) {
        protocolState = "connecting";
        const subscription = workspaceMultiplexer(target.workspaceId).subscribe(
            {
                topic: "worker_protocol",
                worker_id: target.workerId,
                runtime_id: target.runtimeId,
            },
            {
                onFrame: (frame) => {
                    if (token !== reloadToken) return;
                    try {
                        if (
                            frame.frame === "response" &&
                            frame.message.result === "subscribed" &&
                            frame.message.payload.snapshot.topic === "worker_protocol"
                        ) {
                            let initialSnapshotQueued = false;
                            for (const event of frame.message.payload.snapshot.data.events) {
                                if (!initialSnapshotQueued && event.event === "snapshot") {
                                    handleIncomingProtocolEvent(event, {
                                        token,
                                        source: "live",
                                    });
                                    initialSnapshotQueued = true;
                                } else {
                                    handleIncomingProtocolEvent(event);
                                }
                            }
                            if (!initialSnapshotQueued) {
                                throw new Error(
                                    "The live subscription did not provide an initial snapshot.",
                                );
                            }
                            fileCompletions.reset();
                            featureCompletions.reset();
                            for (const lane of featureArgumentCompletions.values()) lane.reset();
                            featureArgumentCompletions.clear();
                            protocolState = "open";
                            void modelSettings.refresh();
                        } else if (
                            frame.frame === "event" &&
                            frame.message.event === "event" &&
                            frame.message.data.payload.event === "worker_protocol"
                        ) {
                            handleIncomingProtocolEvent(frame.message.data.payload.data.event);
                        } else if (
                            frame.frame === "event" &&
                            frame.message.event === "subscription_closed"
                        ) {
                            protocolState = "closed";
                            showConsoleFailure(frame.message.data.message);
                            rejectPendingCompletion(new Error(frame.message.data.message));
                        } else if (
                            frame.frame === "response" &&
                            frame.message.result === "subscription_rejected"
                        ) {
                            protocolState = "error";
                            throw new Error(frame.message.payload.message);
                        }
                    } catch (error) {
                        protocolState = "error";
                        const message = error instanceof Error
                            ? error.message
                            : String(error);
                        showConsoleFailure(message);
                        streamDiagnostics = [
                            ...streamDiagnostics,
                            {
                                code: "worker_protocol_frame_invalid",
                                severity: "warning",
                                message,
                            },
                        ];
                    }
                },
                onStatus: (status, failure) => {
                    if (token !== reloadToken) return;
                    protocolState = status === "open" ? "connecting" : status;
                    if (status === "connecting" || status === "open") {
                        modelSettings.disconnect();
                        showConsoleReconnecting(failure?.message);
                    }
                    if (status === "closed") {
                        showConsoleFailure(failure?.message);
                        rejectPendingCompletion(new Error("Worker protocol WebSocket closed."));
                    }
                },
            },
        );
        protocolSubscription = subscription;
        return () => {
            if (protocolSubscription === subscription) {
                protocolSubscription = null;
                rejectPendingCompletion(new Error("Worker completion connection closed."), `${target.workspaceId}:${target.runtimeId}:${target.workerId}`);
            }
            subscription.close();
        };
    }

    function sendProtocolMethod(method: ProtocolMethod) {
        if (!protocolSubscription || protocolState !== "open") {
            throw new Error("Worker protocol WebSocket is not open.");
        }
        protocolSubscription.sendWorkerMethod(method);
    }

    function handleProtocolCommandEvent(event: ProtocolEvent) {
        if (event.event === "config_result") {
            configClient.receive(event);
            return;
        }
        const acknowledgement = admissions.acknowledge(activeComposerTargetKey, event);
        if (acknowledgement) {
            const { record, accepted, message } = acknowledgement;
            if (accepted) {
                // Only an authoritative acceptance transfers staging ownership.
                for (const segment of record.snapshot.segments) {
                    if (segment.kind === "uploaded_file") stagedAttachmentPaths.delete(segment.file.artifact_id);
                }
                composerInputElement?.recordHistory(record.snapshot);
                // Admission never locks the editor. Do not erase edits made
                // after this request's snapshot, including after a rejection.
                if (JSON.stringify(draft.segments) === JSON.stringify(record.snapshot.segments)) {
                    composerInputElement?.clear(true);
                    attachments = [];
                }
                if (event.event === "submission_accepted" && event.data.disposition === "started") {
                    liveWorkerState = "running";
                }
            } else {
                // Keep the current draft and Undo state; the pending snapshot
                // remains available for unchanged retries with the same IDs.
                reportComposerError(message ?? "Worker rejected the input.");
            }
            syncAdmission();
            return;
        }
        if (event.event === "completions") {
            if (event.data.kind === "file") {
                fileCompletions.receive(event.data.entries, event.data.prefix, event.data.request_id);
            } else if (event.data.kind === "feature") {
                featureCompletions.receive(event.data.entries, event.data.prefix, event.data.request_id);
            } else if (event.data.context) {
                featureArgumentCompletions
                    .get(completionContextKey(event.data.context))
                    ?.receive(event.data.entries, event.data.prefix, event.data.request_id);
            }
            return;
        }
        if (event.event === "error") {
            if (rewindApplying) {
                rewindApplying = false;
                reportComposerError(event.data.message);
            }
            const error = new Error(event.data.message);
            if (
                fileCompletions.pending || featureCompletions.pending ||
                [...featureArgumentCompletions.values()].some((lane) => lane.pending)
            ) {
                rejectPendingCompletion(error);
            }
            streamDiagnostics = [
                ...streamDiagnostics,
                {
                    code: event.data.code,
                    severity: "error",
                    message: event.data.message,
                },
            ];
        }
    }

    function rejectPendingCompletion(error: Error, targetKey = activeComposerTargetKey) {
        modelSettings.disconnect();
        admissionDisconnected(targetKey);
        rewindEntryId = null;
        rewindApplying = false;
        // Invalidate suggestions on disconnect without locking the draft.
        composerInputElement?.closeCompletion();
        fileCompletions.close(error);
        featureCompletions.close(error);
        for (const lane of featureArgumentCompletions.values()) lane.close(error);
    }

    function mergeDiagnostics(...groups: Diagnostic[][]): Diagnostic[] {
        return groups.flat();
    }

    function diagnosticsToText(items: Diagnostic[]): string {
        return items
            .map((item) => `${item.severity}: ${item.message}`)
            .join("\n");
    }

    function consoleWorkerViewKey(sessionId: string | null): string {
        return sessionId === null ? "main" : `internal:${sessionId}`;
    }

    function consoleWorkerViewSelectionIsResolved(): boolean {
        return selectedWorkerViewSessionId === selectedWorkerView.sessionId;
    }

    function rememberConsoleWorkerViewScroll() {
        if (!consoleBodyElement || !consoleWorkerViewSelectionIsResolved()) return;
        consoleViewScroll.set(consoleWorkerViewKey(selectedWorkerView.sessionId), {
            top: consoleBodyElement.scrollTop,
            autoFollow: autoFollowConsole,
        });
    }

    async function selectConsoleWorkerView(
        sessionId: string | null,
        rememberCurrent = true,
    ) {
        if (sessionId === selectedWorkerViewSessionId) return;
        rewindEntryId = null;
        const generation = ++workerViewSelectionGeneration;
        if (rememberCurrent) rememberConsoleWorkerViewScroll();
        const target = workerViews.find((view) => view.sessionId === sessionId) ??
            workerViews[0];
        const targetScroll = consoleViewScroll.get(
            consoleWorkerViewKey(target.sessionId),
        );
        autoFollowConsole = targetScroll?.autoFollow ?? true;
        selectedWorkerViewSessionId = target.sessionId;
        await tick();
        if (generation !== workerViewSelectionGeneration) return;
        if (!consoleBodyElement) return;
        consoleBodyElement.scrollTop = resolveConsoleViewScrollTop(
            targetScroll,
            consoleBodyElement.scrollHeight,
            consoleBodyElement.clientHeight,
        );
    }

    function isNearConsoleBottom(element: HTMLElement): boolean {
        return isNearTranscriptBottom(element, CONSOLE_BOTTOM_THRESHOLD_PX);
    }

    function selectConsoleTurn(id: string) {
        if (!consoleBodyElement || !consoleWorkerViewSelectionIsResolved()) return;
        const target = consoleBodyElement.querySelector<HTMLElement>(
            `[data-console-line-id="${CSS.escape(id)}"]`,
        );
        if (!target) return;
        // Stop following before moving so streaming output cannot undo the jump.
        autoFollowConsole = false;
        consoleBodyElement.scrollTop +=
            target.getBoundingClientRect().top -
            consoleBodyElement.getBoundingClientRect().top;
        handleConsoleScroll();
    }

    function handleConsoleScroll() {
        if (!consoleWorkerViewSelectionIsResolved() || !consoleBodyElement) {
            return;
        }
        autoFollowConsole = isNearConsoleBottom(consoleBodyElement);
        rememberConsoleWorkerViewScroll();
        handleHistoryTopEdge(consoleBodyElement.scrollTop <= 1);
    }

    function jumpToLatest() {
        if (!consoleWorkerViewSelectionIsResolved()) return;
        autoFollowConsole = true;
        void scrollConsoleToBottom();
    }

    async function scrollConsoleToBottom() {
        if (!consoleWorkerViewSelectionIsResolved()) return;
        const sessionId = selectedWorkerView.sessionId;
        const element = consoleBodyElement;
        const followed = await followTranscriptTail(element, () =>
            element === consoleBodyElement && autoFollowConsole &&
            consoleWorkerViewSelectionIsResolved() &&
            selectedWorkerView.sessionId === sessionId,
        );
        if (followed) rememberConsoleWorkerViewScroll();
    }

    function observeConsoleContent(element: HTMLElement) {
        return { destroy: observeTranscriptSize(element, () => { if (autoFollowConsole) void scrollConsoleToBottom(); }, consoleBodyElement) };
    }

    const scrollFollowKey = $derived(
        lines
            .map(
                (line) =>
                    `${line.source}:${line.kind}:${line.body.length}:${line.streaming ? "streaming" : "done"}`,
            )
            .join("|"),
    );

    $effect(() => {
        scrollFollowKey;
        if (!consoleWorkerViewSelectionIsResolved()) return;
        if (autoFollowConsole) {
            void scrollConsoleToBottom();
        }
    });

    $effect(() => {
        const activeViewKeys = new Set(
            workerViews.map((view) => consoleWorkerViewKey(view.sessionId)),
        );
        for (const key of consoleViewScroll.keys()) {
            if (!activeViewKeys.has(key)) consoleViewScroll.delete(key);
        }
        const resolvedSessionId = selectedWorkerView.sessionId;
        if (resolvedSessionId !== selectedWorkerViewSessionId) {
            void selectConsoleWorkerView(resolvedSessionId, false);
        }
    });

    $effect(() => {
        const target = consoleTarget;
        const targetWorker = data.worker;
        const targetWorkerError = data.workerError;
        untrack(() => modelSettings.disconnect(true));
        rewindEntryId = null;
        rewindApplying = false;
        workerViewSelectionGeneration += 1;
        selectedWorkerViewSessionId = null;
        consoleViewScroll.clear();
        autoFollowConsole = true;
        resetObservedEvents();
        taskPaneOpen = false;
        worker = targetWorker;
        workerError = targetWorkerError;
        liveWorkerState = targetWorker?.state ?? null;
        streamDiagnostics = [];
        consoleDisplayState = { kind: "loading", stage: "session" };
        const token = advanceReloadToken();
        if (!target) {
            untrack(discardAllAttachments);
            protocolState = "error";
            consoleDisplayState = {
                kind: "unavailable",
                reason: boundedConsoleReason(
                    targetWorkerError,
                    "Worker execution target is unavailable.",
                ),
            };
            return;
        }
        switchComposerTarget(target);
        protocolState = "connecting";
        if (!targetWorker) void loadWorker(target, token);
    });

    $effect(() => {
        return () => {
            // Observation frames must not project or start history reads after
            // this Console is gone. In-flight history must not enqueue a refresh.
            cancelObservationFlush();
            pendingHistoryRefreshes.clear();
            discardAllAttachments();
        };
    });

    $effect(() => {
        const target = consoleTarget;
        const sessionId = selectedWorkerViewSessionId;
        const token = reloadToken;
        internalReload;
        if (!target || sessionId === null) return;
        return subscribeInternalConsole(workspaceMultiplexer(target.workspaceId), {
            runtime_id: target.runtimeId,
            worker_id: target.workerId,
        }, sessionId, {
            onEvents(events) {
                if (token !== reloadToken) return;
                pendingObservationEvents.push(...events);
                scheduleObservationFlush();
            },
            onState(state) {
                if (token === reloadToken) internalDisplayState = state;
            },
        });
    });

    $effect(() => {
        const target = consoleTarget;
        const targetWorker = worker;
        const token = reloadToken;
        if (!target) return;
        if (
            targetWorker &&
            (targetWorker.runtime_id !== target.runtimeId ||
                targetWorker.worker_id !== target.workerId)
        ) {
            return;
        }
        return connectProtocolTransport(targetWorker, token, target);
    });
</script>

<svelte:window onkeydown={handleConsoleKeydown} />

<svelte:head>
    <title>Worker Console · Yoi Workspace</title>
    <meta
        name="description"
        content="Worker attach console through Workspace Backend APIs"
    />
</svelte:head>

<div class="console-shell worker-console-shell">
    {#key selectedHistoryKey}
    <svelte:boundary onerror={(error) => console.error("Console transcript rendering failed", error)}>
    <div class:with-task-pane={taskPaneOpen} class="console-history">
        <section class="console-body">
        <div
            class="console-scroll"
            bind:this={consoleBodyElement}
            onscroll={handleConsoleScroll}
        >
            <article
                class="card console-card worker-console-card"
                aria-label={`${selectedWorkerView.label} transcript`}
            >
                {#if workerError}
                    <p class="error">{workerError}</p>
                {/if}

                {#if selectedWorkerViewSessionId === null && (selectedHistory.hasMore || selectedHistory.error || selectedHistory.status === "loading")}
                    <div class="conversation-history-boundary">
                        <button
                            type="button"
                            disabled={selectedHistory.status === "loading"}
                            onclick={selectedHistory.error ? retryHistoryLoad : loadEarlierHistory}
                            title={selectedHistory.error ?? undefined}
                        >
                            {selectedHistory.status === "loading"
                                ? "Loading earlier conversation…"
                                : selectedHistory.error
                                  ? "Earlier conversation unavailable · retry"
                                  : "Earlier conversation available · load 5 turns"}
                        </button>
                    </div>
                {:else if selectedWorkerViewSessionId === null && selectedHistory.status === "ready"}
                    <div class="conversation-history-boundary complete">Start of conversation</div>
                {/if}

                <ConsoleDisplayStateView
                    state={selectedDisplayState}
                    hasContent={lines.length > 0}
                    hasUnfilteredContent={selectedConsoleProjection.lines.length > 0}
                    historyConfirmed={selectedWorkerViewSessionId !== null || selectedHistory.status === "ready"}
                    onRetry={retrySelectedConsole}
                />

                {#if (selectedDisplayState.kind === "ready" || selectedDisplayState.kind === "stale") && lines.length > 0}
                    <ol class="console-log" use:observeConsoleContent>
                        {#each lines as item (item.id)}
                            <ConsoleLineItem {item} viewMode={consoleViewMode} {attachmentUrl} rewindSelected={rewindEntryId !== null && item.entryId === rewindEntryId} />
                        {/each}
                    </ol>
                {/if}
            </article>
        </div>

            <ConsoleTurnNavigation
                items={turnNavigationItems}
                hasMore={selectedWorkerViewSessionId === null && selectedHistory.hasMore}
                loading={selectedHistory.status === "loading"}
                error={selectedWorkerViewSessionId === null
                    ? selectedHistory.error
                    : "Earlier history is unavailable for direct SubWorker views."}
                onLoadMore={selectedHistory.error ? retryHistoryLoad : loadEarlierHistory}
                onTopEdgeChange={handleHistoryTopEdge}
                onTurnClick={jumpToConversationTurn}
                historyAvailable={selectedWorkerViewSessionId === null}
                bind:element={turnNavigationElement}
            />
            {#if !autoFollowConsole && lines.length > 0 && (selectedDisplayState.kind === "ready" || selectedDisplayState.kind === "stale")}
                <JumpToLatest onclick={jumpToLatest} />
            {/if}
        </section>

        {#if taskPaneOpen}
            <ConsoleTasks {tasks} mode="pane" paneId="console-task-pane" />
        {/if}
    </div>
    {#snippet failed(_error, reset)}
        <section class="card" role="alert">
            <h2>Unable to display conversation</h2>
            <p>This transcript could not be rendered. Try again or select another Worker view.</p>
            <button type="button" class="secondary-button" onclick={reset}>Retry display</button>
        </section>
    {/snippet}
    </svelte:boundary>
    {/key}

    {#if workerDetailsOpen}
        <aside class="console-side-panel" aria-label="Worker detail">
            <header class="side-panel-header">
                <h3>Worker detail</h3>
                <button
                    type="button"
                    class="secondary-button"
                    onclick={() => (workerDetailsOpen = false)}>Close</button
                >
            </header>
            {#if worker}
                <dl>
                    <div>
                        <dt>Runtime</dt>
                        <dd><code>{worker.runtime_id}</code></dd>
                    </div>
                    <div>
                        <dt>Worker</dt>
                        <dd><code>{worker.worker_id}</code></dd>
                    </div>
                    <div>
                        <dt>Host</dt>
                        <dd><code>{worker.host_id}</code></dd>
                    </div>
                    <div>
                        <dt>Profile</dt>
                        <dd>{worker.profile ?? "unknown"}</dd>
                    </div>
                    <div>
                        <dt>Workspace</dt>
                        <dd>
                            {worker.workspace.visibility} · {worker.workspace
                                .identity}
                        </dd>
                    </div>
                    <div>
                        <dt>Implementation</dt>
                        <dd>
                            {worker.implementation.kind} · {worker
                                .implementation.display_hint}
                        </dd>
                    </div>
                </dl>
            {:else if !workerError}
                <p>Loading Worker detail…</p>
            {/if}

            {#if diagnostics.length > 0}
                <details
                    class="metadata-details"
                    open={protocolState === "error"}
                >
                    <summary>Diagnostics ({diagnostics.length})</summary>
                    <ul>
                        {#each diagnostics as diagnostic}
                            <li>
                                <strong>{diagnostic.severity}</strong>
                                <code>{diagnostic.code}</code>
                                <span>{diagnostic.message}</span>
                            </li>
                        {/each}
                    </ul>
                </details>
            {/if}
        </aside>
    {/if}

    {#if workerRunning}
        <WorkerRunStatus
            startedAtMs={consoleProjection.runActivity.startedAtMs}
            requests={consoleProjection.runActivity.requests}
            uploadTokens={consoleProjection.runActivity.uploadTokens}
            outputTokens={consoleProjection.runActivity.outputTokens}
            compaction={consoleProjection.compaction}
            workerState={consoleProjection.workerState}
        />
    {/if}

    <ConsoleTasks
        {tasks}
        mode="mini"
        paneId="console-task-pane"
        paneOpen={taskPaneOpen}
        onTogglePane={() => {
            taskPaneOpen = !taskPaneOpen;
            if (taskPaneOpen) workerDetailsOpen = false;
        }}
        workerViews={workerViews.map(({ sessionId, label }) => ({
            sessionId,
            label,
        }))}
        selectedWorkerViewSessionId={selectedWorkerView.sessionId}
        onSelectWorkerView={(sessionId) => {
            void selectConsoleWorkerView(sessionId);
        }}
    />

    {#if pendingSubmissionItems.length > 0 || pendingSubmissions.notification_count > 0}
        <section class="pending-submissions" class:has-both={pendingSubmissionItems.length > 0 && pendingSubmissions.notification_count > 0} aria-label="Pending activations">
            {#if pendingSubmissionItems.length > 0}
                <div class="pending-column pending-queue" role="group" aria-label="Queued inputs">
                    <h2 class="pending-submissions-label">{pendingSubmissionItems.length} Queued</h2>
                    <ol aria-label="Queued inputs">
                        {#each pendingSubmissionItems as submission, index (submission.submission_id)}
                            <li>
                                <span class="pending-submission-preview" title={submission.preview || "Preview unavailable"}>
                                    {submission.preview || "Preview unavailable"}
                                </span>
                                <button
                                    class="pending-icon-button"
                                    type="button"
                                    aria-label={`Cancel queued input ${index + 1}`}
                                    title="Cancel queued input"
                                    disabled={protocolState !== "open"}
                                    onclick={() => sendControl({
                                        method: "cancel_pending_submission",
                                        params: {
                                            submission_id: submission.submission_id,
                                        },
                                    }, "Pending submission cancellation")}
                                >
                                    <svg viewBox="0 0 24 24" aria-hidden="true">
                                        <path d="M5 12h14" />
                                    </svg>
                                </button>
                            </li>
                        {/each}
                    </ol>
                </div>
            {/if}
            {#if pendingSubmissions.notification_count > 0}
                <div class="pending-column pending-notifications" role="group" aria-label="Notifications">
                    <h2 class="pending-submissions-label">Notifications</h2>
                    <ol aria-label="Pending notifications">
                        {#each pendingSubmissions.notification_previews ?? [] as preview}
                            <li>
                                <span class="pending-submission-preview" title={preview}>{preview}</span>
                            </li>
                        {:else}
                            <li>
                                <span class="pending-submission-preview" title="Notification previews are unavailable on this Runtime">
                                    {pendingSubmissions.notification_count} pending · Preview unavailable
                                </span>
                            </li>
                        {/each}
                    </ol>
                </div>
            {/if}
        </section>
    {/if}

    {#if cancellationPreparing}
        <p class="cancellation-status" role="status">Reading the current Worker cancellation fence…</p>
    {/if}
    {#if cancellation}
        <section class="cancellation-status" aria-label="Worker cancellation">
            <p role="status">{cancellation.message}</p>
            <div class="cancellation-actions">
                <button type="button" disabled={cancellation.busy}
                    onclick={() => { if (cancellation) void requestCancellation(cancellation.operation, true); }}
                >Check cancellation outcome</button>
                {#if canStartNewCancellation(cancellation)}
                    <button type="button" onclick={allowNewCancellation}>Allow a new cancellation</button>
                {/if}
            </div>
            <details>
                <summary>Cancellation request details</summary>
                <dl>
                    <dt>Request ID</dt><dd><code>{cancellation.operation.request.request_id}</code></dd>
                    <dt>Read-only query</dt><dd><code>POST {cancelOperationPath(cancellation.operation, true)}</code></dd>
                    <dt>Exact request body</dt><dd><code>{cancellation.operation.body}</code></dd>
                </dl>
                <p>The check sends the exact original request, including its observation token. It does not retry Cancel or Restore. This page retains the request while open; no automatic cancellation or cleanup follows.</p>
            </details>
        </section>
    {/if}
    {#if (cancellationHistory[cancellationKey]?.length ?? 0) > 0}
        <details class="cancellation-status">
            <summary>Previous cancellation requests</summary>
            {#each cancellationHistory[cancellationKey] as previous (previous.operation.request.request_id)}
                <p>{previous.message}</p>
                <dl>
                    <dt>Request ID</dt><dd><code>{previous.operation.request.request_id}</code></dd>
                    <dt>Read-only query</dt><dd><code>POST {cancelOperationPath(previous.operation, true)}</code></dd>
                    <dt>Exact request body</dt><dd><code>{previous.operation.body}</code></dd>
                </dl>
            {/each}
        </details>
    {/if}
    <form class="console-composer" onsubmit={sendMessage}>
        <div
            class="composer-input-shell"
            role="group"
            aria-label="Message composer and file drop area"
            class:dragging-files={isDraggingFiles}
            ondragover={handleFileDragOver}
            ondragleave={() => (isDraggingFiles = false)}
            ondrop={handleFileDrop}
        >
            <input
                class="attachment-file-input"
                bind:this={fileInput}
                type="file"
                multiple
                accept="text/*,application/json,application/pdf,image/png,image/jpeg,image/gif,image/webp"
                onchange={handleFileInput}
            />
            {#if rewindEntryId || rewindApplying}
                <div class="rewind-status" role="status">
                    {rewindApplying ? "Applying rewind…" : "Rewind · ↑↓ select input · Enter apply · Esc cancel"}
                    <span>Rewinds to before the selected input. Tool side effects are not undone.</span>
                </div>
            {/if}
            <ComposerInput
                bind:this={composerInputElement}
                historyScope={workspaceId}
                ariaLabel="Console input"
                ariaKeyShortcuts="Meta+Enter Control+Enter Meta+Shift+Enter Control+Shift+Enter"
                onchange={handleComposerChange}
                onkeydown={handleComposerKeydown}
                completionScope={activeComposerTargetKey}
                resolveFileCompletions={(prefix, signal) => fileCompletions.request(prefix, signal)}
                resolveFeatureCompletions={(prefix, signal) => featureCompletions.request(prefix, signal)}
                resolveFeatureArgumentCompletions={(context, prefix, signal) =>
                    featureArgumentCompletionLane(context).request(prefix, signal)}
                onremoveatom={(segment) => void releaseComposerAtom(segment)}
                oncancelupload={cancelComposerUpload}
                onclientadapter={(descriptor) => {
                    if (descriptor.client_adapter === "attachment") fileInput?.click();
                }}
                oncommand={handleComposerCommand}
                onsubmit={(event) => event.shiftKey ? handleQueueSubmit() : handleComposerSubmit("shortcut")}
                onpasteimages={addPastedImages}
            />
            {#if attachments.length > 0}
                <div class="composer-attachments" aria-live="polite">
                    {#each attachments as attachment (attachment.id)}
                        <div class:failed={attachment.state === "failed"} class="composer-attachment">
                            <span class="attachment-name" title={attachment.file.name}>{attachment.file.name}</span>
                            {#if attachment.state === "uploading"}
                                <progress max="1" value={attachment.progress} aria-label={`Uploading ${attachment.file.name}`}></progress>
                                <span>{Math.round(attachment.progress * 100)}%</span>
                            {:else if attachment.state === "failed"}
                                <span class="error">{attachment.error}</span>
                                <button type="button" onclick={() => retryAttachment(attachment)}>Retry</button>
                            {:else}
                                <span>Ready</span>
                            {/if}
                            <button
                                type="button"
                                aria-label={`Remove ${attachment.file.name}`}
                                onclick={() => void removeAttachment(attachment)}
                            >×</button>
                        </div>
                    {/each}
                </div>
            {/if}
            <div class="composer-input-footer">
                <div class="composer-footer-slot">
                    {#if admission && admission.status !== "rejected"}
                        <button
                            class="composer-retry-button"
                            type="button"
                            aria-label="Retry admission"
                            title="Resend the same input and request ID; admission is not yet confirmed"
                            disabled={protocolState !== "open"}
                            onclick={retryAdmission}
                        >
                            <svg class="composer-retry-icon" aria-hidden="true" viewBox="0 0 24 24">
                                <path d="M20 7V12H15M20 12A8 8 0 1 0 18 17" />
                            </svg>
                        </button>
                    {/if}
                    <button
                        class="composer-attach-button"
                        type="button"
                        aria-label="Attach file"
                        title="Attach file"
                        disabled={!canUploadAttachments || attachments.length >= MAX_FILES_PER_SUBMISSION}
                        onclick={() => fileInput?.click()}
                    >
                        <svg
                            class="composer-attach-icon"
                            aria-hidden="true"
                            viewBox="0 0 24 24"
                        >
                            <path d="M12 5V19M5 12H19" />
                        </svg>
                    </button>
                </div>
                <div class="composer-submit-actions">
                    {#if modelConfig.descriptor?.writable}
                        <select
                            class="composer-model-select"
                            aria-label="Model for this Worker"
                            aria-describedby="worker-model-status"
                            title="Choose the model for this Worker"
                            value={selectedModel}
                            disabled={protocolState !== "open" || modelConfig.busy || configRunWaiting || !modelConfig.ready}
                            onchange={(event) => void modelSettings.select(event.currentTarget.value)}
                        >
                            {#if !modelChoices.some(choice => choice.value === selectedModel)}
                                <option value={configValueLabel(selectedModel)} disabled>{configValueLabel(selectedModel) || "Model unavailable"}</option>
                            {/if}
                            {#each modelChoices as choice}
                                <option value={choice.value as string}>{choice.label}</option>
                            {/each}
                        </select>
                    {/if}
                    {#if workerRunning || workerPaused}
                        <button
                            class="composer-queue-button"
                            type="button"
                            aria-label="Queue Submit"
                            title="Queue Submit"
                            disabled={!canQueueDraft}
                            onclick={handleQueueSubmit}
                        >
                            <svg
                                class="composer-queue-icon"
                                aria-hidden="true"
                                viewBox="0 0 24 24"
                            >
                                <path d="M4 6H20M4 12H14M4 18H10M18 14V22M14 18H22" />
                            </svg>
                        </button>
                    {/if}
                    {#if workerRunning}
                        <button
                            class="composer-notify-button"
                            type="button"
                            aria-label="Notify Worker"
                            title="Notify Worker"
                            disabled={!canNotifyDraft}
                            onclick={handleNotifySubmit}
                        >
                            <svg
                                class="composer-notify-icon"
                                aria-hidden="true"
                                viewBox="0 0 24 24"
                            >
                                <path d="M18 8A6 6 0 0 0 6 8C6 15 3 15 3 17H21C21 15 18 15 18 8Z" />
                                <path d="M10 21H14" />
                            </svg>
                        </button>
                    {/if}
                    <button
                        class="composer-send-button"
                        class:stop={workerRunning && !rewindEntryId}
                        type="submit"
                        aria-label={rewindEntryId ? "Rewind to selected input" : workerRunning
                            ? "Cancel current turn"
                            : sending
                              ? "Sending message"
                              : "Send message"}
                        disabled={composerSubmitDisabled}
                    >
                        {#if rewindEntryId}
                            <svg class="composer-send-icon" aria-hidden="true" viewBox="0 0 24 24"><path d="M9 5L3 11L9 17M3 11H15A5 5 0 0 1 15 21" /></svg>
                        {:else if workerRunning}
                            <svg
                                class="composer-send-icon"
                                aria-hidden="true"
                                viewBox="0 0 24 24"
                            >
                                <path d="M7 7H17V17H7Z" />
                            </svg>
                        {:else}
                            <svg
                                class="composer-send-icon"
                                aria-hidden="true"
                                viewBox="0 0 24 24"
                            >
                                <path d="M8 6L12 2L16 6" />
                                <path d="M12 2V22" />
                            </svg>
                        {/if}
                    </button>
                </div>
            </div>
            <div id="worker-model-status" class="composer-model-status" role="status">
                {#if modelConfig.current}
                    <span>{modelConfig.ready ? "Effective" : "Last observed effective"}: <strong>{configValueLabel(modelConfig.current.effective)}</strong>{modelConfig.descriptor?.writable === false ? " · Read-only" : ""}</span>
                    {#if modelConfig.current.pending !== null}
                        <span>Pending: <strong>{configValueLabel(modelConfig.current.pending)}</strong> · {modelConfig.descriptor?.apply_at === "immediate" ? "Awaiting application" : "Next run or pause → continue"}</span>
                    {/if}
                    {#if modelConfig.current.failure !== null}
                        <span class="model-config-error">Model application failed: {modelConfig.current.failure}</span>
                    {/if}
                {/if}
                {#if modelConfig.busy}
                    <span>{modelConfig.requested ? `Requesting ${modelConfig.requested}…` : "Reading model settings…"}</span>
                {:else if modelConfig.error}
                    <span class="model-config-error">{modelConfig.error}</span>
                {:else if !modelConfig.current}
                    <span>Model settings unavailable until connected.</span>
                {:else if modelConfig.current.pending === null && modelConfig.descriptor?.writable && modelConfig.current.failure === null}
                    <span>{modelConfig.descriptor.apply_at === "run_boundary" ? "Changes apply at the next run or pause → continue." : "Changes apply immediately."}</span>
                {/if}
                {#if protocolState === "open" && !modelConfig.busy}
                    <button type="button" class="model-config-refresh" onclick={() => void modelSettings.refresh()}>Refresh model settings</button>
                {/if}
            </div>
        </div>
    </form>
    <WorkerContextStatus
        metadata={selectedConsoleProjection.workerMetadata}
        detailsOpen={workerDetailsOpen}
        onToggleDetails={() => {
            workerDetailsOpen = !workerDetailsOpen;
            if (workerDetailsOpen) taskPaneOpen = false;
        }}
    >
        {#snippet controls()}
            <button
                type="button"
                class="console-view-toggle"
                role="switch"
                aria-checked={consoleViewMode === "overview"}
                title="On: Overview · Off: Normal"
                onclick={() => (consoleViewMode = consoleViewMode === "overview" ? "normal" : "overview")}
            >
                <span class="console-view-toggle-track" aria-hidden="true"></span>
                <span>Overview</span>
            </button>
        {/snippet}
    </WorkerContextStatus>
</div>

<style>
    .rewind-status { font-size: var(--font-size-compact); color: var(--text-muted); }
    .rewind-status span { display: block; }

    .console-shell {
        width: 100%;
        max-width: 920px;
        margin-inline: auto;
    }

    .worker-console-shell {
        display: flex;
        flex-direction: column;
        gap: var(--space-2);
        min-height: 0;
        height: calc(100dvh - (var(--space-4) * 2));
        overflow: hidden;
    }

    .worker-console-shell > .console-history {
        flex: 1 1 auto;
        min-height: 0;
        overflow: hidden;
        overscroll-behavior: contain;
    }

    .cancellation-status {
        flex: 0 1 auto;
        min-height: 0;
        max-height: 35vh;
        overflow: auto;
        padding: var(--space-2) var(--space-3);
        color: var(--text);
        font-size: var(--font-size-body);
        line-height: var(--line-height-body);
        overflow-wrap: anywhere;
    }

    .cancellation-status p { margin: 0 0 var(--space-2); }
    .cancellation-status dl { margin: var(--space-2) 0; }
    .cancellation-status dd { margin: 0 0 var(--space-2); }
    .cancellation-status code { font-family: var(--font-mono); }
    .cancellation-status summary { cursor: pointer; }
    .cancellation-actions { display: flex; flex-wrap: wrap; gap: var(--space-2); margin-bottom: var(--space-2); }
    .cancellation-actions button {
        padding: var(--space-1) var(--space-2);
        border: 1px solid var(--line-strong);
        border-radius: var(--radius-soft);
        color: var(--text);
        background: transparent;
        font: inherit;
        cursor: pointer;
    }
    .cancellation-actions button:hover:not(:disabled) { background: var(--interactive-hover); }
    .cancellation-actions button:active:not(:disabled) { background: var(--interactive-selected); }
    .cancellation-actions button:disabled { color: var(--text-faint); cursor: default; }
    .cancellation-actions button:focus-visible, .cancellation-status summary:focus-visible {
        outline: 2px solid var(--accent);
        outline-offset: 2px;
    }

    .console-card {
        display: grid;
        align-content: start;
        gap: var(--space-4);
        min-height: 100%;
    }

    .console-view-toggle {
        display: inline-flex;
        flex: 0 0 auto;
        align-items: center;
        gap: var(--space-1);
        min-height: var(--space-5);
        padding: 0;
        border: 0;
        border-radius: var(--space-1);
        background: transparent;
        color: var(--text-muted);
        font-family: var(--font-sans);
        font-size: var(--font-size-compact);
        line-height: var(--line-height-compact);
        font-weight: 400;
        cursor: pointer;
    }

    .console-view-toggle:hover {
        color: var(--text-strong);
    }

    .console-view-toggle:focus-visible {
        outline: 1px solid var(--text-strong);
        outline-offset: -1px;
    }

    .console-view-toggle-track {
        position: relative;
        flex: 0 0 auto;
        width: 24px;
        height: 14px;
        border-radius: 999px;
        background: var(--line-strong);
    }

    .console-view-toggle-track::before {
        content: "";
        position: absolute;
        top: 2px;
        left: 2px;
        width: 10px;
        height: 10px;
        border-radius: 50%;
        background: var(--bg);
    }

    .console-view-toggle[aria-checked="true"] .console-view-toggle-track {
        background: var(--accent-muted);
    }

    .console-view-toggle[aria-checked="true"] .console-view-toggle-track::before {
        transform: translateX(10px);
    }



    .console-history {
        display: grid;
        min-height: 0;
        flex: 1;
        grid-template-columns: minmax(0, 1fr);
    }

    .console-history.with-task-pane {
        grid-template-columns: minmax(0, 2fr) minmax(18rem, 1fr);
    }

    .console-body {
        display: grid;
        grid-template-columns: minmax(0, 1fr) max-content;
        grid-template-rows: minmax(0, 1fr);
        min-width: 0;
        min-height: 0;
    }

    .console-scroll {
        grid-area: 1 / 1;
        height: 100%;
        min-width: 0;
        min-height: 0;
        overflow-y: auto;
        scrollbar-width: none;
    }

    .console-scroll::-webkit-scrollbar {
        display: none;
    }

    .conversation-history-boundary {
        display: flex;
        justify-content: center;
        color: var(--text-muted);
        font-size: var(--font-size-compact);
        padding-bottom: var(--space-3);
    }

    .conversation-history-boundary button {
        border: 0;
        background: transparent;
        color: var(--tui-cyan);
        cursor: pointer;
        font: inherit;
    }

    .conversation-history-boundary button:disabled {
        cursor: wait;
        opacity: 0.65;
    }

    .conversation-history-boundary.complete::before,
    .conversation-history-boundary.complete::after {
        content: "";
        align-self: center;
        width: 2rem;
        margin: 0 var(--space-2);
        border-top: 1px solid var(--line);
    }

    .pending-submissions {
        display: grid;
        grid-template-columns: minmax(0, 1fr);
        gap: var(--space-3);
        flex: 0 0 auto;
        min-width: 0;
        margin: 0 var(--space-3);
        color: var(--text-muted);
        font-family: var(--font-mono);
        font-size: var(--font-size-compact);
        line-height: var(--line-height-compact);
    }

    .pending-submissions.has-both {
        grid-template-columns: repeat(2, minmax(0, 1fr));
    }

    .pending-column {
        display: grid;
        align-content: start;
        gap: var(--space-1);
        min-width: 0;
    }

    .pending-submissions li {
        display: grid;
        grid-template-columns: minmax(0, 1fr);
        height: var(--line-height-compact);
        margin: 0;
        padding: 0;
        align-items: center;
    }

    .pending-queue li {
        grid-template-columns: minmax(0, 1fr) auto;
        gap: var(--space-2);
    }

    .pending-notifications {
        text-align: right;
    }

    .pending-submissions-label {
        margin: 0;
        padding: 0;
        font: inherit;
        color: inherit;
    }

    .pending-submissions ol {
        display: grid;
        gap: var(--space-1);
        max-height: calc(var(--line-height-compact) * 4 + var(--space-1) * 3);
        overflow-y: auto;
        margin: 0;
        padding: 0;
        list-style: none;
    }

    .pending-submission-preview,
    .pending-submissions-label {
        min-width: 0;
        white-space: nowrap;
        overflow: hidden;
        text-overflow: ellipsis;
    }

    .pending-icon-button {
        opacity: 0;
        pointer-events: none;
        display: inline-flex;
        align-items: center;
        justify-content: center;
        width: var(--space-6);
        height: var(--line-height-compact);
        padding: 0;
        border: 0;
        border-radius: var(--radius-soft);
        background: transparent;
        color: var(--text-muted);
        cursor: pointer;
    }

    .pending-queue li:hover .pending-icon-button,
    .pending-queue li:focus-within .pending-icon-button {
        opacity: 1;
        pointer-events: auto;
    }

    @media (hover: none) {
        .pending-icon-button {
            opacity: 1;
            pointer-events: auto;
        }
    }

    .pending-icon-button:hover:not(:disabled) {
        background: var(--interactive-hover);
        color: var(--text);
    }

    .pending-icon-button:focus-visible {
        outline: 2px solid var(--accent);
        outline-offset: -2px;
    }

    .pending-icon-button:disabled {
        color: var(--text-faint);
        cursor: default;
    }

    .pending-icon-button svg {
        width: var(--space-4);
        height: var(--space-4);
        fill: none;
        stroke: currentColor;
        stroke-width: 1.5;
        stroke-linecap: round;
        stroke-linejoin: round;
    }

    .console-log {
        display: grid;
        align-content: start;
        gap: var(--space-3);
        min-height: 0;
        margin: 0;
        padding: 0;
        list-style: none;
    }

    .console-side-panel {
        position: fixed;
        top: 0;
        right: 0;
        bottom: 0;
        z-index: 5;
        display: grid;
        align-content: start;
        gap: var(--space-4);
        width: min(32rem, 100vw);
        padding: var(--space-6);
        overflow-y: auto;
        border-left: 1px solid var(--line);
        background: var(--bg);
    }

    .side-panel-header {
        display: flex;
        align-items: center;
        justify-content: space-between;
        gap: var(--space-3);
    }

    .console-side-panel dl,
    .console-side-panel ul {
        display: grid;
        gap: var(--space-2);
        margin: 0;
        padding: 0;
        list-style: none;
    }

    .console-side-panel dt {
        color: var(--text-muted);
        font-size: var(--font-size-compact);
        line-height: var(--line-height-compact);
        font-weight: 800;
        letter-spacing: 0.05em;
        text-transform: uppercase;
    }

    .console-side-panel dd {
        margin: 0;
        color: var(--text-strong);
        font-weight: 700;
    }

    .metadata-details {
        color: var(--text-muted);
        font-size: var(--font-size-compact);
        line-height: var(--line-height-compact);
    }

    .metadata-details summary {
        cursor: pointer;
        font-weight: 800;
    }

    .console-composer {
        position: sticky;
        bottom: 0;
        z-index: 2;
        flex: 0 0 auto;
        display: grid;
        gap: var(--space-3);
        background: var(--bg);
    }

    .composer-input-shell.dragging-files {
        border-color: var(--accent);
        background: color-mix(in srgb, var(--accent) 8%, var(--bg-raised));
    }

    .attachment-file-input {
        position: absolute;
        width: 1px;
        height: 1px;
        overflow: hidden;
        clip: rect(0 0 0 0);
    }

    .composer-attachments {
        display: flex;
        flex-wrap: wrap;
        gap: var(--space-2);
        padding: 0 var(--space-3) var(--space-2);
    }

    .composer-attachment {
        display: inline-flex;
        align-items: center;
        gap: var(--space-2);
        max-width: 100%;
        border: 1px solid var(--line);
        border-radius: 999px;
        padding: var(--space-1) var(--space-2);
        font: 500 var(--font-size-compact) / var(--line-height-compact) var(--font-mono);
    }

    .composer-attachment.failed {
        border-color: var(--danger);
    }

    .composer-attachment progress {
        width: 4rem;
    }

    .attachment-name {
        max-width: 16rem;
        overflow: hidden;
        text-overflow: ellipsis;
        white-space: nowrap;
    }

    .composer-attachment button,
    .composer-attach-button,
    .composer-retry-button,
    .composer-queue-button,
    .composer-notify-button {
        border: 0;
        background: transparent;
        color: var(--text-muted);
        cursor: pointer;
        pointer-events: auto;
        font: inherit;
    }

    .composer-attach-button,
    .composer-retry-button,
    .composer-queue-button,
    .composer-notify-button {
        display: inline-grid;
        flex: 0 0 auto;
        width: 2.35rem;
        height: 2.35rem;
        place-items: center;
        border-radius: 999px;
        padding: 0;
    }

    .composer-attach-button:hover:not(:disabled),
    .composer-retry-button:hover:not(:disabled),
    .composer-queue-button:hover:not(:disabled),
    .composer-notify-button:hover:not(:disabled) {
        background: var(--bg-subtle);
        color: var(--text-strong);
    }

    .composer-attach-button:disabled,
    .composer-retry-button:disabled,
    .composer-queue-button:disabled,
    .composer-notify-button:disabled {
        cursor: not-allowed;
        opacity: 0.55;
    }

    .composer-send-button.stop {
        background: var(--danger);
        color: var(--bg);
    }

    .composer-attach-icon,
    .composer-retry-icon,
    .composer-queue-icon,
    .composer-notify-icon {
        width: 1.2rem;
        height: 1.2rem;
        fill: none;
        stroke: currentColor;
        stroke-linecap: round;
        stroke-linejoin: round;
        stroke-width: 2;
    }

    .composer-model-select {
        width: clamp(5rem, 22vw, 16rem);
        min-width: 0;
        height: 2.35rem;
        padding: var(--space-1) var(--space-2);
        border: 1px solid var(--line-strong);
        border-radius: var(--radius-soft);
        background: var(--bg-raised);
        color: var(--text);
        font: inherit;
        font-size: var(--font-size-compact);
        cursor: pointer;
        text-overflow: ellipsis;
    }
    .composer-model-select:hover:not(:disabled) { background: var(--interactive-hover); }
    .composer-model-select:disabled { color: var(--text-faint); cursor: default; }
    .composer-model-select:focus-visible, .model-config-refresh:focus-visible {
        outline: 2px solid var(--accent);
        outline-offset: 2px;
    }
    .composer-model-status {
        display: flex;
        flex-wrap: wrap;
        gap: var(--space-1) var(--space-3);
        padding: 0 var(--space-3) var(--space-2);
        color: var(--text-muted);
        font-size: var(--font-size-compact);
        line-height: var(--line-height-compact);
        overflow-wrap: anywhere;
    }
    .composer-model-status strong { color: var(--text); font-weight: 500; }
    .composer-model-status .model-config-error { color: var(--danger); flex-basis: 100%; }
    .model-config-refresh {
        border: 0;
        padding: 0;
        background: transparent;
        color: var(--text-muted);
        font: inherit;
        text-decoration: underline;
        text-underline-offset: 0.15em;
        cursor: pointer;
    }
    .model-config-refresh:hover { color: var(--text-strong); }

    .composer-submit-actions {
        display: flex;
        min-width: 0;
        align-items: center;
        gap: var(--space-2);
    }

    @media (max-width: 960px) {
        .console-history.with-task-pane {
            grid-template-columns: minmax(0, 1fr);
            grid-template-rows: minmax(0, 1fr) minmax(0, 1fr);
        }
    }
</style>
