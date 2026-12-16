import type { ChatConversation, ChatMessage, ChatMessagePage, ChatReceiveResponse, MessagingCommand, MessagingEvent, MessagingResult, MessagingSelector } from '#lib/generated/chat-api.ts';
import type { WorkspaceMessagingConnection } from '../messaging-transport.ts';
import { ConversationApiError, parseConversation, parseConversationPage, parseConversationReceive } from './conversation-api.ts';
import { conversationOperationId, type ConversationAttempt, type ConversationScope } from './conversation-attempt.ts';

export type ConversationMessagingObserver = {
  onPage(page: ChatMessagePage, messages: ChatMessage[], hasOlder: boolean): void;
  onStatus(status: 'connecting' | 'open' | 'closed'): void;
  onAccessLost(): void;
  onError(error: ConversationApiError): void;
};
type Connect = (listener: {
  onEvent(event: MessagingEvent): void;
  onStatus(status: 'connecting' | 'open' | 'closed', failure?: { kind: string }): void;
}) => WorkspaceMessagingConnection;

/** 保存pageだけが履歴cursorを進める。POST ACKやsequenceの隣接性には依存しない。 */
export class ConversationMessagingClient {
  #connection: WorkspaceMessagingConnection;
  #conversation: ChatConversation | null = null;
  #messages: ChatMessage[] = [];
  #initialized = false;
  #hasOlder = false;
  #loadingOlder = false;
  #subscriptionId: string | null = null;
  #subscribingEpoch: number | null = null;
  #epoch = 0;
  #closed = false;
  constructor(readonly scope: ConversationScope, readonly signal: AbortSignal, readonly observer: ConversationMessagingObserver, connect: Connect) {
    this.#connection = connect({
      onStatus: (status, failure) => {
        if (this.#closed || signal.aborted) return;
        if (failure?.kind === 'authorization') {
          // 共有接続での失権。会話の特定の要求が拒否されたとは限らない。
          this.close();
          observer.onAccessLost();
          return;
        }
        this.#epoch++;
        this.#subscriptionId = null;
        observer.onStatus(status);
        if (status === 'open') void this.#subscribe(this.#epoch);
      },
      onEvent: event => {
        if (this.#closed || signal.aborted || event.subscription_id !== this.#subscriptionId) return;
        if (event.kind === 'messages') {
          try { this.#accept(event.page); }
          catch { this.#fail(new ConversationApiError(null)); }
        } else {
          this.#subscriptionId = null;
          if (event.reason === 'access_revoked') this.#fail(new ConversationApiError(403));
          else { observer.onStatus('connecting'); void this.#subscribe(++this.#epoch); }
        }
      },
    });
    // 既に失権している接続ではconnectが返る前に通知される。
    if (this.#closed) this.#connection.close();
    else signal.addEventListener('abort', () => this.close(), { once: true });
  }
  #current(epoch: number): boolean { return !this.#closed && !this.signal.aborted && epoch === this.#epoch; }
  #selector(): MessagingSelector {
    if (!this.#conversation) throw new ConversationApiError(null);
    return { subject_id: this.scope.subjectId, conversation_id: this.#conversation.id, after_sequence: this.#messages.at(-1)?.sequence ?? 0 };
  }
  async #request(command: MessagingCommand): Promise<MessagingResult> {
    try {
      const result = await this.#connection.request(command, this.signal);
      if (result.kind === 'rejected') throw new ConversationApiError(result.status);
      return result;
    } catch (error) { throw error instanceof ConversationApiError ? error : new ConversationApiError(null); }
  }
  async #subscribe(epoch: number): Promise<void> {
    this.#subscribingEpoch = epoch;
    try {
      if (!this.#conversation) {
        const result = await this.#request({ kind: 'open', request: { subject_id: this.scope.subjectId, operation_id: conversationOperationId(this.scope.subjectId) } });
        if (!this.#current(epoch)) return;
        if (result.kind !== 'opened') throw new ConversationApiError(null);
        this.#conversation = parseConversation(result.conversation, this.scope);
      }
      // 最新のbounded snapshotを先に表示し、その末尾から購読する。間の新着は購読のcatch-upが回収する。
      if (!this.#initialized) {
        const result = await this.#request({ kind: 'history', selector: this.#selector(), query: { after_sequence: null, before_sequence: Number.MAX_SAFE_INTEGER, limit: 100 } });
        if (!this.#current(epoch)) return;
        if (result.kind !== 'history') throw new ConversationApiError(null);
        this.#accept(result.page, { before: Number.MAX_SAFE_INTEGER });
        this.#initialized = true;
      }
      const result = await this.#request({ kind: 'subscribe', selector: this.#selector() });
      if (!this.#current(epoch)) return;
      if (result.kind !== 'subscribed') throw new ConversationApiError(null);
      this.#subscriptionId = result.subscription_id;
      this.#accept(result.page);
      this.observer.onStatus('open');
    } catch (error) {
      if (this.#current(epoch)) {
        this.observer.onStatus('closed');
        this.#fail(error instanceof ConversationApiError ? error : new ConversationApiError(null));
      }
    } finally {
      if (this.#subscribingEpoch === epoch) this.#subscribingEpoch = null;
    }
  }
  #accept(value: unknown, older?: { before: number }): void {
    if (!this.#conversation || this.signal.aborted || this.#closed) return;
    const page = parseConversationPage(value, this.scope, this.#conversation.id, 0);
    const cursor = this.#messages.at(-1)?.sequence ?? 0;
    const saved = new Map(this.#messages.map(m => [m.id, m]));
    const sequences = new Set(this.#messages.map(m => m.sequence));
    // 本人の一つの操作に別の履歴行があれば、到着順で保存・競合のどちらかを選ばない。
    const userOperations = new Set(this.#messages.filter(m => m.sender.kind === 'user').map(m => m.operation_id));
    const incoming: ChatMessage[] = [];
    for (const m of page.messages) {
      if (older && m.sequence >= older.before) throw new ConversationApiError(null);
      const previous = saved.get(m.id);
      if (previous) {
        if (JSON.stringify(previous) !== JSON.stringify(m)) throw new ConversationApiError(null);
      } else {
        if (sequences.has(m.sequence) || (!older && m.sequence <= cursor)) throw new ConversationApiError(null);
        if (m.sender.kind === 'user') {
          if (userOperations.has(m.operation_id)) throw new ConversationApiError(null);
          userOperations.add(m.operation_id);
        }
        incoming.push(m);
      }
    }
    this.#messages = older ? [...incoming, ...this.#messages] : [...this.#messages, ...incoming];
    if (older) this.#hasOlder = page.has_more;
    // 過去pageの取得中に受けた新着のconversation metadataを巻き戻さない。
    if (!older || !this.#initialized) this.#conversation = page.conversation;
    this.observer.onPage({ ...page, conversation: this.#conversation }, [...this.#messages], this.#hasOlder);
  }
  #fail(error: ConversationApiError): void {
    this.observer.onError(error);
    // A malformed conversation result cannot terminate unrelated Worker subscriptions.
    if ([401, 403, 404].includes(error.status ?? 0)) this.close();
  }
  async refresh(): Promise<void> {
    if (this.#closed || this.signal.aborted) return;
    // 明示再同期はOpen/Subscribeのunknown後にもlive購読を復元する。自動再送loopにはしない。
    if (!this.#subscriptionId) {
      if (this.#subscribingEpoch === this.#epoch) return;
      this.observer.onStatus('connecting');
      await this.#subscribe(++this.#epoch);
      return;
    }
    const epoch = this.#epoch;
    const selector = this.#selector();
    const result = await this.#request({ kind: 'history', selector, query: { after_sequence: selector.after_sequence, before_sequence: null, limit: 100 } });
    if (!this.#current(epoch)) return;
    if (result.kind !== 'history') throw new ConversationApiError(null);
    this.#accept(result.page);
  }
  async loadOlder(): Promise<void> {
    const before = this.#messages[0]?.sequence;
    if (!before || !this.#hasOlder || this.#loadingOlder || this.#closed || this.signal.aborted) return;
    this.#loadingOlder = true;
    const epoch = this.#epoch;
    try {
      const result = await this.#request({ kind: 'history', selector: this.#selector(), query: { after_sequence: null, before_sequence: before, limit: 100 } });
      if (!this.#current(epoch)) return;
      if (result.kind !== 'history') throw new ConversationApiError(null);
      this.#accept(result.page, { before });
    } finally { this.#loadingOlder = false; }
  }
  async post(attempt: ConversationAttempt): Promise<ChatReceiveResponse> {
    if (this.#closed || this.signal.aborted || !this.#conversation || attempt.conversationId !== this.#conversation.id) throw new ConversationApiError(null);
    const result = await this.#request({ kind: 'post', selector: this.#selector(), request: {
      operation_id: attempt.operationId, text: attempt.text, reply_to: attempt.replyTo, work_ref: attempt.workRef,
    } });
    if (result.kind !== 'saved') throw new ConversationApiError(null);
    return parseConversationReceive(result.response, this.scope, attempt);
  }
  close(): void {
    if (this.#closed) return;
    this.#closed = true; this.#epoch++; this.#subscriptionId = null;
    this.#connection?.close();
  }
}
