import type {
  UserNotification as WireNotification,
  UserNotificationsResponse,
} from "#lib/generated/ticket-api.ts";

export type UserNotification = Omit<WireNotification, "read_at"> & {
  read_at: string | null;
};

export type NotificationPage =
  & Omit<UserNotificationsResponse, "items" | "next_cursor">
  & {
    items: UserNotification[];
    next_cursor: string | null;
  };

export type NotificationState = {
  items: UserNotification[];
  loading: boolean;
  connected: boolean;
  error: string | null;
  nextCursor: string | null;
  catchupPending: boolean;
  reading: string | null;
};

export interface NotificationGateway {
  page(
    query: { cursor?: string; after?: string },
    signal: AbortSignal,
  ): Promise<NotificationPage>;
  read(id: string, signal: AbortSignal): Promise<UserNotification>;
}

// WSは保存されたviewの無効化だけを伝える。受信やpanelの開閉では既読にせず、
// 明示的な通知単位の操作だけで既読を保存する。
export class NotificationController {
  state: NotificationState = {
    items: [],
    loading: true,
    connected: false,
    error: null,
    nextCursor: null,
    catchupPending: false,
    reading: null,
  };
  #sync: string | null = null;
  #abort = new AbortController();
  #generation = 0;
  #disposed = false;
  #pending = false;
  #history = false;
  #running = false;
  #initialized = false;

  constructor(
    private readonly gateway: NotificationGateway,
    private readonly changed: (state: NotificationState) => void,
  ) {}

  #publish(patch: Partial<NotificationState>): void {
    if (this.#disposed) return;
    this.state = { ...this.state, ...patch };
    this.changed(this.state);
  }

  #merge(items: UserNotification[], removed: string[] = []): void {
    const values = new Map(this.state.items.map((item) => [item.id, item]));
    for (const id of removed) values.delete(id);
    for (const item of items) values.set(item.id, item);
    this.#publish({
      items: [...values.values()].sort((a, b) =>
        b.at.localeCompare(a.at) ||
        b.id.localeCompare(a.id, undefined, { numeric: true })
      ),
    });
  }

  disconnected(): void {
    ++this.#generation;
    this.#abort.abort();
    this.#abort = new AbortController();
    this.#initialized = false;
    this.#pending = false;
    this.#history = false;
    // 失効や切断中は保護された参照を表示しない。本人に束縛した変更cursorだけを
    // 通常の再接続まで保持し、account/workspace切替ではcontrollerごと破棄する。
    this.#publish({
      items: [],
      connected: false,
      loading: false,
      nextCursor: null,
      reading: null,
    });
  }

  subscribed(): void {
    if (this.#disposed) return;
    this.#publish({ connected: true, loading: true });
    this.invalidate();
  }

  invalidate(): void {
    if (this.#disposed || !this.state.connected) return;
    this.#pending = true;
    void this.#drain();
  }

  open(): void {
    if (this.#disposed || !this.state.connected) return;
    this.#history = true;
    this.#pending = true;
    void this.#drain();
  }

  async #drain(): Promise<void> {
    if (this.#running) return;
    this.#running = true;
    try {
      while (this.#pending && !this.#disposed && this.state.connected) {
        this.#pending = false;
        const generation = this.#generation;
        const signal = this.#abort.signal;
        this.#publish({ loading: true, error: null });
        try {
          if (!this.#initialized || this.#history) {
            this.#history = false;
            const count = Math.max(20, this.state.items.length);
            let cursor: string | undefined;
            let items: UserNotification[] = [];
            let page: NotificationPage;
            let firstSync: string | undefined;
            let historyPages = 0;
            // 明示的に開くときだけ表示範囲の現在可視性も再確認する。
            // pollingや保存previewの保持で失効した対象を表示し続けない。
            do {
              page = await this.gateway.page(cursor ? { cursor } : {}, signal);
              if (generation !== this.#generation || this.#disposed) break;
              firstSync ??= page.sync_cursor;
              ++historyPages;
              items = [...items, ...page.items];
              cursor = page.next_cursor ?? undefined;
            } while (cursor && items.length < count && historyPages < 5);
            if (generation !== this.#generation || this.#disposed) continue;
            this.#publish({ items, nextCursor: page!.next_cursor });
            this.#sync ??= firstSync!;
            this.#initialized = true;
          }
          // 適用済みのpageだけcursorを進める。長い切断後も一度に最大5pageとし、
          // 残りは継続操作を表示する。最新pageへの置換で未取得の隙間を飛ばさない。
          for (let batch = 0; batch < 5; ++batch) {
            const after = this.#sync!;
            const page = await this.gateway.page({ after }, signal);
            if (generation !== this.#generation || this.#disposed) break;
            this.#merge(page.items, page.removed_ids);
            this.#sync = page.next_cursor ?? page.sync_cursor;
            this.#publish({ catchupPending: page.next_cursor !== null });
            if (!page.next_cursor) break;
            if (page.next_cursor === after) {
              throw new Error("Notification cursor did not advance");
            }
          }
        } catch {
          if (generation === this.#generation && !this.#disposed) {
            this.#publish({
              items: [],
              error:
                "Notifications could not be loaded. Retry to check current access.",
            });
          }
        } finally {
          if (generation === this.#generation) {
            this.#publish({ loading: false });
          }
        }
      }
    } finally {
      this.#running = false;
      if (this.#pending && this.state.connected && !this.#disposed) {
        void this.#drain();
      }
    }
  }

  async older(): Promise<void> {
    if (
      !this.state.nextCursor || this.state.loading || this.#running ||
      !this.state.connected || this.#disposed
    ) return;
    this.#running = true;
    const generation = this.#generation;
    this.#publish({ loading: true, error: null });
    try {
      const page = await this.gateway.page(
        { cursor: this.state.nextCursor },
        this.#abort.signal,
      );
      if (generation !== this.#generation || this.#disposed) return;
      this.#merge(page.items, page.removed_ids);
      this.#publish({ nextCursor: page.next_cursor });
    } catch {
      if (generation === this.#generation) {
        this.#publish({
          items: [],
          error: "Older notifications could not be loaded.",
        });
      }
    } finally {
      if (generation === this.#generation) this.#publish({ loading: false });
      this.#running = false;
      if (this.#pending && this.state.connected && !this.#disposed) {
        void this.#drain();
      }
    }
  }

  async markRead(id: string): Promise<void> {
    if (this.state.reading || !this.state.connected || this.#disposed) return;
    const generation = this.#generation;
    this.#publish({ reading: id, error: null });
    try {
      const item = await this.gateway.read(id, this.#abort.signal);
      if (generation !== this.#generation || this.#disposed) return;
      this.#merge([item]);
    } catch {
      if (generation === this.#generation) {
        this.#publish({
          items: [],
          error:
            "Read status could not be confirmed. Retry notifications to check saved state.",
        });
      }
    } finally {
      if (generation === this.#generation) this.#publish({ reading: null });
    }
  }

  dispose(): void {
    this.#disposed = true;
    ++this.#generation;
    this.#abort.abort();
    this.state = { ...this.state, items: [] };
  }
}
