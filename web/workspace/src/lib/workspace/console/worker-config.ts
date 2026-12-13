import type {
  ConfigDescriptor,
  ConfigResponse,
  ConfigState,
  Event,
  Method,
} from "#lib/generated/protocol.ts";

// Rust owns the shared wire contract, including generic JSON values.
export type { ConfigDescriptor, ConfigResponse, ConfigState };
export type ConfigMethod = Extract<
  Method,
  { method: "config_list" | "config_get" | "config_set" }
>;
export type ConfigResultEvent = Extract<Event, { event: "config_result" }>;

export const MODEL_CONFIG_KEY = "core.model";

/** Correlated common config operations; a lost response is never a successful write. */
export class WorkerConfigClient {
  readonly #pending = new Map<string, {
    resolve: (result: ConfigResponse) => void;
    reject: (error: Error) => void;
    timer: ReturnType<typeof setTimeout>;
  }>();

  constructor(
    readonly send: (method: ConfigMethod) => void,
    readonly timeoutMs = 10000,
  ) {}

  request(method: ConfigMethod): Promise<ConfigResponse> {
    return new Promise((resolve, reject) => {
      const id = method.params.request_id;
      const timer = setTimeout(() => {
        this.#pending.delete(id);
        reject(
          new Error(
            "Configuration result unknown. Refresh model settings before sending or continuing.",
          ),
        );
      }, this.timeoutMs);
      this.#pending.set(id, { resolve, reject, timer });
      try {
        this.send(method);
      } catch {
        clearTimeout(timer);
        this.#pending.delete(id);
        reject(
          new Error(
            "Configuration result unknown: connection unavailable. Refresh model settings before sending or continuing.",
          ),
        );
      }
    });
  }

  receive(event: ConfigResultEvent): void {
    const pending = this.#pending.get(event.data.request_id);
    if (!pending) return;
    this.#pending.delete(event.data.request_id);
    clearTimeout(pending.timer);
    pending.resolve(event.data.result);
  }

  disconnect(): void {
    for (const pending of this.#pending.values()) {
      clearTimeout(pending.timer);
      pending.reject(
        new Error(
          "Configuration result unknown: connection closed. Refresh model settings before sending or continuing.",
        ),
      );
    }
    this.#pending.clear();
  }
}

export type ModelSettingsSnapshot = {
  descriptor: ConfigDescriptor | null;
  current: ConfigState | null;
  busy: boolean;
  ready: boolean;
  requested: string | null;
  error: string | null;
};

export function configValueLabel(value: unknown): string {
  return typeof value === "string" ? value : JSON.stringify(value) ?? "Unknown";
}

