import { TextDecoder } from 'node:util';

// 仅适配 Codex 0.157.1 app-server 的 stdio 协议。宿主负责进程、身份和权限边界。
// 本模块不启动进程，不读取配置，不提供工具/文件隔离，也不向宿主转发原始服务端对象。
const MESSAGES = Object.freeze({
  INVALID_INPUT: '本地助手请求参数无效',
  NOT_READY: '本地助手尚未完成连接',
  ALREADY_INITIALIZED: '本地助手连接已初始化',
  CLOSED: '本地助手连接已关闭',
  DISCONNECTED: '本地助手连接已断开，请核对原会话状态',
  REQUEST_TIMEOUT: '本地助手请求超时，请核对原会话状态',
  TURN_TIMEOUT: '本地助手本轮等待超时，请核对原会话状态',
  PENDING_LIMIT: '本地助手未完成请求过多，连接已关闭',
  BUFFER_LIMIT: '本地助手返回内容超过限制，连接已关闭',
  PROTOCOL_ERROR: '本地助手协议数据无效，连接已关闭',
  REQUEST_REJECTED: '本地助手未能接受该请求',
  THREAD_LIMIT: '本地助手会话数量已达限制',
  UNKNOWN_THREAD: '请先创建或恢复该本地会话',
  BUSY: '该本地会话仍有未完成操作',
  UNKNOWN_TURN: '该本地会话没有匹配的运行轮次',
  RECONCILIATION_REQUIRED: '该本地会话需要先核对原轮状态',
  TURN_FAILED: '本地助手本轮未能完成',
  TURN_INTERRUPTED: '本地助手本轮已中断',
  INVALID_COMPLETION: '本地助手本轮终态无效，请核对原会话状态',
});

class AdapterError extends Error {
  constructor(code, outcome = 'not_sent') {
    super(MESSAGES[code]);
    this.name = 'CodexProtocolError';
    this.code = code;
    this.outcome = outcome;
  }
}

const object = (value) => value !== null && typeof value === 'object' && !Array.isArray(value);
const id = (value) => typeof value === 'string' && value.length > 0 && value.length <= 256 && !/[\u0000-\u001f]/u.test(value);
const requestId = (value) => id(value) || (Number.isSafeInteger(value) && value >= 0);
// 不持有 adapter 引用；关闭后只防止宿主流的迟到 error 成为未捕获异常。
const discardStreamError = () => undefined;
const text = (value, maxBytes) => typeof value === 'string' && value.length > 0
  && Buffer.byteLength(value, 'utf8') <= maxBytes && !value.includes('\0');

function shape(value, keys) {
  if (!object(value) || Object.keys(value).some((key) => !keys.includes(key))) throw new AdapterError('INVALID_INPUT');
}

function bounded(value, fallback, minimum, maximum) {
  if (value === undefined) return fallback;
  if (!Number.isInteger(value) || value < minimum || value > maximum) throw new AdapterError('INVALID_INPUT');
  return value;
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  // 完成事件可早于 start 应答；调用方取得 handle 前也可能断流。
  promise.catch(() => undefined);
  return { promise, resolve, reject };
}

class CodexStdioAdapter {
  #input;
  #output;
  #stderr;
  #options;
  #state = 'new';
  #closedCode = 'CLOSED';
  #pending = new Map();
  #threads = new Map();
  #opening = new Set();
  #listeners = new Set();
  #sequence = 0;
  #frame;
  #frameLength = 0;
  #chunks = [];
  #queuedBytes = 0;
  #reading = false;
  #decoder = new TextDecoder('utf-8', { fatal: true });
  #handlers;

