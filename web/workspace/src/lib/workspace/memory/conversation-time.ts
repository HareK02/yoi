import { formatDate } from "#lib/workspace/api/http.ts";

export type ConversationTime = {
  datetime: string;
  short: string;
  full: string;
};

// Workspaceの既存日時表示と同じ閲覧環境local time。日付とその瞬間のUTC offsetを
// 補足に残し、日付境界やDSTの重複する短い時刻を区別する。欠損を現在時刻で補わない。
export function conversationTime(
  value: string | null | undefined,
): ConversationTime | null {
  if (!value) return null;
  const parts =
    /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.\d+)?(?:Z|[+-](\d{2}):(\d{2}))$/
      .exec(value);
  if (!parts) return null;
  const [year, month, day, hour, minute, second, offsetHour, offsetMinute] =
    parts.slice(1).map(Number);
  const leap = year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0);
  const days = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
  // Dateは2月30日や24:00を翌日へ正規化するため、表示前に暦日も確認する。
  if (
    month < 1 || month > 12 || day < 1 || day > days[month - 1] ||
    hour > 23 || minute > 59 || second > 59 || offsetHour > 23 ||
    offsetMinute > 59
  ) return null;
  const date = new Date(value);
  if (!Number.isFinite(date.getTime())) return null;
  const zone = new Intl.DateTimeFormat(undefined, {
    timeZoneName: "longOffset",
  })
    .formatToParts(date).find((part) => part.type === "timeZoneName")?.value;
  return {
    datetime: value,
    short: date.toLocaleTimeString(undefined, {
      hour: "2-digit",
      minute: "2-digit",
    }),
    full: `${formatDate(value)} (${zone})`,
  };
}
