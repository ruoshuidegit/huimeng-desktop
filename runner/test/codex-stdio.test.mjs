import assert from 'node:assert/strict';
import { PassThrough, Writable } from 'node:stream';
import { setImmediate } from 'node:timers/promises';
import test from 'node:test';
import { createCodexStdioAdapter } from '../codex-stdio.mjs';

const SECRET = '凭证_PRIVATE_TOOL_THINKING_不得外传';
const INIT = { userAgent: 'codex/0.157.1', codexHome: `/private/${SECRET}`, platformFamily: 'unix', platformOs: 'macos' };
const turn = (id, status = 'inProgress', extra = {}) => ({ id, status, items: [], ...extra });
const thread = (id, turns = []) => ({ thread: { id, turns, cwd: `/private/${SECRET}`, modelProvider: SECRET,
  cliVersion: '0.157.1', createdAt: 1, updatedAt: 1, ephemeral: false, preview: SECRET, projectId: null,
  sessionId: 'session', source: 'appServer', status: { type: 'idle' } },
  approvalPolicy: 'untrusted', approvalsReviewer: 'user', cwd: `/private/${SECRET}`, model: 'model',
  modelProvider: SECRET, sandbox: { type: 'readOnly' }, instructionSources: [SECRET] });

function fixture(t, options = {}, onRequest) {
  const input = new PassThrough();
  const stderr = new PassThrough();
  const messages = [];
  const events = [];
  const output = new Writable({
    write(chunk, _encoding, callback) {
      const message = JSON.parse(chunk.toString('utf8'));
      messages.push(message);
      onRequest?.(message, input);
      callback();
    },
  });
  const adapter = createCodexStdioAdapter({ input, output, stderr }, options);
  adapter.subscribe((event) => events.push(event));
  t.after(() => {
    adapter.dispose();
    input.destroy();
    output.destroy();
    stderr.destroy();
  });
  const send = (message) => input.write(Buffer.from(`${JSON.stringify(message)}\n`));
  const request = (method) => messages.filter((message) => message.method === method).at(-1);
  const reply = (method, result) => send({ id: request(method).id, result });
  return { adapter, input, output, stderr, messages, events, send, request, reply };
}

async function ready(t, options) {
  const f = fixture(t, options);
  const initializing = f.adapter.initialize();
  f.reply('initialize', INIT);
  await initializing;
  return f;
}

async function opened(t, options, threadId = 'thread-a') {
  const f = await ready(t, options);
  const starting = f.adapter.startThread({ cwd: '/host/project', model: 'chosen-model', ephemeral: true });
  assert.deepEqual(f.request('thread/start').params, { cwd: '/host/project', model: 'chosen-model', ephemeral: true, sandbox: 'read-only', approvalPolicy: 'on-request' });
  f.reply('thread/start', thread(threadId));
  assert.deepEqual(await starting, { threadId, canStartTurn: true, requiresReconciliation: false });
  return f;
}

async function started(f, threadId = 'thread-a', turnId = 'turn-a') {
  const starting = f.adapter.startTurn({ threadId, text: '公开作品正文' });
  f.reply('turn/start', { turn: turn(turnId) });
  return starting;
}

function delta(f, turnId, value = '正文', threadId = 'thread-a') {
  f.send({ method: 'item/agentMessage/delta', params: { threadId, turnId, itemId: 'message-a', delta: value } });
}

function complete(f, turnId, status = 'completed', extra = {}, threadId = 'thread-a') {
  f.send({ method: 'turn/completed', params: { threadId, turn: turn(turnId, status, extra) } });
}

function rejectsCode(promise, code, outcome) {
  return assert.rejects(promise, (error) => {
    assert.equal(error.name, 'CodexProtocolError');
    assert.equal(error.code, code);
    if (outcome) assert.equal(error.outcome, outcome);
    assert.match(error.message, /本地助手|本地会话/);
    assert.equal(JSON.stringify(error).includes(SECRET), false);
    assert.equal(String(error).includes(SECRET), false);
    assert.equal(Object.hasOwn(error, 'cause'), false);
    return true;
  });
}