  constructor(streams, options) {
    shape(streams, ['input', 'output', 'stderr']);
    shape(options, ['requestTimeoutMs', 'turnTimeoutMs', 'maxPending', 'maxThreads', 'maxFrameBytes', 'maxTextBytes', 'maxBufferedEvents', 'maxTurnTextBytes']);
    const readable = (stream) => stream && typeof stream.on === 'function' && typeof stream.off === 'function';
    if (!readable(streams.input) || !readable(streams.output) || typeof streams.output.write !== 'function'
      || (streams.stderr !== undefined && !readable(streams.stderr))) throw new AdapterError('INVALID_INPUT');
    this.#options = {
      requestTimeoutMs: bounded(options.requestTimeoutMs, 30_000, 1, 120_000),
      turnTimeoutMs: bounded(options.turnTimeoutMs, 600_000, 1, 3_600_000),
      maxPending: bounded(options.maxPending, 32, 1, 128),
      maxThreads: bounded(options.maxThreads, 64, 1, 256),
      maxFrameBytes: bounded(options.maxFrameBytes, 1_048_576, 256, 4_194_304),
      maxTextBytes: bounded(options.maxTextBytes, 65_536, 1, 262_144),
      maxBufferedEvents: bounded(options.maxBufferedEvents, 128, 1, 1_024),
      maxTurnTextBytes: bounded(options.maxTurnTextBytes, 1_048_576, 1, 4_194_304),
    };
    this.#input = streams.input;
    this.#output = streams.output;
    this.#stderr = streams.stderr;
    this.#frame = Buffer.alloc(this.#options.maxFrameBytes);
    this.#handlers = {
      data: (chunk) => this.#read(chunk),
      disconnected: () => this.#shutdown('DISCONNECTED'),
      // 原始 stderr 只排空，既不缓存也不转交宿主。
      stderr: () => undefined,
    };
    this.#input.on('data', this.#handlers.data);
    for (const event of ['end', 'close', 'error']) this.#input.on(event, this.#handlers.disconnected);
    for (const event of ['finish', 'close', 'error']) this.#output.on(event, this.#handlers.disconnected);
    this.#stderr?.on('data', this.#handlers.stderr);
    this.#stderr?.on('error', this.#handlers.disconnected);
    if (this.#input.destroyed || this.#input.readableEnded || this.#output.destroyed || this.#output.writableEnded) {
      this.#shutdown('DISCONNECTED');
    }
  }

  async initialize(...args) {
    if (args.length) throw new AdapterError('INVALID_INPUT');
    this.#assertOpen();
    if (this.#state !== 'new') throw new AdapterError('ALREADY_INITIALIZED');
    this.#state = 'initializing';
    try {
      const response = await this.#request('initialize', {
        clientInfo: { name: 'huimeng-protocol-runner', version: '0.1.0' },
        capabilities: { experimentalApi: false },
      });
      this.#assertContinuing();
      // userAgent、codexHome 等响应只在此核验，不能进入平台作品 DTO。
      if (!object(response) || !text(response.userAgent, 4_096) || !text(response.codexHome, 4_096)
        || !text(response.platformFamily, 64) || !text(response.platformOs, 64)) {
        this.#shutdown('PROTOCOL_ERROR');
        throw new AdapterError('PROTOCOL_ERROR', 'unknown');
      }
      this.#write({ method: 'initialized' });
      this.#assertOpen();
      this.#state = 'ready';
      return Object.freeze({ ready: true, schemaCodexVersion: '0.157.1' });
    } catch (error) {
      this.#shutdown(error instanceof AdapterError ? error.code : 'PROTOCOL_ERROR');
      throw error instanceof AdapterError ? error : new AdapterError('PROTOCOL_ERROR', 'unknown');
    }
  }

  async startThread(params = {}) {
    this.#assertReady();
    shape(params, ['cwd', 'model', 'ephemeral']);
    if ((params.cwd !== undefined && !text(params.cwd, 4_096))
      || (params.model !== undefined && !text(params.model, 128))
      || (params.ephemeral !== undefined && typeof params.ephemeral !== 'boolean')) throw new AdapterError('INVALID_INPUT');
    this.#reserveThread();
    const reservation = Symbol();
    this.#opening.add(reservation);
    try {
      const response = await this.#request('thread/start', { ...params, sandbox: 'read-only', approvalPolicy: 'on-request' });
      this.#assertContinuing();
      const threadId = response?.thread?.id;
      if (!id(threadId) || this.#threads.has(threadId)) return this.#invalidResponse();
      return this.#claimThread(response, threadId);
    } finally {
      this.#opening.delete(reservation);
    }
  }

  async resumeThread(params) {
    this.#assertReady();
    shape(params, ['threadId']);
    if (!id(params.threadId)) throw new AdapterError('INVALID_INPUT');
    const threadId = params.threadId;
    if (this.#threads.get(threadId)?.active || this.#opening.has(threadId)) throw new AdapterError('BUSY');
    if (!this.#threads.has(threadId)) this.#reserveThread();
    this.#opening.add(threadId);
    try {
      const response = await this.#request('thread/resume', { threadId, excludeTurns: true, sandbox: 'read-only', approvalPolicy: 'on-request' });
      this.#assertContinuing();
      if (response?.thread?.id !== threadId) return this.#invalidResponse();
      // 恢复只认领 thread ID；历史 turns、路径、工具和思考内容都不回放。
      return this.#claimThread(response, threadId);
    } finally {
      this.#opening.delete(threadId);
    }
  }

  async startTurn(params) {
    this.#assertReady();
    shape(params, ['threadId', 'text']);
    if (!id(params.threadId) || !text(params.text, this.#options.maxTextBytes)) throw new AdapterError('INVALID_INPUT');
    const thread = this.#threads.get(params.threadId);
    if (!thread) throw new AdapterError('UNKNOWN_THREAD');
    if (thread.active || this.#opening.has(params.threadId)) throw new AdapterError('BUSY');
    if (!thread.canStartTurn) throw new AdapterError('RECONCILIATION_REQUIRED');
    const active = {
      threadId: params.threadId,
      turnId: null,
      completion: deferred(),
      events: [],
      bufferedBytes: 0,
      textBytes: 0,
      settled: false,
      interrupting: false,
      nonRetryError: false,
      timer: null,
    };
    thread.active = active;
    try {
      const response = await this.#request('turn/start', {
        threadId: params.threadId,
        input: [{ type: 'text', text: params.text, text_elements: [] }],
        sandboxPolicy: { type: 'readOnly', networkAccess: false },
        approvalPolicy: 'on-request',
      });
      this.#assertContinuing();
      if (!id(response?.turn?.id) || !this.#turnStatus(response.turn.status)) return this.#invalidResponse();
      active.turnId = response.turn.id;
      // 应答中的 ID 才是本次请求的权威归属；之前的同 thread 旧轮事件不能认领新轮。
      const events = active.events.filter((event) => event.turnId === active.turnId);
      active.events = [];
      active.bufferedBytes = 0;
      const responseTerminal = response.turn.status === 'inProgress' ? null : this.#terminal(params.threadId, response.turn);
      const terminals = events.filter((event) => event.type === 'terminal');
      const expectedTerminal = responseTerminal ?? terminals[0];
      // 先核对所有已收到的权威终态，不能先发布成功再发现 start 应答或错误事件与之矛盾。
      if ((response.turn.error != null && response.turn.status !== 'failed')
        || responseTerminal?.status === 'invalid'
        || terminals.some((event) => event.status === 'invalid' || event.status !== expectedTerminal?.status)
        || (expectedTerminal?.status === 'completed' && events.some((event) => event.type === 'turnError' && !event.willRetry))) {
        return this.#invalidResponse();
      }
      active.timer = setTimeout(() => this.#shutdown('TURN_TIMEOUT'), this.#options.turnTimeoutMs);
      for (const event of events) this.#deliver(active, event);
      if (!active.settled && responseTerminal) {
        this.#deliver(active, responseTerminal);
      }
      this.#assertContinuing();
      return Object.freeze({ threadId: params.threadId, turnId: active.turnId, completion: active.completion.promise });
    } catch (error) {
      if (!active.settled) {
        active.settled = true;
        active.completion.reject(error);
      }
      if (thread.active === active) thread.active = null;
      clearTimeout(active.timer);
      throw error;
    }
  }

  async interruptTurn(params) {
    this.#assertReady();
    shape(params, ['threadId', 'turnId']);
    if (!id(params.threadId) || !id(params.turnId)) throw new AdapterError('INVALID_INPUT');
    const active = this.#threads.get(params.threadId)?.active;
    if (!active || active.turnId !== params.turnId || active.settled) throw new AdapterError('UNKNOWN_TURN');
    if (active.interrupting) throw new AdapterError('BUSY');
    active.interrupting = true;
    try {
      const response = await this.#request('turn/interrupt', { threadId: params.threadId, turnId: params.turnId });
      this.#assertContinuing();
      if (!object(response)) return this.#invalidResponse();
      // interrupt 应答仅表示请求已接收，完成 Promise 仍等待原轮的终态。
      return Object.freeze({ threadId: params.threadId, turnId: params.turnId, acknowledged: true });
    } finally {
      active.interrupting = false;
    }
  }

  subscribe(listener) {
    this.#assertOpen();
    if (typeof listener !== 'function' || this.#listeners.size >= 32) throw new AdapterError('INVALID_INPUT');
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  dispose() {
    this.#shutdown('CLOSED');
  }

  #assertOpen() {
    if (this.#state === 'closed') throw new AdapterError('CLOSED');
  }

  #assertReady() {
    this.#assertOpen();
    if (this.#state !== 'ready') throw new AdapterError('NOT_READY');
  }

  #assertContinuing() {
    if (this.#state === 'closed') throw new AdapterError(this.#closedCode, 'unknown');
  }

  #reserveThread() {
    if (this.#threads.size + this.#opening.size >= this.#options.maxThreads) throw new AdapterError('THREAD_LIMIT');
  }

  #claimThread(response, threadId) {
    const status = response.thread.status?.type;
    if (!['idle', 'active', 'systemError', 'notLoaded'].includes(status)) return this.#invalidResponse();
    const canStartTurn = status === 'idle';
    this.#threads.set(threadId, { active: null, canStartTurn });
    // active 等状态仅认领会话，不能假设原轮已停止；宿主需显式核验后再恢复。
    return Object.freeze({ threadId, canStartTurn, requiresReconciliation: !canStartTurn });
  }

  #invalidResponse() {
    this.#shutdown('PROTOCOL_ERROR');
    throw new AdapterError('PROTOCOL_ERROR', 'unknown');
  }

  #request(method, params) {
    this.#assertOpen();
    if (this.#pending.size >= this.#options.maxPending) {
      this.#shutdown('PENDING_LIMIT');
      return Promise.reject(new AdapterError('PENDING_LIMIT'));
    }
    const request = deferred();
    const requestId = `huimeng:${++this.#sequence}`;
    const pending = { ...request, method, sent: false, timer: null };
    this.#pending.set(requestId, pending);
    pending.timer = setTimeout(() => this.#shutdown('REQUEST_TIMEOUT'), this.#options.requestTimeoutMs);
    try {
      // 完成本地长度校验后、实际 write 前才标记可能受理。
      this.#write({ id: requestId, method, params }, () => { pending.sent = true; });
    } catch {
      this.#shutdown('DISCONNECTED');
    }
    return request.promise;
  }

  #write(message, beforeWrite) {
    this.#assertOpen();
    const line = `${JSON.stringify(message)}\n`;
    if (Buffer.byteLength(line) > this.#options.maxFrameBytes
      || (this.#output.writableLength ?? 0) + Buffer.byteLength(line) > this.#options.maxFrameBytes * this.#options.maxPending) {
      this.#shutdown('BUFFER_LIMIT');
      throw new AdapterError('BUFFER_LIMIT');
    }
    beforeWrite?.();
    this.#output.write(line, (error) => { if (error) this.#shutdown('DISCONNECTED'); });
  }

  #read(chunk) {
    if (this.#state === 'closed') return;
    if (!(chunk instanceof Uint8Array)) return this.#shutdown('PROTOCOL_ERROR');
    const bytes = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
    if (!bytes.length) return;
    if (this.#chunks.length >= this.#options.maxBufferedEvents
      || this.#queuedBytes + bytes.length > this.#options.maxFrameBytes * 2) return this.#shutdown('BUFFER_LIMIT');
    this.#chunks.push(bytes);
    this.#queuedBytes += bytes.length;
    if (this.#reading) return;
    this.#reading = true;
    try {
      while (this.#chunks.length && this.#state !== 'closed') {
        const next = this.#chunks.shift();
        this.#queuedBytes -= next.length;
        this.#consume(next);
      }
    } finally {
      this.#reading = false;
    }
  }

  #consume(bytes) {
    let offset = 0;
    while (offset < bytes.length && this.#state !== 'closed') {
      const newline = bytes.indexOf(10, offset);
      const end = newline === -1 ? bytes.length : newline;
      const length = end - offset;
      if (this.#frameLength + length > this.#options.maxFrameBytes) return this.#shutdown('BUFFER_LIMIT');
      bytes.copy(this.#frame, this.#frameLength, offset, end);
      this.#frameLength += length;
      if (newline === -1) return;
      if (this.#frameLength > 0) {
        let message;
        try {
          message = JSON.parse(this.#decoder.decode(this.#frame.subarray(0, this.#frameLength)));
        } catch {
          return this.#shutdown('PROTOCOL_ERROR');
        }
        this.#frameLength = 0;
        this.#handle(message);
      }
      this.#frameLength = 0;
      offset = end + 1;
    }
  }

  #handle(message) {
    if (!object(message) || (message.jsonrpc !== undefined && message.jsonrpc !== '2.0')) return this.#shutdown('PROTOCOL_ERROR');
    if (Object.hasOwn(message, 'method') && typeof message.method !== 'string') return this.#shutdown('PROTOCOL_ERROR');
    if (typeof message.method === 'string') {
      if (Object.hasOwn(message, 'id')) {
        if (!requestId(message.id)) return this.#shutdown('PROTOCOL_ERROR');
        this.#rejectServerRequest(message.id, message.method);
      } else {
        this.#notification(message.method, message.params);
      }
      return;
    }
    if (!requestId(message.id)) return this.#shutdown('PROTOCOL_ERROR');
    const pending = this.#pending.get(message.id);
    // 已超时或已结算的应答不能改变任何会话。断流后也不会再进入此处。
    if (!pending) return;
    const hasResult = Object.hasOwn(message, 'result');
    const hasError = Object.hasOwn(message, 'error');
    if (hasResult === hasError) return this.#shutdown('PROTOCOL_ERROR');
    // 通用服务端错误不证明状态变更没有发生；不允许原实例静默再次提交。
    if (hasError) return this.#shutdown('REQUEST_REJECTED');
    this.#pending.delete(message.id);
    clearTimeout(pending.timer);
    pending.resolve(message.result);
  }

  #rejectServerRequest(serverId, method) {
    const declined = {
      'item/commandExecution/requestApproval': { decision: 'decline' },
      'item/fileChange/requestApproval': { decision: 'decline' },
      'item/permissions/requestApproval': { permissions: {}, scope: 'turn' },
      'mcpServer/elicitation/request': { action: 'decline' },
      execCommandApproval: { decision: 'abort' },
      applyPatchApproval: { decision: 'abort' },
      'item/tool/call': { success: false, contentItems: [] },
    };
    try {
      if (Object.hasOwn(declined, method)) this.#write({ id: serverId, result: declined[method] });
      else this.#write({ id: serverId, error: { code: -32601, message: '当前连接不支持该请求' } });
    } catch {
      this.#shutdown('DISCONNECTED');
    }
  }

  #turnStatus(status) {
    return ['inProgress', 'completed', 'interrupted', 'failed'].includes(status);
  }

  #terminal(threadId, turn) {
    const valid = ['completed', 'interrupted', 'failed'].includes(turn.status)
      && !(turn.status === 'completed' && turn.error != null);
    const status = valid ? turn.status : 'invalid';
    const code = status === 'completed' ? null : status === 'failed' ? 'TURN_FAILED'
      : status === 'interrupted' ? 'TURN_INTERRUPTED' : 'INVALID_COMPLETION';
    return Object.freeze({ type: 'terminal', threadId, turnId: turn.id, status, succeeded: status === 'completed',
      ...(code ? { code, message: MESSAGES[code] } : {}) });
  }

  #notification(method, params) {
    // 仅正文 delta、轮次终态和归一化错误可向宿主流动；其他事件直接丢弃。
    if (!['item/agentMessage/delta', 'turn/completed', 'error'].includes(method)) return;
    if (!object(params) || !id(params.threadId)) return this.#shutdown('PROTOCOL_ERROR');
    const active = this.#threads.get(params.threadId)?.active;
    if (!active || active.settled) return;
    let event;
    if (method === 'item/agentMessage/delta') {
      if (!id(params.turnId) || !id(params.itemId) || typeof params.delta !== 'string') return this.#shutdown('PROTOCOL_ERROR');
      event = Object.freeze({ type: 'text', threadId: params.threadId, turnId: params.turnId, itemId: params.itemId, delta: params.delta });
    } else if (method === 'turn/completed') {
      if (!object(params.turn) || !id(params.turn.id)) return this.#shutdown('PROTOCOL_ERROR');
      event = this.#terminal(params.threadId, params.turn);
    } else {
      if (!id(params.turnId) || typeof params.willRetry !== 'boolean') return this.#shutdown('PROTOCOL_ERROR');
      event = Object.freeze({ type: 'turnError', threadId: params.threadId, turnId: params.turnId,
        willRetry: params.willRetry, code: 'TURN_FAILED', message: MESSAGES.TURN_FAILED });
    }
    if (active.turnId === null) {
      const bytes = event.type === 'text' ? Buffer.byteLength(event.delta) : 256;
      if (active.events.length >= this.#options.maxBufferedEvents
        || active.bufferedBytes + bytes > this.#options.maxTurnTextBytes) return this.#shutdown('BUFFER_LIMIT');
      active.events.push(event);
      active.bufferedBytes += bytes;
    } else if (active.turnId === event.turnId) {
      this.#deliver(active, event);
    }
  }

  #deliver(active, event) {
    if (active.settled) return;
    if (event.type === 'turnError' && !event.willRetry) active.nonRetryError = true;
    if (event.type === 'text') {
      active.textBytes += Buffer.byteLength(event.delta);
      if (active.textBytes > this.#options.maxTurnTextBytes) return this.#shutdown('BUFFER_LIMIT');
    }
    if (event.type === 'terminal') {
      if (event.status === 'invalid' || (event.status === 'completed' && active.nonRetryError)) return this.#shutdown('PROTOCOL_ERROR');
      active.settled = true;
      clearTimeout(active.timer);
      const thread = this.#threads.get(active.threadId);
      if (thread?.active === active) thread.active = null;
      active.completion.resolve(event);
    }
    this.#emit(event);
  }

  #emit(event) {
    for (const listener of [...this.#listeners]) {
      try {
        listener(event);
      } catch {
        // 宿主订阅者异常不能中断协议清理；注销异常订阅者，不输出其异常正文。
        this.#listeners.delete(listener);
      }
    }
  }

  #shutdown(code) {
    if (this.#state === 'closed') return;
    this.#state = 'closed';
    this.#closedCode = code;
    this.#input.off('data', this.#handlers.data);
    this.#stderr?.off('data', this.#handlers.stderr);
    for (const event of ['end', 'close', 'error']) this.#input.off(event, this.#handlers.disconnected);
    for (const event of ['finish', 'close', 'error']) this.#output.off(event, this.#handlers.disconnected);
    this.#stderr?.off('error', this.#handlers.disconnected);
    for (const stream of new Set([this.#input, this.#output, this.#stderr].filter(Boolean))) {
      if (typeof stream.listenerCount === 'function' && stream.listenerCount('error') === 0) stream.on('error', discardStreamError);
    }
    for (const pending of this.#pending.values()) {
      clearTimeout(pending.timer);
      pending.reject(new AdapterError(code, pending.sent ? 'unknown' : 'not_sent'));
    }
    this.#pending.clear();
    for (const thread of this.#threads.values()) {
      if (thread.active && !thread.active.settled) {
        clearTimeout(thread.active.timer);
        thread.active.settled = true;
        thread.active.events = [];
        thread.active.completion.reject(new AdapterError(code, 'unknown'));
      }
      thread.active = null;
    }
    this.#threads.clear();
    this.#opening.clear();
    this.#chunks = [];
    this.#queuedBytes = 0;
    this.#frame.fill(0);
    this.#frameLength = 0;
    this.#emit(Object.freeze({ type: 'closed', code, message: MESSAGES[code] }));
    this.#listeners.clear();
  }
}

export function createCodexStdioAdapter(streams, options = {}) {
  const adapter = new CodexStdioAdapter(streams, options);
  return Object.freeze({
    initialize: (...args) => adapter.initialize(...args),
    startThread: (params) => adapter.startThread(params),
    resumeThread: (params) => adapter.resumeThread(params),
    startTurn: (params) => adapter.startTurn(params),
    interruptTurn: (params) => adapter.interruptTurn(params),
    subscribe: (listener) => adapter.subscribe(listener),
    dispose: () => adapter.dispose(),
  });
}
