// @vitest-environment happy-dom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { afterEach, expect, test, vi } from 'vitest';
import { clearWorkspaceAlerts, workspaceAlerts, type WorkspaceAlert } from '#lib/workspace/alerts/store.ts';
import Members from './Members.svelte';
import { SESSION_CHANGED_EVENT } from '#lib/workspace/auth/hosting.ts';
const owner = { account_id: 'owner-account', handle: 'owner', display_name: 'Workspace owner', is_owner: true, membership_key: null };
const member = { account_id: 'member-account', handle: 'alice', display_name: 'Alice Example', is_owner: false, membership_key: 'membership-original' };
afterEach(() => { cleanup(); clearWorkspaceAlerts(); vi.unstubAllGlobals(); });
function boundary(options: { listStatus?: number; saveStatus?: number; unknown?: boolean } = {}) {
  let members = [owner, member];
  let changeKey = 'change-original';
  const fetcher = vi.fn<typeof fetch>().mockImplementation(async (input, init) => {
    const path = String(input);
    if (init?.method === 'POST' || init?.method === 'DELETE') {
      const { operation_key } = JSON.parse(String(init.body));
      if (options.unknown) throw new TypeError('offline');
      if (options.saveStatus) return new Response(null, { status: options.saveStatus });
      if (init.method === 'POST') members = [...members, { ...member, account_id: 'bob-account', handle: 'bob', display_name: 'Bob Example', membership_key: operation_key }];
      else members = members.filter(m => m.account_id !== 'member-account');
      changeKey = operation_key;
      return Response.json({ workspace_id: 'workspace-a', account_id: init.method === 'POST' ? 'bob-account' : 'member-account', membership_key: init.method === 'POST' ? operation_key : null, membership_change_key: changeKey, present: init.method === 'POST', replayed: false });
    }
    if (!path.startsWith('/api/w/workspace-a/members')) throw new Error(`Unexpected path ${path}`);
    if (options.listStatus) return new Response(null, { status: options.listStatus });
    return Response.json({ workspace_id: 'workspace-a', membership_change_key: changeKey, members, next_after_account_id: null });
  });
  vi.stubGlobal('fetch', fetcher);
  return fetcher;
}
test('owner can directly add by account ID, then sees fresh identity and removes with observed key', async () => {
  const changes = vi.fn();
  const unsubscribe = workspaceAlerts.subscribe(changes);
  const fetcher = boundary();
  render(Members, { workspaceId: 'workspace-a' });
  expect(await screen.findByText('Alice Example')).toBeTruthy();
  expect(screen.queryByRole('button', { name: 'Remove @owner' })).toBeNull();
  expect(screen.queryByRole('textbox')).toBeNull();
  await fireEvent.click(screen.getByRole('button', { name: 'Add member' }));
  const input = screen.getByLabelText('Account ID (handle)');
  await waitFor(() => expect(document.activeElement).toBe(input));
  await fireEvent.input(input, { target: { value: 'bob' } });
  await fireEvent.click(screen.getByRole('button', { name: 'Add member' }));
  await screen.findByText('Bob Example');
  const add = fetcher.mock.calls.find(([, init]) => init?.method === 'POST')!;
  expect(JSON.parse(String(add[1]?.body))).toMatchObject({ account_handle: 'bob', expected_membership_change_key: 'change-original' });
  await fireEvent.click(screen.getByRole('button', { name: 'Remove @alice' }));
  await waitFor(() => expect(screen.queryByText('Alice Example')).toBeNull());
  expect(await screen.findByText('Bob Example')).toBeTruthy();
  const remove = fetcher.mock.calls.find(([, init]) => init?.method === 'DELETE')!;
  expect(fetcher.mock.calls.map(([, init]) => init?.method ?? 'GET')).toEqual(['GET', 'POST', 'GET', 'DELETE', 'GET']);
  unsubscribe();
  expect(changes.mock.calls).toEqual([[[]]]);
  expect(remove[0]).toBe('/api/w/workspace-a/members/member-account');
  expect(JSON.parse(String(remove[1]?.body)).expected_membership_key).toBe('membership-original');
});
for (const status of [401, 403, 404]) test(`HTTP ${status} hides privileged member controls`, async () => {
  boundary({ listStatus: status }); render(Members, { workspaceId: 'workspace-a' });
  await screen.findByRole('alert');
  expect(screen.queryByRole('button', { name: 'Add member' })).toBeNull();
  expect(screen.queryByText('Alice Example')).toBeNull();
});
for (const options of [{ saveStatus: 409 }, { unknown: true }]) test(`failed/unknown removal preserves list and blocks duplicate removal even after reread ${JSON.stringify(options)}`, async () => {
  const fetcher = boundary(options); render(Members, { workspaceId: 'workspace-a' });
  await screen.findByText('Alice Example');
  await fireEvent.click(screen.getByRole('button', { name: 'Remove @alice' }));
  expect((await screen.findByRole('alert')).textContent).toContain('could not be confirmed');
  expect(screen.getByText('Alice Example')).toBeTruthy();
  expect((screen.getByRole('button', { name: 'Remove @alice' }) as HTMLButtonElement).disabled).toBe(true);
  expect(fetcher.mock.calls.filter(([, init]) => init?.method === 'DELETE')).toHaveLength(1);
  await fireEvent.click(screen.getByRole('button', { name: 'Reload members' }));
  await screen.findByText(/Unconfirmed changes: 1/);
  expect((screen.getByRole('button', { name: 'Remove @alice' }) as HTMLButtonElement).disabled).toBe(true);
  expect(fetcher.mock.calls.filter(([, init]) => init?.method === 'DELETE')).toHaveLength(1);
});
test('session change clears previously loaded member data on authorization loss', async () => {
  const options = { listStatus: 0 };
  boundary(options); render(Members, { workspaceId: 'workspace-a' });
  await screen.findByText('Alice Example');
  options.listStatus = 403;
  window.dispatchEvent(new Event(SESSION_CHANGED_EVENT));
  await screen.findByRole('alert');
  expect(screen.queryByText('Alice Example')).toBeNull();
});
for (const changed of [false, true]) test(`pagination ${changed ? 'blocks stale list' : 'appends members'} without mixing observations`, async () => {
  const fetcher = vi.fn<typeof fetch>().mockImplementation(async input => {
    const next = String(input).includes('after_account_id=owner-account');
    return Response.json({ workspace_id: 'workspace-a', membership_change_key: next && changed ? 'concurrent-change' : 'same-change', members: next ? [member] : [owner], next_after_account_id: next ? null : owner.account_id });
  });
  vi.stubGlobal('fetch', fetcher);
  render(Members, { workspaceId: 'workspace-a' });
  await screen.findByText('Workspace owner');
  await fireEvent.click(screen.getByRole('button', { name: 'Load more members' }));
  if (changed) {
    await screen.findByRole('alert');
    expect(screen.queryByText('Alice Example')).toBeNull();
    expect((screen.getByRole('button', { name: 'Add member' }) as HTMLButtonElement).disabled).toBe(true);
  } else {
    await screen.findByText('Alice Example');
    expect(screen.getByText('Workspace owner')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Load more members' })).toBeNull();
  }
});
test('late response from previous Workspace cannot replace current denied state', async () => {
  let resolve!: (response: Response) => void;
  vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockImplementation(async input => String(input).includes('/workspace-a/') ? new Promise(r => { resolve = r; }) : new Response(null, { status: 403 })));
  const view = render(Members, { workspaceId: 'workspace-a' });
  await waitFor(() => expect(resolve).toBeDefined());
  await view.rerender({ workspaceId: 'workspace-b' });
  await screen.findByRole('alert');
  resolve(Response.json({ workspace_id: 'workspace-a', membership_change_key: null, members: [owner], next_after_account_id: null }));
  await new Promise(r => setTimeout(r, 0));
  expect(screen.queryByText('Workspace owner')).toBeNull();
  expect(screen.queryByRole('button', { name: 'Add member' })).toBeNull();
});