test('仅白名单 API，initialize/initialized 握手一次，未就绪不能发送业务请求', async (t) => {
  const f = fixture(t);
  assert.deepEqual(Object.keys(f.adapter).sort(), ['dispose', 'initialize', 'interruptTurn', 'resumeThread', 'startThread', 'startTurn', 'subscribe'].sort());
  assert.equal(Object.isFrozen(f.adapter), true);
  await rejectsCode(f.adapter.startThread(), 'NOT_READY');
  await rejectsCode(f.adapter.initialize({ config: SECRET }), 'INVALID_INPUT');
  const promise = f.adapter.initialize();
  assert.deepEqual(f.request('initialize').params, { clientInfo: { name: 'huimeng-protocol-runner', version: '0.1.0' }, capabilities: { experimentalApi: false } });
  await rejectsCode(f.adapter.initialize(), 'ALREADY_INITIALIZED');
  await rejectsCode(f.adapter.startThread(), 'NOT_READY');
  f.reply('initialize', INIT);
  assert.deepEqual(await promise, { ready: true, schemaCodexVersion: '0.157.1' });
  assert.deepEqual(f.messages.at(-1), { method: 'initialized' });
  assert.equal(JSON.stringify(f.events).includes(SECRET), false);
  await rejectsCode(f.adapter.initialize(), 'ALREADY_INITIALIZED');
});

test('write 内同步应答也命中先登记的 pending', async (t) => {
  const f = fixture(t, {}, (message, input) => {
    if (message.method === 'initialize') input.write(Buffer.from(`${JSON.stringify({ id: message.id, result: INIT })}\n`));
    if (message.method === 'thread/start') input.write(Buffer.from(`${JSON.stringify({ id: message.id, result: thread('sync-thread') })}\n`));
  });
  await f.adapter.initialize();
  assert.deepEqual(await f.adapter.startThread(), { threadId: 'sync-thread', canStartTurn: true, requiresReconciliation: false });
});

test('resume 精确请求原 thread，不回放历史/私有正文，不静默新建', async (t) => {
  const f = await ready(t);
  const resuming = f.adapter.resumeThread({ threadId: 'original-thread' });
  assert.deepEqual(f.request('thread/resume').params, { threadId: 'original-thread', excludeTurns: true, sandbox: 'read-only', approvalPolicy: 'on-request' });
  f.reply('thread/resume', thread('original-thread', [turn('old-turn', 'completed', { items: [{ type: 'agentMessage', text: SECRET }] })]));
  assert.deepEqual(await resuming, { threadId: 'original-thread', canStartTurn: true, requiresReconciliation: false });
  assert.deepEqual(f.events, []);
  assert.equal(f.messages.some((message) => message.method === 'thread/start'), false);
  const handle = await started(f, 'original-thread', 'new-turn');
  complete(f, 'new-turn', 'completed', {}, 'original-thread');
  assert.equal((await handle.completion).succeeded, true);
});

test('resume 返回另一个 thread ID 为协议错误，不改变归属', async (t) => {
  const f = await ready(t);
  const resuming = f.adapter.resumeThread({ threadId: 'wanted-thread' });
  f.reply('thread/resume', thread('unexpected-thread'));
  await rejectsCode(resuming, 'PROTOCOL_ERROR', 'unknown');
  await rejectsCode(f.adapter.startThread(), 'CLOSED');
});

test('新轮输入仅文本，返回仅 ID/完成句柄，delta 和终态双归属过滤', async (t) => {
  const f = await opened(t);
  const handle = await started(f);
  assert.deepEqual(f.request('turn/start').params, { threadId: 'thread-a', input: [{ type: 'text', text: '公开作品正文', text_elements: [] }],
    sandboxPolicy: { type: 'readOnly', networkAccess: false }, approvalPolicy: 'on-request' });
  assert.deepEqual(Object.keys(handle).sort(), ['completion', 'threadId', 'turnId']);
  delta(f, 'turn-a', SECRET, 'other-thread');
  delta(f, 'old-turn', SECRET);
  complete(f, 'turn-a', 'completed', {}, 'other-thread');
  complete(f, 'old-turn');
  delta(f, 'turn-a', '本轮正文');
  complete(f, 'turn-a', 'completed', { items: [{ type: 'reasoning', summary: SECRET }], private: SECRET });
  assert.deepEqual(await handle.completion, { type: 'terminal', threadId: 'thread-a', turnId: 'turn-a', status: 'completed', succeeded: true });
  assert.deepEqual(f.events.map((event) => event.type), ['text', 'terminal']);
  assert.equal(f.events[0].delta, '本轮正文');
  assert.equal(JSON.stringify(f.events).includes(SECRET), false);
  delta(f, 'turn-a', SECRET);
  complete(f, 'turn-a');
  assert.equal(f.events.length, 2);
});

