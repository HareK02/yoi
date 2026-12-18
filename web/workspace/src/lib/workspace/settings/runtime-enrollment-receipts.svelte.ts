export type EnrollmentReceipt = {
  notice: string;
  approval: { runtimeId: string; binding: string; settledAt: number } | null;
};

export function enrollmentReceipts() {
  const settled = new Set<string>();
  let last = $state.raw<EnrollmentReceipt | null>(null);
  return {
    get last() { return last; },
    has: (id: string) => settled.has(id),
    add: (id: string, receipt: EnrollmentReceipt) => { settled.add(id); last = receipt; },
    clear: () => { settled.clear(); last = null; },
  };
}
