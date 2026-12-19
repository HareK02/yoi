import { Buffer } from "node:buffer";
import pixelmatch from "pixelmatch";
// @deno-types="npm:@types/pngjs@6.0.5"
import { PNG } from "pngjs";

// バイト列の比較は、レポート用ブラウザの起動から独立して検証する。
export function comparePng(before: Uint8Array, after: Uint8Array, threshold = 0.1) {
  const beforeImage = PNG.sync.read(Buffer.from(before));
  const afterImage = PNG.sync.read(Buffer.from(after));
  const dimensionMismatch = beforeImage.width !== afterImage.width ||
    beforeImage.height !== afterImage.height;
  const width = Math.max(beforeImage.width, afterImage.width);
  const height = Math.max(beforeImage.height, afterImage.height);
  const diff = new PNG({ width, height, fill: true });
  // 型宣言ではBufferだが、pngjsは零次元のコンストラクタでnullを返す。
  if (!diff.data) throw new Error("PNG comparison requires non-empty image dimensions");
  let changedPixels = width * height;
  if (!dimensionMismatch) {
    changedPixels = pixelmatch(beforeImage.data, afterImage.data, diff.data, width, height, {
      threshold,
      includeAA: false,
    });
  }
  return {
    bytes: PNG.sync.write(diff),
    changedPixels,
    totalPixels: width * height,
    dimensionMismatch,
  };
}