test('旧轮终态先到，新轮正文与完成均早于 start response，按权威 ID 只结算新轮', async (t) => {
  const f = await opened(t);
  const starting = f.adapter.startTurn({ threadId: 'thread-a', text: '新轮' });
  complete(f, 'old-turn', 'failed', { error: { message: SECRET } });
  delta(f, 'old-turn', SECRET);
  delta(f, 'new-turn', '新正文');
  complete(f, 'new-turn');
  assert.deepEqual(f.events, []);
  f.reply('turn/start', { turn: turn('new-turn') });
  const handle = await starting;
  assert.equal((await handle.completion).status, 'completed');
  assert.deepEqual(f.events.map((event) => [event.turnId, event.type]), [['new-turn', 'text'], ['new-turn', 'terminal']]);
  assert.equal(JSON.stringify(f.events).includes(SECRET), false);
});

test('多 thread 同时运行不会交叉，上一轮迟到事件不能写进下一轮', async (t) => {
  const f = await opened(t);
  const opening = f.adapter.startThread();
  f.reply('thread/start', thread('thread-b'));
  await opening;
  const a = await started(f, 'thread-a', 'a1');
  const b = await started(f, 'thread-b', 'b1');
  delta(f, 'b1', '乙', 'thread-b');
  complete(f, 'a1');
  await a.completion;
  const a2 = await started(f, 'thread-a', 'a2');
  delta(f, 'a1', SECRET);
  complete(f, 'a1');
  delta(f, 'a2', '甲');
  complete(f, 'b1', 'completed', {}, 'thread-b');
  complete(f, 'a2');
  await Promise.all([b.completion, a2.completion]);
  assert.deepEqual(f.events.filter((event) => event.type === 'text').map((event) => [event.threadId, event.turnId, event.delta]),
    [['thread-b', 'b1', '乙'], ['thread-a', 'a2', '甲']]);
});

for (const status of ['failed', 'interrupted']) {
  test(`终态 ${status} 不视为成功，也不透传原始错误`, async (t) => {
    const f = await opened(t);
    const handle = await started(f);
    complete(f, 'turn-a', status, { error: { message: SECRET, additionalDetails: SECRET } });
    const result = await handle.completion;
    assert.equal(result.succeeded, false);
    assert.equal(result.status, status);
    assert.equal(JSON.stringify(result).includes(SECRET), false);
    assert.match(result.message, /本地助手/);
  });
}

for (const status of ['completed', 'unknown', 'inProgress']) {
  test(`无效终态 ${status} 拒绝为未知并关闭原实例，不能开始新轮`, async (t) => {
    const f = await opened(t);
    const handle = await started(f);
    complete(f, 'turn-a', status, status === 'completed' ? { error: { message: SECRET } } : {});
    await rejectsCode(handle.completion, 'PROTOCOL_ERROR', 'unknown');
    await rejectsCode(f.adapter.startTurn({ threadId: 'thread-a', text: '不能续发' }), 'CLOSED');
    assert.equal(f.events.some((event) => event.succeeded), false);
    assert.equal(f.messages.filter((message) => message.method === 'turn/start').length, 1);
  });
}

for (const responseTurn of [turn('early', 'failed', { error: { message: SECRET } }), turn('early', 'completed', { error: { message: SECRET } })]) {
  test(`早到 completed 与 start response ${responseTurn.status}+error 矛盾时不能先发布成功`, async (t) => {
    const f = await opened(t);
    const starting = f.adapter.startTurn({ threadId: 'thread-a', text: '正文' });
    complete(f, 'early');
    f.reply('turn/start', { turn: responseTurn });
    await rejectsCode(starting, 'PROTOCOL_ERROR', 'unknown');
    assert.equal(f.events.some((event) => event.succeeded), false);
  });
}

