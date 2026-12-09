// 実Router/SQLite fixtureの応答を本番Web parserへ渡す。live認証やRuntimeを代替した境界はRust側に記す。
import { parseTicketDetail, parseTicketEvent } from "../src/lib/workspace/api/ticket-browser.ts";

const log = await Deno.readTextFile(Deno.args[0]);
const records = log.split("\n").filter((line) => line.startsWith("T945_POST_CONTRACT="))
  .map((line) => JSON.parse(line.slice("T945_POST_CONTRACT=".length)));
const counts = { detail: 0, history: 0, single: 0, edit: 0 };
for (const record of records) {
  const shape = record.shape as keyof typeof counts;
  if (!(shape in counts)) throw new Error(`Unknown read shape: ${shape}`);
  counts[shape]++;
  const posts = shape === "single"
    ? [parseTicketEvent(record.value)]
    : (() => { const detail = parseTicketDetail(record.value); return [detail.initial_post, ...detail.events]; })();
  for (const post of posts) {
    const author = post.author ?? "";
    const resolved = author.startsWith("worker:runtime-a/") || author.startsWith("worker:runtime-b/");
    if (resolved !== (post.author_worker_key !== null)) throw new Error("Author reference was lost or misattributed");
    if (post.edited_by && (!post.edited_by.startsWith("worker:") || !/^W-\d+$/.test(post.edited_by_worker_key ?? ""))) {
      throw new Error("Editor audit identity/reference was lost");
    }
  }
}
if (JSON.stringify(counts) !== JSON.stringify({ detail: 1, history: 1, single: 5, edit: 5 })) {
  throw new Error(`Incomplete API read shapes: ${JSON.stringify(counts)}`);
}
console.log(`PASS real SQLite/router -> Web parser: ${JSON.stringify(counts)}`);