/** Runtime owns effective/pending/state_sequence. Local state only records in-flight intent. */
export class WorkerModelSettings {
  #snapshot: ModelSettingsSnapshot = {
    descriptor: null,
    current: null,
    busy: false,
    ready: false,
    requested: null,
    error: null,
  };
  #operation: Promise<void> | null = null;
  #generation = 0;
  #refreshRequested = false;

  constructor(
    readonly client: WorkerConfigClient,
    readonly changed: (snapshot: ModelSettingsSnapshot) => void,
  ) {}

  snapshot(): ModelSettingsSnapshot {
    return this.#snapshot;
  }

  #update(patch: Partial<ModelSettingsSnapshot>): void {
    this.#snapshot = { ...this.#snapshot, ...patch };
    this.changed(this.#snapshot);
  }

  disconnect(clear = false): void {
    ++this.#generation;
    this.client.disconnect();
    this.#operation = null;
    this.#refreshRequested = false;
    this.#update({
      ...(clear ? { descriptor: null, current: null } : {}),
      busy: false,
      ready: false,
      requested: null,
      error: clear
        ? null
        : "Model settings disconnected. Reconnect to read the current state.",
    });
  }

  refresh(): Promise<void> {
    if (this.#operation) {
      this.#refreshRequested = true;
      return this.#operation;
    }
    return this.#run(async (isCurrent) => {
      const [listed, value] = await Promise.all([
        this.client.request({
          method: "config_list",
          params: { request_id: crypto.randomUUID() },
        }),
        this.client.request({
          method: "config_get",
          params: { request_id: crypto.randomUUID(), key: MODEL_CONFIG_KEY },
        }),
      ]);
      if (!isCurrent()) return;
      if (listed.kind === "rejected") {
        throw new Error(`${listed.code}: ${listed.message}`);
      }
      if (value.kind === "rejected") {
        throw new Error(`${value.code}: ${value.message}`);
      }
      if (listed.kind !== "listed" || value.kind !== "value") {
        throw new Error(
          "Unexpected configuration response. Refresh model settings.",
        );
      }
      const descriptor = listed.settings.find((setting) =>
        setting.key === MODEL_CONFIG_KEY
      );
      if (!descriptor) {
        throw new Error("Model setting unavailable in this Runtime.");
      }
      this.#acceptState(value.state, descriptor);
    });
  }

  select(value: string): Promise<void> {
    if (this.#operation) return this.#operation;
    const { descriptor, current } = this.#snapshot;
    if (!descriptor?.writable || !current || !this.#snapshot.ready) {
      return Promise.resolve();
    }
    if (!descriptor.choices.some((choice) => choice.value === value)) {
      return Promise.resolve();
    }
    this.#update({ requested: value });
    return this.#run(async (isCurrent) => {
      const result = await this.client.request({
        method: "config_set",
        params: {
          request_id: crypto.randomUUID(),
          key: MODEL_CONFIG_KEY,
          value,
          expected_state_sequence: current.state_sequence,
        },
      });
      if (!isCurrent()) return;
      if (result.kind === "rejected") {
        throw new Error(`${result.code}: ${result.message}`);
      }
      if (result.kind !== "value") {
        throw new Error(
          "Unexpected configuration response. Refresh model settings.",
        );
      }
      // A ConfigSet retry receipt is the ORIGINAL acceptance, not a fresh read.
      // Reconcile even a successful receipt before releasing Submit/continue.
      const fresh = await this.client.request({
        method: "config_get",
        params: { request_id: crypto.randomUUID(), key: MODEL_CONFIG_KEY },
      });
      if (!isCurrent()) return;
      if (fresh.kind === "rejected") {
        throw new Error(`${fresh.code}: ${fresh.message}`);
      }
      if (fresh.kind !== "value") {
        throw new Error(
          "Unexpected configuration response. Refresh model settings.",
        );
      }
      this.#acceptState(fresh.state, descriptor);
    });
  }

  async beforeRun(): Promise<boolean> {
    const generation = this.#generation;
    while (generation === this.#generation && this.#operation) {
      await this.#operation;
    }
    return generation === this.#generation && this.#snapshot.ready &&
      !this.#snapshot.error && this.#snapshot.current?.failure === null;
  }

  #acceptState(state: ConfigState, descriptor: ConfigDescriptor): void {
    if (
      state.key !== MODEL_CONFIG_KEY || !Number.isSafeInteger(state.state_sequence) ||
      state.state_sequence < 0 || typeof state.effective !== "string" ||
      (state.pending !== null && typeof state.pending !== "string")
    ) {
      throw new Error(
        "Unsupported model state or state sequence. Refresh model settings before sending or continuing.",
      );
    }
    // A delayed older reply must not move a known state sequence backwards.
    if (
      this.#snapshot.current && state.state_sequence < this.#snapshot.current.state_sequence
    ) {
      throw new Error(
        "Stale model state. Refresh model settings before sending or continuing.",
      );
    }
    this.#update({ descriptor, current: state, ready: true, error: null });
  }

  #run(operation: (isCurrent: () => boolean) => Promise<void>): Promise<void> {
    const generation = this.#generation;
    this.#update({ busy: true, ready: false, error: null });
    // Defer until #operation is assigned, including synchronous fixture responses.
    const running = Promise.resolve().then(async () => {
      if (generation !== this.#generation) return;
      // Replies from an old target/connection may settle, but cannot update this one.
      try {
        await operation(() => generation === this.#generation);
      } catch (error) {
        if (generation === this.#generation) {
          this.#update({
            ready: false,
            error: error instanceof Error ? error.message : String(error),
          });
        }
      } finally {
        if (generation === this.#generation) {
          this.#operation = null;
          this.#update({ busy: false, requested: null });
          const refresh = this.#refreshRequested && !this.#snapshot.error;
          this.#refreshRequested = false;
          if (refresh) void this.refresh();
        }
      }
    });
    this.#operation = running;
    return running;
  }
}