test('start response 已带终态可安全收口，后续 notification 不重复发出', async (t) => {
  const f = await opened(t);
  const starting = f.adapter.startTurn({ threadId: 'thread-a', text: '正文' });
  f.reply('turn/start', { turn: turn('already-complete', 'completed', { items: [{ type: 'commandExecution', output: SECRET }] }) });
  const handle = await starting;
  assert.equal((await handle.completion).succeeded, true);
  complete(f, 'already-complete');
  assert.equal(f.events.length, 1);
  assert.equal(JSON.stringify(f.events).includes(SECRET), false);
});

test('willRetry=true 错误归一化且不提前结束轮次，后续 completed 可以成功', async (t) => {
  const f = await opened(t);
  const handle = await started(f);
  let settled = false;
  handle.completion.then(() => { settled = true; });
  f.send({ method: 'error', params: { threadId: 'thread-a', turnId: 'turn-a', willRetry: true, error: { message: SECRET } } });
  await setImmediate();
  assert.equal(settled, false);
  assert.deepEqual(f.events.map((event) => event.willRetry), [true]);
  assert.equal(JSON.stringify(f.events).includes(SECRET), false);
  complete(f, 'turn-a');
  await handle.completion;
});

for (const early of [true, false]) {
  test(`willRetry=false 后 completed 为矛盾终态（应答前错误=${early}）`, async (t) => {
    const f = await opened(t);
    const starting = f.adapter.startTurn({ threadId: 'thread-a', text: '正文' });
    if (!early) f.reply('turn/start', { turn: turn('error-turn') });
    const handle = early ? null : await starting;
    f.send({ method: 'error', params: { threadId: 'thread-a', turnId: 'error-turn', willRetry: false, error: { message: SECRET } } });
    complete(f, 'error-turn');
    if (early) {
      f.reply('turn/start', { turn: turn('error-turn') });
      await rejectsCode(starting, 'PROTOCOL_ERROR', 'unknown');
    } else await rejectsCode(handle.completion, 'PROTOCOL_ERROR', 'unknown');
    assert.equal(f.events.some((event) => event.succeeded), false);
  });
}

test('interrupt ACK 不作为终态，精确原轮中断，未完成期间不能再起一轮', async (t) => {
  const f = await opened(t);
  const handle = await started(f);
  await rejectsCode(f.adapter.interruptTurn({ threadId: 'thread-a', turnId: 'old-turn' }), 'UNKNOWN_TURN');
  const interrupting = f.adapter.interruptTurn({ threadId: 'thread-a', turnId: 'turn-a' });
  assert.deepEqual(f.request('turn/interrupt').params, { threadId: 'thread-a', turnId: 'turn-a' });
  await rejectsCode(f.adapter.interruptTurn({ threadId: 'thread-a', turnId: 'turn-a' }), 'BUSY');
  f.reply('turn/interrupt', {});
  assert.deepEqual(await interrupting, { threadId: 'thread-a', turnId: 'turn-a', acknowledged: true });
  await rejectsCode(f.adapter.startTurn({ threadId: 'thread-a', text: '不能重复' }), 'BUSY');
  await rejectsCode(f.adapter.resumeThread({ threadId: 'thread-a' }), 'BUSY');
  assert.deepEqual(f.events, []);
  complete(f, 'turn-a', 'interrupted');
  assert.equal((await handle.completion).status, 'interrupted');
  const next = await started(f, 'thread-a', 'turn-next');
  complete(f, 'turn-a', 'interrupted');
  complete(f, 'turn-next');
  assert.equal((await next.completion).status, 'completed');
});

test('UTF-8 汉字/emoji 任意 byte chunk 分片，多帧和 CRLF 正确解码', async (t) => {
  const f = await opened(t);
  const handle = await started(f);
  const frames = Buffer.from(`${JSON.stringify({ method: 'item/agentMessage/delta', params: { threadId: 'thread-a', turnId: 'turn-a', itemId: 'item', delta: '汉字🙂𠮷' } })}\r\n\n${JSON.stringify({ method: 'turn/completed', params: { threadId: 'thread-a', turn: turn('turn-a', 'completed') } })}\n`);
  for (const byte of frames) f.input.write(Buffer.from([byte]));
  assert.equal((await handle.completion).succeeded, true);
  assert.equal(f.events[0].delta, '汉字🙂𠮷');
});

