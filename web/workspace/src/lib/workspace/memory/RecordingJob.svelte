<script lang="ts">
  import type { RecordingJobFailure, RecordingJobObservation } from './journal-api.ts';
  let { job }: { job: RecordingJobObservation | null } = $props();
  const jobStates = {
    pending: '待機・実行中（未完了）',
    finalizing: '終了・資源解放処理中（未完了）',
    completed: '終了・資源解放済み',
    failed: '失敗',
  };
  const attemptStates = { reserved: '予約済み', dispatching: 'dispatch中', dispatched: 'dispatch済み', completed: '完了', failed: '失敗' };
  const cleanupStates = { pending: '待機中', executing: '実行中', completed: '完了', failed: '失敗' };
  const failureStates = {
    known: '保存された失敗理由',
    legacy_without_facts: '旧履歴のため失敗の詳細なし',
    unsupported: '失敗情報の形式に未対応',
    corrupt: '失敗情報が破損',
    not_visible: '失敗情報は閲覧不可',
  };
</script>

{#snippet failure(label: string, value: RecordingJobFailure)}
  <div class="failure">
    <p>{label}: {failureStates[value.state]}</p>
    {#if value.domain !== null || value.reason !== null}
      <p class="failure-code">{#if value.domain !== null}<code>{value.domain}</code>{/if}{#if value.domain !== null && value.reason !== null} · {/if}{#if value.reason !== null}<code>{value.reason}</code>{/if}</p>
    {/if}
    {#if value.explanation !== null}<p>{value.explanation}</p>{/if}
  </div>
{/snippet}

<div class="recording-job">
  <h3>最新の保持済み記録Job</h3>
  {#if job}
    <dl>
      <div><dt>Job</dt><dd class:attention={job.state === 'finalizing'} class:error={job.state === 'failed'}>{jobStates[job.state]}</dd></div>
      <div><dt>結果</dt><dd>{job.result_accepted ? '受理済み（Job完了とは別）' : '未受理'}</dd></div>
      <div><dt>反映</dt><dd>{job.application === 'applied' ? '適用済み' : job.application === 'not_required' ? '不要（記録成功を意味しません）' : '未確定'}</dd></div>
      <div><dt>終了処理</dt><dd class:error={job.cleanup_state === 'failed'}>{job.cleanup_state === null ? '保存された状態なし' : cleanupStates[job.cleanup_state]}</dd></div>
      <div><dt>Job入力</dt><dd>{job.input_disposition === 'available' ? '利用可能' : job.input_disposition === 'reclaimed' ? '回収済み' : '明示消去済み'}</dd></div>
    </dl>
    {#if job.failure}{@render failure('Jobの失敗', job.failure)}{/if}
    {#if job.cleanup_failure}{@render failure('終了処理の失敗', job.cleanup_failure)}{/if}
    <p class="muted">このJobの観測です。Journal全範囲の記録完了や、元Worker・原資料の削除状態とは別です。</p>
    <details>
      <summary>Jobとattemptの識別情報</summary>
      <dl>
        <div><dt>Job ID</dt><dd><code>{job.job_id}</code></dd></div>
        <div><dt>Attempt ID</dt><dd><code>{job.attempt_id}</code></dd></div>
        <div><dt>Attempt</dt><dd>{job.attempt} · {attemptStates[job.attempt_state]}</dd></div>
      </dl>
    </details>
  {:else}
    <p class="muted">保持済みJobの観測はありません。Journalの記録完了を示すものではありません。</p>
  {/if}
</div>

<style>
  .recording-job { display: grid; gap: var(--space-2); min-width: 0; }
  h3, p, dl, dd { margin: 0; overflow-wrap: anywhere; }
  h3 { font-size: var(--font-size-body); }
  dl { display: grid; gap: var(--space-1); }
  dl > div { display: grid; grid-template-columns: 5.5rem minmax(0, 1fr); gap: var(--space-2); }
  dt { color: var(--text-muted); }
  .failure { color: var(--danger); display: grid; gap: var(--space-1); }
  .failure-code, code { overflow-wrap: anywhere; }
  .muted { color: var(--text-muted); }
  .attention { color: var(--warning); }
  .error { color: var(--danger); }
  details dl { margin-top: var(--space-2); }
</style>
