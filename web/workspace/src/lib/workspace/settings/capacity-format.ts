const units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] as const;

// BigIntで単位選択と丸めを行い、大容量でもbytesの下位桁をNumberへ落とさない。
export function formatCapacityBytes(bytes: bigint): string {
  if (bytes < 0n) throw new RangeError("Capacity cannot be negative");
  let unit = 0;
  let divisor = 1n;
  while (unit < units.length - 1 && bytes >= divisor * 1024n) {
    divisor *= 1024n;
    unit++;
  }
  if (unit === 0) return `${bytes} B`;
  let hundredths = (bytes * 100n + divisor / 2n) / divisor;
  if (hundredths >= 102400n && unit < units.length - 1) {
    divisor *= 1024n;
    unit++;
    hundredths = (bytes * 100n + divisor / 2n) / divisor;
  }
  const fraction = (hundredths % 100n).toString().padStart(2, "0").replace(
    /0+$/,
    "",
  );
  return `${hundredths / 100n}${fraction ? `.${fraction}` : ""} ${units[unit]}`;
}