test('原始 stderr/thinking/tool 正文都不进入事件或返回结果', async (t) => {
  const f = await opened(t);
  const handle = await started(f);
  f.stderr.write(Buffer.from(SECRET));
  for (const method of ['item/reasoning/textDelta', 'item/reasoning/summaryTextDelta', 'item/commandExecution/outputDelta', 'item/fileChange/outputDelta', 'item/mcpToolCall/progress', 'mcpServer/event/stream/notification', 'item/completed']) {
    f.send({ method, params: { threadId: 'thread-a', turnId: 'turn-a', delta: SECRET, item: { type: 'reasoning', text: SECRET } } });
  }
  assert.deepEqual(f.events, []);
  complete(f, 'turn-a');
  assert.equal((await handle.completion).succeeded, true);
});

test('审批逐方法拒绝，不调用受信 UI，不外传请求参数，未知请求固定拒绝', async (t) => {
  const f = await ready(t);
  const cases = [
    ['item/commandExecution/requestApproval', { decision: 'decline' }],
    ['item/fileChange/requestApproval', { decision: 'decline' }],
    ['item/permissions/requestApproval', { permissions: {}, scope: 'turn' }],
    ['mcpServer/elicitation/request', { action: 'decline' }],
    ['execCommandApproval', { decision: 'abort' }],
    ['applyPatchApproval', { decision: 'abort' }],
    ['item/tool/call', { success: false, contentItems: [] }],
  ];
  for (let index = 0; index < cases.length; index += 1) {
    const [method, result] = cases[index];
    f.send({ id: `server-${index}`, method, params: { token: SECRET, command: SECRET, arguments: SECRET } });
    assert.deepEqual(f.messages.at(-1), { id: `server-${index}`, result });
  }
  for (const method of ['account/chatgptAuthTokens/refresh', 'attestation/generate', 'item/tool/requestUserInput', SECRET, '__proto__']) {
    f.send({ id: 42, method, params: { credential: SECRET } });
    assert.deepEqual(f.messages.at(-1), { id: 42, error: { code: -32601, message: '当前连接不支持该请求' } });
  }
  assert.equal(JSON.stringify(f.messages).includes(SECRET), false);
  assert.deepEqual(f.events, []);
});

test('JSON-RPC error 固定中文且结果未知，不透传 error/data/cause，不允许静默新轮', async (t) => {
  const f = await opened(t);
  const starting = f.adapter.startTurn({ threadId: 'thread-a', text: '正文' });
  f.send({ id: f.request('turn/start').id, error: { code: 999, message: SECRET, data: { token: SECRET } } });
  await rejectsCode(starting, 'REQUEST_REJECTED', 'unknown');
  assert.deepEqual(f.events.map((event) => event.type), ['closed']);
  await rejectsCode(f.adapter.startTurn({ threadId: 'thread-a', text: '不能重试' }), 'CLOSED');
  assert.equal(f.messages.filter((message) => message.method === 'turn/start').length, 1);
});

test('start 超时结果未知，原实例永久关闭，迟到应答/终态不得复活或自动重发', async (t) => {
  const f = await opened(t, { requestTimeoutMs: 30 });
  const starting = f.adapter.startTurn({ threadId: 'thread-a', text: '只发一次' });
  const original = f.request('turn/start');
  await rejectsCode(starting, 'REQUEST_TIMEOUT', 'unknown');
  f.send({ id: original.id, result: { turn: turn('late-turn') } });
  complete(f, 'late-turn');
  await rejectsCode(f.adapter.startTurn({ threadId: 'thread-a', text: '重试' }), 'CLOSED');
  assert.equal(f.messages.filter((message) => message.method === 'turn/start').length, 1);
  assert.deepEqual(f.events.map((event) => event.type), ['closed']);
  assert.equal(f.input.listenerCount('data'), 0);
});

test('普通请求超时拒绝所有 pending，不留下其它未完成请求', async (t) => {
  const f = await ready(t, { requestTimeoutMs: 30 });
  const a = f.adapter.startThread();
  const b = f.adapter.resumeThread({ threadId: 'other' });
  await Promise.all([rejectsCode(a, 'REQUEST_TIMEOUT', 'unknown'), rejectsCode(b, 'REQUEST_TIMEOUT', 'unknown')]);
  assert.equal(f.events.length, 1);
});

