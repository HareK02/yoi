import { assertEquals, assertThrows } from "@std/assert";
// @deno-types="npm:@types/pngjs@6.0.5"
import { PNG } from "pngjs";
import { comparePng } from "../src/png.ts";

function image(width: number, height: number, value: number) {
  const png = new PNG({ width, height, fill: true });
  png.data.fill(value);
  return PNG.sync.write(png);
}

Deno.test("PNG comparison preserves identical and changed pixel counts and encoded output", () => {
  const black = image(1, 1, 0);
  const same = comparePng(black, black);
  assertEquals(same.changedPixels, 0);
  assertEquals(same.totalPixels, 1);
  assertEquals(same.dimensionMismatch, false);
  const different = comparePng(black, image(1, 1, 255));
  assertEquals(different.changedPixels, 1);
  const decoded = PNG.sync.read(different.bytes);
  assertEquals([decoded.width, decoded.height, decoded.data.length], [1, 1, 4]);
});

Deno.test("PNG comparison counts the full canvas when dimensions differ", () => {
  const diff = comparePng(image(1, 1, 255), image(2, 1, 255));
  assertEquals(diff.dimensionMismatch, true);
  assertEquals(diff.changedPixels, 2);
  assertEquals(diff.totalPixels, 2);
  const decoded = PNG.sync.read(diff.bytes);
  assertEquals([decoded.width, decoded.height], [2, 1]);
});

Deno.test("PNG comparison rejects malformed input on either side instead of producing a diff", () => {
  const valid = image(1, 1, 255);
  assertThrows(() => comparePng(new Uint8Array(), valid));
  assertThrows(() => comparePng(valid, new Uint8Array([1, 2, 3])));
});