for (const adding of [true, false]) test(`ambiguous membership change confirms only the original key and target, add=${adding}`, async () => {
  let key = '';
  let reads = 0;
  let writes = 0;
  vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockImplementation(async (_input, init) => {
    if (init?.method === 'POST' || init?.method === 'DELETE') {
      writes++;
      const request = JSON.parse(String(init.body));
      if (adding && request.account_handle !== 'bob') return new Response(null, { status: 400 });
      key = request.operation_key;
      return new Response('PRIVATE', { status: 409 });
    }
    reads++;
    const bob = { ...member, account_id: 'bob-account', handle: 'bob', membership_key: key };
    const members = reads === 1 || reads === 3 ? [owner, member] : adding ? [owner, member, bob] : [owner];
    return Response.json({ workspace_id: 'workspace-a', membership_change_key: reads < 3 ? 'other' : key, members, next_after_account_id: null });
  }));
  render(Members, { workspaceId: 'workspace-a' });
  await screen.findByText('Alice Example');
  if (adding) {
    await fireEvent.click(screen.getByRole('button', { name: 'Add member' }));
    await fireEvent.input(screen.getByLabelText('Account ID (handle)'), { target: { value: ' BoB ' } });
  }
  await fireEvent.click(screen.getByRole('button', { name: adding ? 'Add member' : 'Remove @alice' }));
  await screen.findByRole('alert');
  for (let i = 0; i < 2; i++) {
    await fireEvent.click(screen.getByRole('button', { name: 'Reload members' }));
    await screen.findByText(/Unconfirmed changes: 1/);
    expect(screen.getByRole('button', { name: 'Add member' }).hasAttribute('disabled')).toBe(false);
  }
  await fireEvent.click(screen.getByRole('button', { name: 'Reload members' }));
  await screen.findByText(/One change confirmed/);
  expect(writes).toBe(1);
});