test('pending 达上限，拒绝新请求并结算全部 pending，不写超额请求', async (t) => {
  const f = await ready(t, { maxPending: 1 });
  const pending = f.adapter.startThread();
  const exceeded = f.adapter.startThread();
  await Promise.all([rejectsCode(pending, 'PENDING_LIMIT', 'unknown'), rejectsCode(exceeded, 'PENDING_LIMIT', 'not_sent')]);
  assert.equal(f.messages.filter((message) => message.method === 'thread/start').length, 1);
});

for (const direction of ['input-end', 'input-close', 'input-error', 'output-close', 'output-error', 'stderr-error']) {
  test(`${direction} 拒绝活动 completion 和其它 pending，错误不外传`, async (t) => {
    const f = await opened(t);
    const handle = await started(f);
    const pending = f.adapter.startThread();
    const checked = Promise.all([rejectsCode(handle.completion, 'DISCONNECTED', 'unknown'), rejectsCode(pending, 'DISCONNECTED', 'unknown')]);
    if (direction === 'input-end') f.input.end();
    if (direction === 'input-close') f.input.emit('close');
    if (direction === 'input-error') f.input.emit('error', new Error(SECRET));
    if (direction === 'output-close') f.output.emit('close');
    if (direction === 'output-error') f.output.emit('error', new Error(SECRET));
    if (direction === 'stderr-error') f.stderr.emit('error', new Error(SECRET));
    await checked;
    assert.equal(JSON.stringify(f.events).includes(SECRET), false);
    assert.equal(f.input.listenerCount('data'), 0);
    assert.equal(f.input.listenerCount('close'), 0);
    assert.equal(f.output.listenerCount('close'), 0);
  });
}

test('本轮终态等待超时仍为未知，禁止自动中断/重发', async (t) => {
  const f = await opened(t, { turnTimeoutMs: 30 });
  const handle = await started(f);
  await rejectsCode(handle.completion, 'TURN_TIMEOUT', 'unknown');
  assert.equal(f.messages.filter((message) => message.method === 'turn/interrupt').length, 0);
  assert.equal(f.messages.filter((message) => message.method === 'turn/start').length, 1);
});

test('输入边界、未知字段及未知 thread 在写入前拒绝', async (t) => {
  const f = await opened(t, { maxTextBytes: 6 });
  const count = f.messages.length;
  for (const params of [null, { threadId: '', text: 'a' }, { threadId: 'thread-a', text: '' },
    { threadId: 'thread-a', text: '中中中' }, { threadId: 'thread-a', text: 'a\0b' },
    { threadId: 'thread-a', text: 'a', config: { secret: SECRET } }, { threadId: 'x'.repeat(257), text: 'a' }]) {
    await rejectsCode(f.adapter.startTurn(params), 'INVALID_INPUT');
  }
  await rejectsCode(f.adapter.startTurn({ threadId: 'not-owned', text: 'a' }), 'UNKNOWN_THREAD');
  await rejectsCode(f.adapter.startThread({ developerInstructions: SECRET }), 'INVALID_INPUT');
  await rejectsCode(f.adapter.startThread({ sandbox: 'danger-full-access' }), 'INVALID_INPUT');
  await rejectsCode(f.adapter.startThread({ approvalPolicy: 'never' }), 'INVALID_INPUT');
  await rejectsCode(f.adapter.resumeThread({ threadId: 'thread-a', sandbox: 'danger-full-access' }), 'INVALID_INPUT');
  await rejectsCode(f.adapter.resumeThread({ threadId: 'thread-a', approvalPolicy: 'never' }), 'INVALID_INPUT');
  await rejectsCode(f.adapter.startTurn({ threadId: 'thread-a', text: 'a', sandboxPolicy: { type: 'dangerFullAccess' } }), 'INVALID_INPUT');
  await rejectsCode(f.adapter.startTurn({ threadId: 'thread-a', text: 'a', approvalPolicy: 'never' }), 'INVALID_INPUT');
  await rejectsCode(f.adapter.resumeThread({ threadId: 'thread-a', history: [] }), 'INVALID_INPUT');
  await rejectsCode(f.adapter.startThread({ cwd: 'x'.repeat(4097) }), 'INVALID_INPUT');
  assert.equal(f.messages.length, count);
  const starting = f.adapter.startTurn({ threadId: 'thread-a', text: '中中' });
  f.reply('turn/start', { turn: turn('boundary') });
  const handle = await starting;
  complete(f, 'boundary');
  await handle.completion;
});

