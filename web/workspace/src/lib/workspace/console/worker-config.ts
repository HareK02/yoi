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
            "Configuration result unknown. Refresh model settings.",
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
            "Configuration result unknown: connection unavailable. Refresh model settings.",
          ),
        );
      }
    });
  }

  receive(event: ConfigResultEvent): boolean {
    const pending = this.#pending.get(event.data.request_id);
    if (!pending) return false;
    this.#pending.delete(event.data.request_id);
    clearTimeout(pending.timer);
    pending.resolve(event.data.result);
    return true;
  }

  disconnect(): void {
    for (const pending of this.#pending.values()) {
      clearTimeout(pending.timer);
      pending.reject(
        new Error(
          "Configuration result unknown: connection closed. Refresh model settings.",
        ),
      );
    }
    this.#pending.clear();
  }
}

export type ModelPair = { ref: string; reasoning: string | number | null };
type ModelValue = string | ModelPair;

export function asPair(value: ModelValue): ModelPair {
  return typeof value === "string" ? { ref: value, reasoning: null } : value;
}

export function modelChoices(descriptor: ConfigDescriptor | null) {
  return (descriptor?.choices ?? []).flatMap(({ value, label, metadata }) => {
    if (typeof value !== "string" || !value) return [];
    const limits = metadata && typeof metadata === "object" ? metadata : {};
    const levels: unknown = "efforts" in limits ? limits.efforts : null;
    const efforts: string[] = Array.isArray(levels) &&
        levels.every((level) =>
          typeof level === "string" && level.length > 0
        ) &&
        new Set(levels).size === levels.length
      ? levels
      : [];
    return [{
      ref: value,
      label,
      efforts,
      budget: "budget_tokens" in limits && limits.budget_tokens === true,
    }];
  });
}
type ModelState = ConfigState & {
  effective: ModelValue;
  pending: ModelValue | null;
};

function isModelValue(value: unknown): value is ModelValue {
  if (typeof value === "string") return true;
  if (
    !value || typeof value !== "object" || !("ref" in value) ||
    typeof value.ref !== "string" || !("reasoning" in value)
  ) return false;
  const { reasoning } = value;
  return reasoning === null || typeof reasoning === "string" ||
    Number.isSafeInteger(reasoning);
}

function isModelState(state: ConfigState): state is ModelState {
  return state.key === MODEL_CONFIG_KEY &&
    Number.isSafeInteger(state.state_sequence) && state.state_sequence >= 0 &&
    isModelValue(state.effective) &&
    (state.pending === null || isModelValue(state.pending));
}

export type ModelSettingsSnapshot = {
  descriptor: ConfigDescriptor | null;
  current: ModelState | null;
  busy: boolean;
  ready: boolean;
  requested: ModelPair | null;
  error: string | null;
};

export function selectedModel(
  { requested, current }: ModelSettingsSnapshot,
): ModelPair | null {
  const value = requested ?? current?.pending ?? current?.effective;
  return value == null ? null : asPair(value);
}

export function configValueLabel(value: unknown): string {
  return typeof value === "string" ? value : JSON.stringify(value) ?? "Unknown";
}

export function formatConfigState(state: ConfigState): string {
  let result = `${state.key}: ${configValueLabel(state.effective)}`;
  if (state.pending !== null) {
    result += `; pending: ${configValueLabel(state.pending)}`;
  }
  if (state.failure !== null) {
    result += `; preparation failed: ${state.failure}`;
  }
  return result;
}

export function formatConfigListing(descriptors: ConfigDescriptor[]): string {
  if (descriptors.length === 0) return "No config settings available.";
  const lines = descriptors.map((descriptor) =>
    `${descriptor.key} (${descriptor.owner}, ${
      descriptor.writable ? "writable" : "read-only"
    }, ${descriptor.apply_at})`
  );
  return `Config settings:\n${lines.join("\n")}`;
}

/** Shared correlated list/get/set flows used by both the model settings
 *  and the generic keyed settings. `hint` names the settings in errors. */
async function fetchListed(
  client: WorkerConfigClient,
  hint: string,
): Promise<ConfigDescriptor[]> {
  const result = await client.request({
    method: "config_list",
    params: { request_id: crypto.randomUUID() },
  });
  if (result.kind === "rejected") {
    throw new Error(`${result.code}: ${result.message}`);
  }
  if (result.kind !== "listed") {
    throw new Error(`Unexpected configuration response. Refresh ${hint}.`);
  }
  return result.settings;
}

async function fetchValue(
  client: WorkerConfigClient,
  key: string,
  hint: string,
): Promise<ConfigState> {
  const result = await client.request({
    method: "config_get",
    params: { request_id: crypto.randomUUID(), key },
  });
  if (result.kind === "rejected") {
    throw new Error(`${result.code}: ${result.message}`);
  }
  if (result.kind !== "value") {
    throw new Error(`Unexpected configuration response. Refresh ${hint}.`);
  }
  return result.state;
}