test.each([
  { status: 400, verified: true },
  { status: 404, verified: true },
  { status: 409, verified: true },
  { status: 400, verified: false },
  { status: 404, verified: false },
  { status: 409, verified: false },
])('only a verified member rejection permits correction ($status, verified=$verified)', async ({ status, verified }) => {
  let reads = 0;
  let writes = 0;
  vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockImplementation(async (_input, init) => {
    if (init?.method === 'POST') {
      writes++;
      const error = status === 400 ? 'Bad Request' : status === 404 ? 'Not Found' : 'Conflict';
      const diagnostics = status === 400 ? [{ code: 'invalid_handle', severity: 'error', message: 'PRIVATE' }] : [];
      return Response.json({ error: verified ? error : 'Unexpected', message: 'PRIVATE', diagnostics }, { status });
    }
    if (++reads === 2) return new Response(null, { status: 403 });
    return Response.json({ workspace_id: 'workspace-a', membership_change_key: 'original', members: [owner], next_after_account_id: null });
  }));
  render(Members, { workspaceId: 'workspace-a' });
  const add = () => screen.getByRole('button', { name: 'Add member' });
  await screen.findByText('Workspace owner');
  await fireEvent.click(add());
  const input = screen.getByLabelText('Account ID (handle)');
  await fireEvent.input(input, { target: { value: 'a.b' } });
  await fireEvent.click(add());
  await screen.findByText(/underscores or hyphens/);
  expect(writes).toBe(0);
  await fireEvent.input(input, { target: { value: 'bob' } });
  await fireEvent.click(add());
  await screen.findByText(!verified ? /could not be confirmed/ : status === 400 ? /handle is invalid/ : status === 404 ? /Account not found/ : /Membership conflict/);
  expect(screen.getByRole('alert').textContent).not.toContain('PRIVATE');
  expect(add().hasAttribute('disabled')).toBe(!verified || status !== 400);
  if (!verified || status !== 400) {
    await fireEvent.click(screen.getByRole('button', { name: 'Reload members' }));
    await screen.findByText(/Only the Workspace owner/);
    expect(screen.queryByRole('button', { name: 'Add member' })).toBeNull();
    window.dispatchEvent(new Event(SESSION_CHANGED_EVENT));
    await screen.findByText('Workspace owner');
    expect(add().hasAttribute('disabled')).toBe(false);
    await fireEvent.click(add());
    await fireEvent.input(screen.getByLabelText('Account ID (handle)'), { target: { value: ' BoB ' } });
    expect(add().hasAttribute('disabled')).toBe(!verified);
  }
  if (verified) {
    const editable = screen.getByLabelText('Account ID (handle)') as HTMLInputElement;
    expect(editable.disabled).toBe(false);
    await fireEvent.input(editable, { target: { value: 'carol' } });
    expect(editable.value).toBe('carol');
  }
  expect(writes).toBe(1);
});