test('会话上限包含尚未返回的 start/resume，不无限增长', async (t) => {
  const f = await ready(t, { maxThreads: 1 });
  const opening = f.adapter.startThread();
  await rejectsCode(f.adapter.resumeThread({ threadId: 'another' }), 'THREAD_LIMIT');
  f.reply('thread/start', thread('only'));
  await opening;
  await rejectsCode(f.adapter.startThread(), 'THREAD_LIMIT');
  const resuming = f.adapter.resumeThread({ threadId: 'only' });
  f.reply('thread/resume', thread('only'));
  await resuming;
});

for (const payload of [Buffer.from(`{"token":"${SECRET}"}\n`), Buffer.from('{invalid}\n'), Buffer.from('[1,2]\n'), Buffer.from([0xc3, 0x28, 0x0a])]) {
  test(`非法 JSON/结构/UTF8 帧关闭连接且拒绝所有 pending（${payload.length} bytes）`, async (t) => {
    const f = await ready(t);
    const pending = f.adapter.startThread();
    f.input.write(payload);
    await rejectsCode(pending, 'PROTOCOL_ERROR', 'unknown');
    assert.equal(JSON.stringify(f.events).includes(SECRET), false);
  });
}

test('不完整/超长无换行帧有界关闭，写入长度也受控', async (t) => {
  const f = await ready(t, { maxFrameBytes: 512 });
  const pending = f.adapter.startThread();
  f.input.write(Buffer.alloc(256, 0x20));
  f.input.write(Buffer.alloc(257, 0x20));
  await rejectsCode(pending, 'BUFFER_LIMIT', 'unknown');
  const g = await opened(t, { maxFrameBytes: 1_024 });
  await rejectsCode(g.adapter.startTurn({ threadId: 'thread-a', text: 'x'.repeat(1_000) }), 'BUFFER_LIMIT', 'not_sent');
  assert.equal(g.messages.filter((message) => message.method === 'turn/start').length, 0);
});

test('早到事件数量/正文累计均有界，不可通过未知 turn 持续缓存', async (t) => {
  const f = await opened(t, { maxBufferedEvents: 2 });
  const starting = f.adapter.startTurn({ threadId: 'thread-a', text: '正文' });
  delta(f, 'old-1');
  delta(f, 'old-2');
  delta(f, 'old-3');
  await rejectsCode(starting, 'BUFFER_LIMIT', 'unknown');
  const g = await opened(t, { maxTurnTextBytes: 4 });
  const handle = await started(g);
  delta(g, 'turn-a', '1234');
  delta(g, 'turn-a', '5');
  await rejectsCode(handle.completion, 'BUFFER_LIMIT', 'unknown');
  assert.equal(g.events.filter((event) => event.type === 'text').length, 1);
});

test('dispose 幂等并拒绝所有未完成操作，不关闭宿主流，不接收迟到事件', async (t) => {
  const f = await opened(t);
  const handle = await started(f);
  const pending = f.adapter.startThread();
  const checked = Promise.all([rejectsCode(handle.completion, 'CLOSED', 'unknown'), rejectsCode(pending, 'CLOSED', 'unknown')]);
  f.adapter.dispose();
  f.adapter.dispose();
  await checked;
  assert.equal(f.input.destroyed, false);
  assert.equal(f.output.destroyed, false);
  delta(f, 'turn-a', SECRET);
  f.input.emit('error', new Error(SECRET));
  assert.deepEqual(f.events.map((event) => event.type), ['closed']);
  await rejectsCode(f.adapter.startThread(), 'CLOSED');
});

test('重复/迟到应答不结算其它请求，异常订阅者被注销且不破坏协议', async (t) => {
  const f = await opened(t);
  f.adapter.subscribe(() => { throw new Error(SECRET); });
  const opening = f.adapter.startThread();
  const original = f.request('thread/start');
  f.send({ id: 'not-pending', result: { thread: { id: 'wrong' } } });
  f.send({ id: original.id, result: thread('thread-b') });
  assert.deepEqual(await opening, { threadId: 'thread-b', canStartTurn: true, requiresReconciliation: false });
  f.send({ id: original.id, result: thread('wrong') });
  const handle = await started(f);
  delta(f, 'turn-a', '正文');
  complete(f, 'turn-a');
  assert.equal((await handle.completion).succeeded, true);
  assert.equal(f.events.length, 2);
});