async function writeValue(
  client: WorkerConfigClient,
  key: string,
  value: unknown,
  expectedStateSequence: number,
  hint: string,
): Promise<ConfigState> {
  const result = await client.request({
    method: "config_set",
    params: {
      request_id: crypto.randomUUID(),
      key,
      value,
      expected_state_sequence: expectedStateSequence,
    },
  });
  if (result.kind === "rejected") {
    throw new Error(`${result.code}: ${result.message}`);
  }
  if (result.kind !== "value") {
    throw new Error(`Unexpected configuration response. Refresh ${hint}.`);
  }
  return result.state;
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
  #acceptedSequence = 0;

  constructor(
    readonly client: WorkerConfigClient,
    readonly changed: (snapshot: ModelSettingsSnapshot) => void,
    readonly notify: (message: string) => void,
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
    if (clear) this.#acceptedSequence = 0;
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

  select(ref: string, effort?: string | null): Promise<void> {
    if (this.#operation) return this.#operation;
    const { descriptor, current } = this.#snapshot;
    if (!descriptor?.writable || !current || !this.#snapshot.ready) {
      return Promise.resolve();
    }
    const target = modelChoices(descriptor).find((choice) =>
      choice.ref === ref
    );
    if (!target) return Promise.resolve();
    const previous = asPair(current.pending ?? current.effective);
    let reasoning = previous.reasoning;
    if (effort !== undefined) {
      if (
        ref !== previous.ref || !target.efforts.length ||
        (effort !== null && !target.efforts.includes(effort))
      ) return Promise.resolve();
      reasoning = effort;
    } else if (
      typeof reasoning === "string"
        ? !target.efforts.includes(reasoning)
        : !target.budget
    ) {
      reasoning = null;
    }
    if (
      previous.ref === ref && previous.reasoning === reasoning &&
      current.failure === null
    ) return Promise.resolve();
    const value = { ref, reasoning };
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
      if (result.kind !== "value" || !isModelState(result.state)) {
        throw new Error(
          "Unexpected configuration response. Refresh model settings.",
        );
      }
      // An acceptance receipt may be old. Keep only its sequence floor; Get owns current state.
      this.#acceptedSequence = Math.max(
        this.#acceptedSequence,
        result.state.state_sequence,
      );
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

  #acceptState(state: ConfigState, descriptor: ConfigDescriptor): void {
    if (!isModelState(state)) {
      throw new Error(
        "Unsupported model state or state sequence. Refresh model settings.",
      );
    }
    // A delayed older reply must not move a known state sequence backwards.
    if (
      state.state_sequence < this.#acceptedSequence ||
      state.state_sequence < (this.#snapshot.current?.state_sequence ?? 0)
    ) {
      throw new Error(
        "Stale model state. Refresh model settings.",
      );
    }
    if (
      state.failure !== null &&
      (this.#snapshot.current?.failure !== state.failure ||
        this.#snapshot.current.state_sequence !== state.state_sequence)
    ) {
      this.notify(`Model application failed: ${state.failure}`);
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
          const message = error instanceof Error
            ? error.message
            : String(error);
          this.notify(message);
          // 書込みは再送せず、競合・結果不明時にも正本を取り直す。
          if (this.#snapshot.requested) this.#refreshRequested = true;
          this.#update({ ready: false, error: message });
        }
      } finally {
        if (generation === this.#generation) {
          this.#operation = null;
          this.#update({ busy: false, requested: null });
          const refresh = this.#refreshRequested;
          this.#refreshRequested = false;
          if (refresh) void this.refresh();
        }
      }
    });
    this.#operation = running;
    return running;
  }
}

export type GenericConfigCommand =
  | { kind: "list" }
  | { kind: "show"; key?: string }
  | { kind: "set"; key: string; value: unknown };

/** Key-generic settings operations behind the Console `:config` command.
 *  Shares the model settings' correlated client and list/get/set flows;
 *  `core.model` writes stay with the dedicated model picker flow. */
export class WorkerGenericConfig {
  constructor(readonly client: WorkerConfigClient) {}

  async run(command: GenericConfigCommand): Promise<string> {
    switch (command.kind) {
      case "list": {
        const settings = await fetchListed(this.client, "config settings");
        return formatConfigListing(settings);
      }
      case "show": {
        if (command.key) {
          return formatConfigState(
            await fetchValue(this.client, command.key, "config settings"),
          );
        }
        const settings = await fetchListed(this.client, "config settings");
        const lines: string[] = [];
        for (const descriptor of settings) {
          lines.push(
            formatConfigState(
              await fetchValue(this.client, descriptor.key, "config settings"),
            ),
          );
        }
        return lines.length > 0 ? lines.join("\n") : "No config settings available.";
      }
      case "set": {
        if (command.key === MODEL_CONFIG_KEY) {
          throw new Error("Use the model picker to change core.model.");
        }
        const current = await fetchValue(
          this.client,
          command.key,
          "config settings",
        );
        await writeValue(
          this.client,
          command.key,
          command.value,
          current.state_sequence,
          "config settings",
        );
        const fresh = await fetchValue(
          this.client,
          command.key,
          "config settings",
        );
        return formatConfigState(fresh);
      }
    }
  }
}
