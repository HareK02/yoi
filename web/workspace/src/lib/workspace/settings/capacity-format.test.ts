declare const Deno: { test(name: string, fn: () => void): void };
function assertEquals(actual: string, expected: string): void {
  if (actual !== expected) {
    throw new Error(`Expected ${expected}, got ${actual}`);
  }
}
function assertThrows(fn: () => void, type: typeof RangeError): void {
  try {
    fn();
  } catch (error) {
    if (error instanceof type) return;
    throw error;
  }
  throw new Error("Expected a RangeError");
}
import { formatCapacityBytes } from "./capacity-format.ts";

Deno.test("capacity byte formatting preserves zero, unit boundaries and rounded promotion", () => {
  for (
    const [bytes, expected] of [
      [0n, "0 B"],
      [1n, "1 B"],
      [1023n, "1023 B"],
      [1024n, "1 KiB"],
      [1029n, "1 KiB"],
      [1030n, "1.01 KiB"],
      [1536n, "1.5 KiB"],
      [1048570n, "1023.99 KiB"],
      [1048571n, "1 MiB"],
      [1024n ** 4n, "1 TiB"],
      [9007199254740993n, "8 PiB"],
      [18446744073709551615n, "16 EiB"],
    ] as const
  ) assertEquals(formatCapacityBytes(bytes), expected);
});

Deno.test("capacity formatter rejects negative observations instead of showing a plausible zero", () => {
  assertThrows(() => formatCapacityBytes(-1n), RangeError);
});