test('构造参数受控，已经断开的注入流不能初始化', async (t) => {
  assert.throws(() => createCodexStdioAdapter({}, {}), { code: 'INVALID_INPUT' });
  assert.throws(() => createCodexStdioAdapter({ input: new PassThrough(), output: new PassThrough() }, { requestTimeoutMs: Infinity }), { code: 'INVALID_INPUT' });
  const input = new PassThrough();
  const output = new PassThrough();
  input.destroy();
  const adapter = createCodexStdioAdapter({ input, output });
  t.after(() => { adapter.dispose(); output.destroy(); });
  await rejectsCode(adapter.initialize(), 'CLOSED');
});

test('拒绝 server request 的 write 内同步嵌套半帧 data，不会污染当前解析帧', async (t) => {
  let nested = false;
  const f = fixture(t, {}, (message, input) => {
    if (message.id === 'approval') {
      nested = true;
      const bytes = Buffer.from(`${JSON.stringify({ method: 'item/agentMessage/delta', params: {
        threadId: 'thread-a', turnId: 'turn-a', itemId: 'nested', delta: '嵌套🙂',
      } })}\n`);
      input.emit('data', bytes.subarray(0, bytes.length - 5));
      input.emit('data', bytes.subarray(bytes.length - 5));
    }
  });
  const init = f.adapter.initialize();
  f.reply('initialize', INIT);
  await init;
  const opening = f.adapter.startThread();
  f.reply('thread/start', thread('thread-a'));
  await opening;
  const handle = await started(f);
  f.send({ id: 'approval', method: 'item/fileChange/requestApproval', params: { patch: SECRET } });
  assert.equal(nested, true);
  complete(f, 'turn-a');
  assert.equal((await handle.completion).succeeded, true);
  assert.deepEqual(f.events.map((event) => event.type), ['text', 'terminal']);
  assert.equal(f.events[0].delta, '嵌套🙂');
});

test('正文订阅者同步 interrupt 的应答/终态也可重入，不把 ACK 当终态', async (t) => {
  const f = fixture(t, {}, (message, input) => {
    if (message.method === 'turn/interrupt') {
      const reply = { id: message.id, result: {} };
      const completed = { method: 'turn/completed', params: { threadId: 'thread-a', turn: turn('turn-a', 'interrupted') } };
      input.emit('data', Buffer.from(`${JSON.stringify(reply)}\n${JSON.stringify(completed)}\n`));
    }
  });
  const init = f.adapter.initialize(); f.reply('initialize', INIT); await init;
  const opening = f.adapter.startThread(); f.reply('thread/start', thread('thread-a')); await opening;
  const handle = await started(f);
  let interrupting;
  f.adapter.subscribe((event) => {
    if (event.type === 'text') interrupting = f.adapter.interruptTurn({ threadId: event.threadId, turnId: event.turnId });
  });
  delta(f, 'turn-a');
  assert.equal((await interrupting).acknowledged, true);
  assert.equal((await handle.completion).status, 'interrupted');
  assert.deepEqual(f.events.map((event) => event.type), ['text', 'terminal']);
});

for (const type of ['active', 'systemError', 'notLoaded']) {
  test(`resume ${type} 只认领原会话，显式恢复为 idle 前不得发送新轮`, async (t) => {
    const f = await ready(t);
    const resuming = f.adapter.resumeThread({ threadId: 'original' });
    const result = thread('original');
    result.thread.status = { type, ...(type === 'active' ? { activeFlags: ['waitingOnApproval'] } : {}) };
    f.reply('thread/resume', result);
    assert.deepEqual(await resuming, { threadId: 'original', canStartTurn: false, requiresReconciliation: true });
    await rejectsCode(f.adapter.startTurn({ threadId: 'original', text: '不得重入旧轮' }), 'RECONCILIATION_REQUIRED');
    assert.equal(f.messages.some((message) => message.method === 'turn/start'), false);
    const retryResume = f.adapter.resumeThread({ threadId: 'original' });
    f.reply('thread/resume', thread('original'));
    assert.equal((await retryResume).canStartTurn, true);
    const handle = await started(f, 'original', 'explicit-new-turn');
    complete(f, 'explicit-new-turn', 'completed', {}, 'original');
    assert.equal((await handle.completion).succeeded, true);
  });
}