test('lost changes stay scoped across another update, reload and an unrelated success', async () => {
  const bob = { ...member, account_id: 'bob-account', handle: 'bob', membership_key: 'bob-key' };
  let change = 'original';
  let aliceRemoval = "";
  let members = [owner, member, bob];
  const writes: string[] = [];
  let alerts: WorkspaceAlert[] = [];
  const unsubscribe = workspaceAlerts.subscribe(value => { alerts = value; });
  vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockImplementation(async (input, init) => {
    if (init?.method === 'DELETE' || init?.method === 'POST') {
      const body = JSON.parse(String(init.body));
      if (init.method === 'DELETE') {
        writes.push(String(input));
        if (!String(input).endsWith('/bob-account')) {
          aliceRemoval = body.operation_key;
          throw new TypeError('PRIVATE');
        }
        members = members.filter(m => m !== bob);
        change = body.operation_key;
        return Response.json({ workspace_id: 'workspace-a', account_id: bob.account_id,
          present: false, membership_key: null, membership_change_key: change, replayed: false });
      }
      writes.push(body.account_handle);
      return new Response('PRIVATE', { status: 409 });
    }
    return Response.json({ workspace_id: 'workspace-a', membership_change_key: change, members, next_after_account_id: null });
  }));
  render(Members, { workspaceId: 'workspace-a' });
  const button = (name: string) => screen.getByRole('button', { name });
  await screen.findByText('Workspace owner');
  await fireEvent.click(button('Remove @alice'));
  await screen.findByRole('alert');
  await fireEvent.click(button('Add member'));
  await fireEvent.input(screen.getByRole('textbox'), { target: { value: 'Carol' } });
  await fireEvent.click(button('Add member'));
  await screen.findByText(/HTTP 409/);
  change = 'other-update';
  await fireEvent.click(button('Reload members'));
  await screen.findByText(/Unconfirmed changes: 2/);
  expect(button('Remove @alice')).toHaveProperty('disabled', true);
  await fireEvent.click(button('Remove @bob'));
  await screen.findByText(/Change recorded/);
  expect(button('Remove @alice')).toHaveProperty('disabled', true);
  await fireEvent.click(button('Add member'));
  await fireEvent.input(screen.getByRole('textbox'), { target: { value: ' CAROL ' } });
  expect(button('Add member')).toHaveProperty('disabled', true);
  await fireEvent.submit(screen.getByRole('textbox').closest('form')!);
  await fireEvent.input(screen.getByRole('textbox'), { target: { value: 'dave' } });
  expect(button('Add member')).toHaveProperty('disabled', false);
  change = aliceRemoval;
  members = [owner];
  await fireEvent.click(button('Reload members'));
  await screen.findByText(/One change confirmed/);
  expect(screen.getByText(/Unconfirmed changes: 1/)).toBeTruthy();
  expect(writes).toEqual(['/api/w/workspace-a/members/member-account', 'carol', '/api/w/workspace-a/members/bob-account']);
  unsubscribe();
  expect(alerts).toHaveLength(2);
  expect(alerts[1].message).toContain('HTTP 409');
  expect(JSON.stringify(alerts)).not.toContain('PRIVATE');
});
