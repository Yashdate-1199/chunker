import test from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const app = require('./app.js');

test('parsePositiveSafeIntegerMib rejects invalid strings without rounding and accepts 500', () => {
  for (const bad of [
    '',
    '0',
    '-1',
    '1.5',
    'abc',
    '1.00000000000000001',
    '9007199254740993',
  ]) {
    const res = app.parsePositiveSafeIntegerMib(bad);
    assert.equal(res.ok, false, `expected rejection for ${JSON.stringify(bad)}`);
  }

  const ok = app.parsePositiveSafeIntegerMib('500');
  assert.deepEqual(ok, { ok: true, value: 500 });
});

test('merge consent omits only empty output and preserves spaces in the first request', async () => {
  for (const [input, expected] of [['', null], ['   ', '   '], ['my  report.bin', 'my  report.bin']]) {
    const calls = [];
    const locks = [];
    const outcome = await app.executeMergeWithConsent({
      bundlePath: 'data.bin.chunks',
      outputPath: input,
      createProgressChannel: () => '__CHANNEL__:1',
      onLockChange: locked => locks.push(locked),
      invoke: async (command, args) => {
        calls.push({ command, ...args, locks: [...locks] });
        return { destination_path: 'result.bin' };
      },
      ask: async () => assert.fail('no collision'),
    });

    assert.deepEqual(calls, [{
      command: 'run_merge', bundlePath: 'data.bin.chunks', outputPath: expected,
      force: false, onProgress: '__CHANNEL__:1', locks: [true],
    }]);
    assert.equal(outcome.status, 'ok');
    assert.deepEqual(locks, [true, false]);
  }
});

test('merge consent returns an ineligible collision or folder error without asking or retrying', async () => {
  for (const [outputPath, code, message] of [
    ['//?/GLOBALROOT/Device/file', 'DestinationAlreadyExists', 'File already exists: //?/GLOBALROOT/Device/file'],
    ['missing/', 'Io', 'File system error: Output directory does not exist: missing/'],
  ]) {
    const error = Object.freeze({ code, message, path: null });
    const calls = [];
    const locks = [];
    let questions = 0;
    const outcome = await app.executeMergeWithConsent({
      bundlePath: 'data.bin.chunks',
      outputPath,
      createProgressChannel: () => `__CHANNEL__:${calls.length + 1}`,
      onLockChange: locked => locks.push(locked),
      invoke: async (command, args) => {
        calls.push({ command, ...args });
        throw error;
      },
      ask: async () => { questions += 1; return true; },
    });

    assert.deepEqual(calls, [{
      command: 'run_merge', bundlePath: 'data.bin.chunks', outputPath,
      force: false, onProgress: '__CHANNEL__:1',
    }]);
    assert.equal(questions, 0);
    assert.equal(outcome.status, 'error');
    assert.equal(outcome.error, error);
    assert.deepEqual(locks, [true, false]);
  }
});

test('merge share root refusal never prompts or retries', async () => {
  const bundlePath = String.raw`\\?\UnC\example\share`;
  // Rust sends null. A filename here independently exercises the error-code guard.
  for (const path of [null, String.raw`C:\out\data.bin`]) {
    const error = Object.freeze({
      code: 'InvalidArgument',
      message: `Invalid input: Cannot determine default output directory beside root bundle path: ${bundlePath}. Specify --output.`,
      path,
    });
    const calls = [];
    const locks = [];
    let questions = 0;
    const outcome = await app.executeMergeWithConsent({
      bundlePath,
      outputPath: '',
      createProgressChannel: () => '__CHANNEL__:1',
      onLockChange: locked => locks.push(locked),
      invoke: async (command, args) => {
        calls.push({ command, args, locks: [...locks] });
        throw error;
      },
      ask: async () => { questions += 1; return true; },
    });

    assert.equal(questions, 0, `unexpected overwrite question for path ${path}`);
    assert.deepEqual(calls, [{
      command: 'run_merge',
      args: { bundlePath, outputPath: null, force: false, onProgress: '__CHANNEL__:1' },
      locks: [true],
    }]);
    assert.equal(outcome.status, 'error');
    assert.equal(outcome.error, error);
    assert.deepEqual(locks, [true, false]);
  }
});

test('merge overwrite consent: decline sends one force:false call and no retry', async () => {
  const invokes = [];
  const asks = [];
  const lockEvents = [];
  let shuttingDown = false;

  const outcome = await app.executeMergeWithConsent({
    bundlePath: '/work/source.bin.chunks',
    outputPath: null,
    createProgressChannel: () => ({ id: 'chan-1' }),
    isShuttingDown: () => shuttingDown,
    onLockChange: (locked) => lockEvents.push(locked),
    invoke: async (cmd, args) => {
      invokes.push({ cmd, args });
      throw {
        code: 'DestinationAlreadyExists',
        message: 'File already exists: /work/resolved_from_core.bin',
        path: '/work/resolved_from_core.bin',
      };
    },
    ask: async (msg, opts) => {
      assert.deepEqual(lockEvents, [true]);
      asks.push({ msg, opts });
      return false;
    },
  });

  assert.equal(outcome.status, 'declined');
  assert.equal(invokes.length, 1);
  assert.equal(invokes[0].cmd, 'run_merge');
  assert.equal(invokes[0].args.force, false);
  assert.equal(invokes[0].args.bundlePath, '/work/source.bin.chunks');
  assert.equal(invokes[0].args.outputPath, null);
  assert.equal(asks.length, 1);
  assert.equal(
    asks[0].msg,
    'Destination already exists:\n/work/resolved_from_core.bin\n\nOverwrite existing file?',
  );
  assert.deepEqual(asks[0].opts, { title: 'Confirm Overwrite', kind: 'warning' });
  assert.deepEqual(lockEvents, [true, false]);
});

test('merge overwrite consent: accept retries once with force:true and exact returned path', async () => {
  const invokes = [];
  const lockEvents = [];
  let asks = 0;

  const outcome = await app.executeMergeWithConsent({
    bundlePath: '/work/source.bin.chunks',
    outputPath: '/work/user_selected_dir',
    createProgressChannel: () => ({ id: `chan-${invokes.length + 1}` }),
    isShuttingDown: () => false,
    onLockChange: (locked) => lockEvents.push(locked),
    invoke: async (cmd, args) => {
      invokes.push({ cmd, args });
      if (invokes.length === 1) {
        throw {
          code: 'DestinationAlreadyExists',
          message: 'File already exists: /work/user_selected_dir/original_name.bin',
          path: '/work/user_selected_dir/original_name.bin',
        };
      }
      return { destination_path: '/work/user_selected_dir/original_name.bin' };
    },
    ask: async (_msg, opts) => {
      assert.deepEqual(opts, { title: 'Confirm Overwrite', kind: 'warning' });
      assert.deepEqual(lockEvents, [true]);
      asks += 1;
      return true;
    },
  });

  assert.equal(asks, 1);
  assert.equal(outcome.status, 'ok');
  assert.deepEqual(outcome.result, {
    destination_path: '/work/user_selected_dir/original_name.bin',
  });
  assert.equal(invokes.length, 2);
  assert.equal(invokes[0].cmd, 'run_merge');
  assert.equal(invokes[0].args.force, false);
  assert.equal(invokes[0].args.bundlePath, '/work/source.bin.chunks');
  assert.equal(invokes[0].args.outputPath, '/work/user_selected_dir');

  assert.equal(invokes[1].cmd, 'run_merge');
  assert.equal(invokes[1].args.force, true);
  assert.equal(invokes[1].args.bundlePath, '/work/source.bin.chunks');
  assert.equal(invokes[1].args.outputPath, '/work/user_selected_dir/original_name.bin');
  assert.deepEqual(lockEvents, [true, false]);
});

test('merge folder refusal ends selection or confirmed retry at the displayed filename', async () => {
  const path = String.raw`C:\work\out\data.bin`;
  const folder = {
    code: 'Io',
    message: `File system error: Merge destination is a directory: ${path}. Choose another output file or folder.`,
    path: null,
  };
  for (const changed of [false, true]) {
    const calls = [];
    const locks = [];
    const prompts = [];
    const outcome = await app.executeMergeWithConsent({
      bundlePath: 'source.chunks',
      outputPath: changed ? 'out' : '',
      createProgressChannel: () => `__CHANNEL__:${calls.length + 1}`,
      onLockChange: value => locks.push(value),
      invoke: async (command, args) => {
        calls.push({ command, ...args });
        if (changed && calls.length === 1) {
          throw { code: 'DestinationAlreadyExists', message: `File already exists: ${path}`, path };
        }
        throw folder;
      },
      ask: async (text, options) => {
        prompts.push({ text, options, locks: [...locks] });
        return true;
      },
    });
    const first = { command: 'run_merge', bundlePath: 'source.chunks', outputPath: changed ? 'out' : null,
      force: false, onProgress: '__CHANNEL__:1' };
    const retry = { ...first, outputPath: path, force: true, onProgress: '__CHANNEL__:2' };
    assert.deepEqual(calls, changed ? [first, retry] : [first]);
    assert.deepEqual(prompts, changed ? [{
      text: `Destination already exists:\n${path}\n\nOverwrite existing file?`,
      options: { title: 'Confirm Overwrite', kind: 'warning' }, locks: [true],
    }] : []);
    assert.deepEqual(outcome, { status: 'error', error: folder });
    assert.deepEqual(locks, [true, false]);
  }
});

test('merge overwrite consent: null or empty path never prompts or retries', async () => {
  for (const badPath of [null, '']) {
    let askCount = 0;
    const invokes = [];
    const outcome = await app.executeMergeWithConsent({
      bundlePath: '/work/source.bin.chunks',
      outputPath: null,
      createProgressChannel: () => ({}),
      isShuttingDown: () => false,
      onLockChange: () => {},
      invoke: async (cmd, args) => {
        invokes.push({ cmd, args });
        throw {
          code: 'DestinationAlreadyExists',
          message: 'File already exists: /work/nonutf8?.bin',
          path: badPath,
        };
      },
      ask: async () => {
        askCount += 1;
        return true;
      },
    });
    assert.equal(outcome.status, 'error');
    assert.equal(askCount, 0);
    assert.equal(invokes.length, 1);
  }
});

test('merge overwrite consent: second error on retry never prompts again, and shutdown during dialog skips retry and keeps lock', async () => {
  // 1. Second error after force retry never prompts again.
  let asks = 0;
  let invokes = 0;
  const secondErrOutcome = await app.executeMergeWithConsent({
    bundlePath: '/work/source.bin.chunks',
    outputPath: null,
    createProgressChannel: () => ({}),
    isShuttingDown: () => false,
    onLockChange: () => {},
    invoke: async () => {
      invokes += 1;
      throw {
        code: 'DestinationAlreadyExists',
        message: 'File already exists: /work/other.bin',
        path: '/work/other.bin',
      };
    },
    ask: async () => {
      asks += 1;
      return true;
    },
  });
  assert.equal(secondErrOutcome.status, 'error');
  assert.equal(asks, 1);
  assert.equal(invokes, 2);

  // 2. Shutdown arriving while confirmation dialog is open skips retry and preserves lock.
  let shutdown = false;
  let retryInvoked = false;
  const locks = [];
  const shutdownOutcome = await app.executeMergeWithConsent({
    bundlePath: '/work/source.bin.chunks',
    outputPath: null,
    createProgressChannel: () => ({}),
    isShuttingDown: () => shutdown,
    onLockChange: (v) => locks.push(v),
    invoke: async () => {
      if (retryInvoked) {
        throw new Error('unexpected retry');
      }
      retryInvoked = true;
      throw {
        code: 'DestinationAlreadyExists',
        message: 'File already exists: /work/out.bin',
        path: '/work/out.bin',
      };
    },
    ask: async () => {
      shutdown = true;
      return true;
    },
  });
  assert.equal(shutdownOutcome.status, 'shutdown');
  assert.deepEqual(locks, [true]);
});

test('deriveStatusView formats finalizing, empty success, zero-safe progress, and reuse count', () => {
  const finalizing = app.deriveStatusView({
    phase: 'running',
    operation: 'Split',
    progress: {
      operation: 'Split',
      current_chunk: 1,
      total_chunks: 2,
      bytes_processed: 2048,
      total_bytes: 2048,
    },
    shutdownPending: false,
    detail: '',
    reusedChunks: 0,
  });
  assert.equal(finalizing.badge, 'Finalizing');
  assert.equal(finalizing.chunkText, '2 / 2 chunks');
  assert.equal(finalizing.percent, 100);

  const emptyDone = app.deriveStatusView({
    phase: 'success',
    operation: 'Split',
    progress: null,
    shutdownPending: false,
    detail: 'Created bundle: /tmp/empty.bin.chunks',
    reusedChunks: 0,
  });
  assert.equal(emptyDone.chunkText, '0 / 0 chunks');
  assert.equal(emptyDone.bytesText, '0 bytes');
  assert.equal(emptyDone.percent, 0);
  assert.equal(emptyDone.reuseText, '');

  const reusedDone = app.deriveStatusView({
    phase: 'success',
    operation: 'Split',
    progress: null,
    shutdownPending: false,
    detail: 'Created bundle: /tmp/sample.bin.chunks',
    reusedChunks: 3,
  });
  assert.equal(reusedDone.reuseText, 'Reused chunks: 3');
});

function createDeferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function createFakeDom(domOpts = {}) {
  const byId = new Map();
  const byClass = new Map();
  const styleProps = (el) => {
    const map = new Map();
    return {
      colorScheme: '',
      width: '',
      setProperty(k, v) {
        map.set(k, String(v));
      },
      getPropertyValue(k) {
        return map.get(k) || '';
      },
      snapshot() {
        return Object.fromEntries(map.entries());
      },
    };
  };

  function makeElement(id, classes = [], dataset = {}) {
    const classSet = new Set(classes);
    const listeners = new Map();
    const attrs = new Map();
    const animations = [];
    const el = {
      id,
      value: '',
      disabled: false,
      hidden: false,
      inert: false,
      textContent: '',
      className: classes.join(' '),
      dataset: { ...dataset },
      animations,
      style: null,
      focused: false,
      scrollCalls: [],
      focus() {
        el.focused = true;
      },
      scrollIntoView(opts) {
        el.scrollCalls.push(opts);
      },
      getBoundingClientRect() {
        return { left: 0, top: 0, width: 400, height: 300 };
      },
      animate(keyframes, opts) {
        let cancelled = false;
        const anim = {
          keyframes,
          opts,
          cancel() {
            cancelled = true;
          },
          get cancelled() {
            return cancelled;
          },
        };
        animations.push(anim);
        return anim;
      },
      classList: {
        toggle(cls, force) {
          const on = force !== undefined ? Boolean(force) : !classSet.has(cls);
          if (on) {
            classSet.add(cls);
          } else {
            classSet.delete(cls);
          }
          el.className = Array.from(classSet).join(' ');
          return on;
        },
        contains(cls) {
          return classSet.has(cls);
        },
      },
      setAttribute(name, val) {
        attrs.set(name, String(val));
      },
      getAttribute(name) {
        return attrs.get(name) ?? null;
      },
      addEventListener(type, fn) {
        if (!listeners.has(type)) {
          listeners.set(type, []);
        }
        listeners.get(type).push(fn);
      },
      async trigger(type, extra = {}) {
        const handlers = listeners.get(type) || [];
        for (const fn of handlers) {
          await fn({ target: el, preventDefault() {}, ...extra });
        }
      },
    };
    el.style = styleProps(el);
    if (id) {
      byId.set(id, el);
    }
    for (const cls of classes) {
      if (!byClass.has(cls)) {
        byClass.set(cls, []);
      }
      byClass.get(cls).push(el);
    }
    return el;
  }

  for (const tab of ['split', 'verify', 'merge']) {
    const tabBtn = makeElement(`tab-${tab}`, ['tab-button'], { tab });
    tabBtn.setAttribute('aria-selected', tab === 'split' ? 'true' : 'false');
    tabBtn.setAttribute('tabindex', tab === 'split' ? '0' : '-1');
    const panel = makeElement(`panel-${tab}`, ['tab-panel', 'cp-pane'], { panel: tab });
    panel.hidden = tab !== 'split';
    panel.inert = tab !== 'split';
    makeElement(`${tab}-source-card`, ['studio-card', 'studio-hero', 'cp-pane']);
  }
  makeElement('status-panel', ['status-panel', 'cp-pane']);
  makeElement('status-result', ['studio-result']);
  makeElement('status-actions', ['studio-status-actions']);
  for (let i = 0; i < 9; i += 1) {
    makeElement(`status-block-${i}`, ['studio-block']);
  }
  const appearanceSelect = makeElement('appearance-select');
  appearanceSelect.value = 'system';

  for (const id of [
    'split-input-path',
    'split-source-title',
    'split-source-meta',
    'split-pick-input',
    'split-pick-input-label',
    'split-clear-input',
    'split-output-dir',
    'split-pick-output',
    'split-clear-output',
    'split-submit',
    'verify-bundle-path',
    'verify-bundle-title',
    'verify-bundle-meta',
    'verify-pick-bundle',
    'verify-pick-bundle-label',
    'verify-clear-bundle',
    'verify-submit',
    'merge-bundle-path',
    'merge-bundle-title',
    'merge-bundle-meta',
    'merge-pick-bundle',
    'merge-pick-bundle-label',
    'merge-clear-bundle',
    'merge-output-path',
    'merge-pick-output',
    'merge-clear-output',
    'merge-submit',
    'status-badge',
    'cancel-button',
    'status-chunks',
    'status-bytes',
    'status-progress',
    'status-progress-fill',
    'status-percent',
    'status-phase-label',
    'status-result-title',
    'status-message',
    'status-reuse',
  ]) {
    makeElement(id);
  }
  const chunkSizeEl = makeElement('split-chunk-size');
  chunkSizeEl.value = '500';

  const docRoot = makeElement('doc-root');
  const winListeners = new Map();
  let nextFrameId = 1;
  const frameQueue = new Map();
  const cancelledFrames = [];
  const mediaMap = {
    '(prefers-color-scheme: dark)': Boolean(domOpts.osDark),
    '(prefers-reduced-motion: reduce)': Boolean(domOpts.reducedMotion),
    '(hover: hover) and (prefers-reduced-motion: no-preference)':
      domOpts.hover !== undefined ? Boolean(domOpts.hover) : !domOpts.reducedMotion,
  };
  const mqlListeners = new Map();
  const storageMap = new Map(Object.entries(domOpts.initialStorage || {}));
  const localStorage = domOpts.storage || {
    getItem(k) {
      return storageMap.has(k) ? storageMap.get(k) : null;
    },
    setItem(k, v) {
      storageMap.set(k, String(v));
    },
  };

  const win = {
    localStorage,
    requestAnimationFrame(cb) {
      const id = nextFrameId++;
      frameQueue.set(id, cb);
      return id;
    },
    cancelAnimationFrame(id) {
      cancelledFrames.push(id);
      frameQueue.delete(id);
    },
    flushNextFrame() {
      const first = frameQueue.entries().next();
      if (first.done) return false;
      const [id, cb] = first.value;
      frameQueue.delete(id);
      cb();
      return true;
    },
    pendingFrameCount() {
      return frameQueue.size;
    },
    cancelledFrames,
    matchMedia(query) {
      if (!mqlListeners.has(query)) {
        mqlListeners.set(query, []);
      }
      return {
        media: query,
        get matches() {
          return Boolean(mediaMap[query]);
        },
        addEventListener(type, fn) {
          if (type === 'change') {
            mqlListeners.get(query).push(fn);
          }
        },
        removeEventListener(type, fn) {
          const list = mqlListeners.get(query) || [];
          const idx = list.indexOf(fn);
          if (idx >= 0) list.splice(idx, 1);
        },
      };
    },
    setMediaMatch(query, value) {
      mediaMap[query] = Boolean(value);
      for (const fn of mqlListeners.get(query) || []) {
        fn({ media: query, matches: Boolean(value) });
      }
    },
    addEventListener(type, fn) {
      if (!winListeners.has(type)) {
        winListeners.set(type, []);
      }
      winListeners.get(type).push(fn);
    },
    trigger(type) {
      for (const fn of winListeners.get(type) || []) {
        fn();
      }
    },
  };

  const doc = {
    documentElement: docRoot,
    getElementById(id) {
      return byId.get(id) || null;
    },
    querySelectorAll(selector) {
      const cls = selector.startsWith('.') ? selector.slice(1) : selector;
      return byClass.get(cls) || [];
    },
  };

  return { doc, win, el: Object.fromEntries(byId.entries()), storageMap };
}

function createFakeTauri(overrides = {}) {
  const eventListeners = new Map();
  class FakeChannel {
    constructor() {
      this.onmessage = () => {};
    }
  }
  const tauri = {
    core: {
      Channel: FakeChannel,
      invoke: overrides.invoke || (async () => ({})),
    },
    dialog: {
      open: overrides.open || (async () => null),
      save: overrides.save || (async () => null),
      ask: overrides.ask || (async () => false),
    },
    event: {
      listen: async (name, cb) => {
        eventListeners.set(name, cb);
        return () => {
          eventListeners.delete(name);
        };
      },
    },
    emitEvent(name, payload) {
      const cb = eventListeners.get(name);
      if (cb) {
        cb({ payload });
      }
    },
  };
  return tauri;
}

const successCases = [
  {
    form: 'split', key: 'bundle_path', prefix: 'Created bundle: ',
    fallback: "Bundle created. Some characters couldn't be displayed.",
    args: { inputPath: '/source', outputDir: '/parts', chunkSizeMib: 2 },
  },
  {
    form: 'verify', key: 'bundle_path', prefix: 'Verified bundle: ',
    fallback: "Bundle verified. Some characters couldn't be displayed.",
    args: { bundlePath: '/check.chunks' },
  },
  {
    form: 'merge', key: 'destination_path', prefix: 'Merged file: ',
    fallback: "File restored. Some characters couldn't be displayed.",
    args: { bundlePath: '.', outputPath: null, force: false },
  },
];

function mountResultForm({ form, args }) {
  const { doc, win, el } = createFakeDom();
  const fields = {
    'split-input-path': '/source', 'split-output-dir': '/parts', 'split-chunk-size': '2',
    'verify-bundle-path': '/check.chunks', 'merge-bundle-path': '.', 'merge-output-path': '',
  };
  const calls = [];
  let prompts = 0;
  let reply;
  const tauri = createFakeTauri({
    invoke: async (command, { onProgress, ...request }) => {
      calls.push({ command, request, onProgress });
      return reply(onProgress);
    },
    ask: async () => { prompts += 1; return true; },
  });
  app.mountUi({ document: doc, window: win, tauri });
  for (const [id, value] of Object.entries(fields)) el[id].value = value;
  const submit = async (respond) => {
    reply = respond;
    const before = calls.length;
    await el[`${form}-submit`].trigger('click');
    assert.equal(prompts, 0, 'display text must never authorize an overwrite prompt');
    assert.equal(calls.length, before + 1);
    const call = calls[before];
    assert.equal(call.command, `run_${form}`);
    assert.deepEqual(call.request, args);
    assert.ok(call.onProgress instanceof tauri.core.Channel);
    for (const [id, value] of Object.entries(fields)) {
      assert.equal(el[id].value, value, id);
      assert.equal(el[id].disabled, false, id);
    }
    for (const id of ['split-submit', 'verify-submit', 'merge-submit']) {
      assert.equal(el[id].disabled, false, id);
    }
    assert.equal(el['cancel-button'].disabled, true);
    assert.equal(Object.hasOwn(el['status-message'], 'innerHTML'), false);
  };
  const success = async (result, expected, reuse = '') => {
    let pending;
    await submit((channel) => {
      channel.onmessage({ current_chunk: 2, total_chunks: 3, bytes_processed: 12, total_bytes: 12 });
      pending = [el['status-badge'].textContent, el[`${form}-submit`].disabled];
      return result;
    });
    assert.deepEqual(pending, ['Finalizing', true]);
    assert.equal(el['status-message'].textContent, expected);
    assert.equal(el['status-badge'].textContent, 'Completed');
    assert.equal(el['status-result-title'].textContent, 'Complete');
    assert.equal(el['status-chunks'].textContent, '3 / 3 chunks');
    assert.equal(el['status-bytes'].textContent, '12 bytes / 12 bytes');
    assert.equal(el['status-percent'].textContent, '100%');
    assert.equal(el['status-progress'].value, 100);
    assert.equal(el['status-reuse'].textContent, reuse);
    assert.equal(el['status-reuse'].hidden, !reuse);
  };
  return { el, submit, success };
}

for (const scenario of successCases) {
  const { form, key, prefix, fallback } = scenario;
  test(`${form} exact success takes precedence over display text`, async () => {
    const { success } = mountResultForm(scenario);
    for (const path of ['/normal', '  ', ' ./�/東京/<b>file</b> ']) {
      await success({ [key]: path, display_path: '/wrong' }, prefix + path);
    }
  });

  test(`${form} approximate success is display only`, async () => {
    const { success } = mountResultForm(scenario);
    const counts = form === 'split' ? { reused_chunks: 2 } : {};
    await success(
      { [key]: null, display_path: '/�/<b>file</b> ', ...counts },
      `${fallback} Approximate path: /�/<b>file</b> `,
      form === 'split' ? 'Reused chunks: 2' : '',
    );
    await success({ [key]: '/next' }, prefix + '/next');
    await success({ [key]: null, display_path: '  ' }, `${fallback} Approximate path:   `);
  });

  test(`${form} malformed success keeps completion without a path`, async () => {
    const { success } = mountResultForm(scenario);
    for (const result of [
      undefined, null, 42, 'text', {}, { display_path: '/wrong' },
      { [key]: '', display_path: '/wrong' }, { [key]: 1, display_path: '/wrong' },
      { [key]: null }, { [key]: null, display_path: null },
      { [key]: null, display_path: '' }, { [key]: null, display_path: ['wrong'] },
    ]) {
      await success(result, fallback);
    }
  });
}

test('merge refuses overwrite consent from a display hint alone', async () => {
  const { el, submit } = mountResultForm(successCases[2]);
  const error = {
    code: 'DestinationAlreadyExists', path: null, display_path: '/wrong',
    message: 'File already exists: /�/restored.bin',
  };
  await submit(() => { throw error; });
  assert.equal(el['status-badge'].textContent, 'Error');
  assert.equal(el['status-message'].textContent, 'File already exists: /�/restored.bin');
});

test('ui submit and picker handlers preserve trailing-space paths and send null for empty optional outputs', async () => {
  const calls = [];
  const { doc, win, el } = createFakeDom();
  const tauri = createFakeTauri({
    invoke: async (cmd, args) => {
      calls.push({ cmd, args });
      if (cmd === 'run_split') {
        return { bundle_path: `${args.inputPath}.chunks`, reused_chunks: 0 };
      }
      if (cmd === 'run_verify') {
        return { bundle_path: args.bundlePath };
      }
      if (cmd === 'run_merge') {
        if (!args.force) {
          throw {
            code: 'DestinationAlreadyExists',
            message: 'File already exists',
            path: '/tmp/dest /existing ',
          };
        }
        return { destination_path: args.outputPath };
      }
      throw new Error(`unexpected command ${cmd}`);
    },
    open: async ({ title }) => {
      if (title === 'Select File to Split') return '/tmp/input ';
      if (title === 'Select Output Folder') return '/tmp/out ';
      return '/tmp/bundle ';
    },
    save: async () => '/tmp/dest ',
    ask: async () => true,
  });

  app.mountUi({ document: doc, window: win, tauri });

  await el['split-pick-input'].trigger('click');
  await el['split-pick-output'].trigger('click');
  assert.equal(el['split-input-path'].value, '/tmp/input ');
  assert.equal(el['split-output-dir'].value, '/tmp/out ');
  await el['split-submit'].trigger('click');

  el['split-clear-output'].trigger('click');
  await el['split-submit'].trigger('click');

  await el['verify-pick-bundle'].trigger('click');
  assert.equal(el['verify-bundle-path'].value, '/tmp/bundle ');
  await el['verify-submit'].trigger('click');

  await el['merge-pick-bundle'].trigger('click');
  await el['merge-pick-output'].trigger('click');
  assert.equal(el['merge-bundle-path'].value, '/tmp/bundle ');
  assert.equal(el['merge-output-path'].value, '/tmp/dest ');
  await el['merge-submit'].trigger('click');

  el['merge-clear-output'].trigger('click');
  await el['merge-submit'].trigger('click');

  assert.equal(calls.length, 7);
  assert.equal(calls[0].cmd, 'run_split');
  assert.equal(calls[0].args.inputPath, '/tmp/input ');
  assert.equal(calls[0].args.outputDir, '/tmp/out ');

  assert.equal(calls[1].cmd, 'run_split');
  assert.equal(calls[1].args.inputPath, '/tmp/input ');
  assert.equal(calls[1].args.outputDir, null);

  assert.equal(calls[2].cmd, 'run_verify');
  assert.equal(calls[2].args.bundlePath, '/tmp/bundle ');

  assert.equal(calls[3].cmd, 'run_merge');
  assert.equal(calls[3].args.bundlePath, '/tmp/bundle ');
  assert.equal(calls[3].args.outputPath, '/tmp/dest ');
  assert.equal(calls[3].args.force, false);

  assert.equal(calls[4].cmd, 'run_merge');
  assert.equal(calls[4].args.bundlePath, '/tmp/bundle ');
  assert.equal(calls[4].args.outputPath, '/tmp/dest /existing ');
  assert.equal(calls[4].args.force, true);

  assert.equal(calls[5].cmd, 'run_merge');
  assert.equal(calls[5].args.outputPath, null);
  assert.equal(calls[5].args.force, false);

  assert.equal(calls[6].cmd, 'run_merge');
  assert.equal(calls[6].args.outputPath, '/tmp/dest /existing ');
  assert.equal(calls[6].args.force, true);
});

test('merge overwrite consent: dialog.ask rejection shows error, skips retry, and unlocks ordinary form', async () => {
  const calls = [];
  const { doc, win, el } = createFakeDom();
  const tauri = createFakeTauri({
    invoke: async (cmd, args) => {
      calls.push({ cmd, args });
      throw {
        code: 'DestinationAlreadyExists',
        message: 'File already exists: /work/existing.bin',
        path: '/work/existing.bin',
      };
    },
    ask: async () => {
      throw new Error('Dialog service disconnected');
    },
  });

  app.mountUi({ document: doc, window: win, tauri });
  el['merge-bundle-path'].value = '/work/existing.bin.chunks';
  await el['merge-submit'].trigger('click');

  assert.equal(calls.length, 1);
  assert.equal(el['status-badge'].textContent, 'Error');
  assert.equal(el['status-message'].textContent, 'Dialog service disconnected');
  assert.equal(el['merge-submit'].disabled, false);
  assert.equal(el['split-submit'].disabled, false);
  assert.equal(el['cancel-button'].disabled, true);
});

test('merge overwrite consent: dialog.ask rejection during shutdown keeps lock and shutdown state without retry', async () => {
  const calls = [];
  const { doc, win, el } = createFakeDom();
  const tauri = createFakeTauri({
    invoke: async (cmd, args) => {
      calls.push({ cmd, args });
      throw {
        code: 'DestinationAlreadyExists',
        message: 'File already exists: /work/existing.bin',
        path: '/work/existing.bin',
      };
    },
    ask: async () => {
      tauri.emitEvent('cancelling-on-close', {});
      throw new Error('Dialog closed by shutdown');
    },
  });

  app.mountUi({ document: doc, window: win, tauri });
  await Promise.resolve();
  el['merge-bundle-path'].value = '/work/existing.bin.chunks';
  await el['merge-submit'].trigger('click');

  assert.equal(calls.length, 1);
  assert.equal(el['status-badge'].textContent, 'Closing');
  assert.equal(el['status-message'].textContent, 'Shutdown in progress; operation cancelled.');
  assert.equal(el['merge-submit'].disabled, true);
  assert.equal(el['split-submit'].disabled, true);
  assert.equal(el['cancel-button'].disabled, true);
});

test('file, folder, and save pickers recover cleanly from rejections and keep existing paths intact', async () => {
  const { doc, win, el } = createFakeDom();
  const tauri = createFakeTauri({
    open: async ({ title }) => {
      throw new Error(`Open failed for ${title}`);
    },
    save: async () => {
      throw new Error('Save dialog crashed');
    },
  });

  app.mountUi({ document: doc, window: win, tauri });
  el['split-input-path'].value = '/keep/input.bin ';
  el['split-output-dir'].value = '/keep/out ';
  el['verify-bundle-path'].value = '/keep/verify.chunks';
  el['merge-bundle-path'].value = '/keep/merge.chunks';
  el['merge-output-path'].value = '/keep/merged.bin';

  await el['split-pick-input'].trigger('click');
  assert.equal(el['split-input-path'].value, '/keep/input.bin ');
  assert.equal(el['status-badge'].textContent, 'Error');
  assert.equal(el['status-message'].textContent, 'Open failed for Select File to Split');
  assert.equal(el['split-submit'].disabled, false);

  await el['split-pick-output'].trigger('click');
  assert.equal(el['split-output-dir'].value, '/keep/out ');
  assert.equal(el['status-message'].textContent, 'Open failed for Select Output Folder');
  assert.equal(el['split-submit'].disabled, false);

  await el['verify-pick-bundle'].trigger('click');
  assert.equal(el['verify-bundle-path'].value, '/keep/verify.chunks');
  assert.equal(el['status-message'].textContent, 'Open failed for Select Bundle Folder');
  assert.equal(el['verify-submit'].disabled, false);

  await el['merge-pick-bundle'].trigger('click');
  assert.equal(el['merge-bundle-path'].value, '/keep/merge.chunks');
  assert.equal(el['status-message'].textContent, 'Open failed for Select Bundle Folder');
  assert.equal(el['merge-submit'].disabled, false);

  await el['merge-pick-output'].trigger('click');
  assert.equal(el['merge-output-path'].value, '/keep/merged.bin');
  assert.equal(el['status-badge'].textContent, 'Error');
  assert.equal(el['status-message'].textContent, 'Save dialog crashed');
  assert.equal(el['merge-submit'].disabled, false);
});

test('late picker resolution or rejection after work or shutdown begins preserves active and shutdown state', async () => {
  // 1. Late open resolve and rejection while a Verify job is actively running.
  const openDeferred1 = createDeferred();
  const openDeferred2 = createDeferred();
  const verifyDeferred = createDeferred();
  let openCalls = 0;

  const dom1 = createFakeDom();
  const tauri1 = createFakeTauri({
    open: () => {
      openCalls += 1;
      return openCalls === 1 ? openDeferred1.promise : openDeferred2.promise;
    },
    invoke: async () => verifyDeferred.promise,
  });

  app.mountUi({ document: dom1.doc, window: dom1.win, tauri: tauri1 });
  dom1.el['split-input-path'].value = '/original/input.bin';
  dom1.el['split-output-dir'].value = '/original/out';
  dom1.el['verify-bundle-path'].value = '/work/bundle.chunks';

  const pendingPick1 = dom1.el['split-pick-input'].trigger('click');
  const pendingPick2 = dom1.el['split-pick-output'].trigger('click');
  const runningVerify = dom1.el['verify-submit'].trigger('click');

  assert.equal(dom1.el['status-badge'].textContent, 'Verify');
  assert.equal(dom1.el['verify-submit'].disabled, true);

  openDeferred1.resolve('/late/ignored.bin');
  openDeferred2.reject(new Error('late open failure'));
  await pendingPick1;
  await pendingPick2;

  assert.equal(dom1.el['split-input-path'].value, '/original/input.bin');
  assert.equal(dom1.el['split-output-dir'].value, '/original/out');
  assert.equal(dom1.el['status-badge'].textContent, 'Verify');
  assert.equal(dom1.el['status-message'].textContent, 'Verify in progress...');
  assert.equal(dom1.el['verify-submit'].disabled, true);

  verifyDeferred.resolve({ bundle_path: '/work/bundle.chunks' });
  await runningVerify;
  assert.equal(dom1.el['status-badge'].textContent, 'Completed');

  // 2. Late save rejection after shutdown has begun leaves shutdown lock and message intact.
  const saveDeferred = createDeferred();
  const dom2 = createFakeDom();
  const tauri2 = createFakeTauri({
    save: () => saveDeferred.promise,
  });

  app.mountUi({ document: dom2.doc, window: dom2.win, tauri: tauri2 });
  await Promise.resolve();
  dom2.el['merge-output-path'].value = '/original/merged.bin';
  const pendingSave = dom2.el['merge-pick-output'].trigger('click');

  tauri2.emitEvent('cancelling-on-close', {});
  assert.equal(dom2.el['status-badge'].textContent, 'Closing');
  assert.equal(dom2.el['merge-submit'].disabled, true);

  saveDeferred.reject(new Error('late save error during shutdown'));
  await pendingSave;

  assert.equal(dom2.el['merge-output-path'].value, '/original/merged.bin');
  assert.equal(dom2.el['status-badge'].textContent, 'Closing');
  assert.equal(
    dom2.el['status-message'].textContent,
    'Shutdown in progress; new operations cannot be started.',
  );
  assert.equal(dom2.el['merge-submit'].disabled, true);
});

test('stale picker successful reply after completed Verify leaves path, badge, and result intact', async () => {
  const openDeferred = createDeferred();
  const { doc, win, el } = createFakeDom();
  const tauri = createFakeTauri({
    open: () => openDeferred.promise,
    invoke: async (cmd, args) => {
      assert.equal(cmd, 'run_verify');
      return { bundle_path: args.bundlePath };
    },
  });

  app.mountUi({ document: doc, window: win, tauri });
  el['split-input-path'].value = '/original/input.bin';
  el['verify-bundle-path'].value = '/verified.chunks';

  const stalePick = el['split-pick-input'].trigger('click');
  await el['verify-submit'].trigger('click');

  assert.equal(el['status-badge'].textContent, 'Completed');
  assert.equal(el['status-message'].textContent, 'Verified bundle: /verified.chunks');

  openDeferred.resolve('/stale/replaced.bin');
  await stalePick;

  assert.equal(el['split-input-path'].value, '/original/input.bin');
  assert.equal(el['status-badge'].textContent, 'Completed');
  assert.equal(el['status-message'].textContent, 'Verified bundle: /verified.chunks');
});

test('stale picker failed reply after completed Verify leaves path, badge, and result intact', async () => {
  const openDeferred = createDeferred();
  const { doc, win, el } = createFakeDom();
  const tauri = createFakeTauri({
    open: () => openDeferred.promise,
    invoke: async (cmd, args) => {
      assert.equal(cmd, 'run_verify');
      return { bundle_path: args.bundlePath };
    },
  });

  app.mountUi({ document: doc, window: win, tauri });
  el['split-input-path'].value = '/existing/source.bin';
  el['verify-bundle-path'].value = '/verified.chunks';

  const stalePick = el['split-pick-input'].trigger('click');
  await el['verify-submit'].trigger('click');

  assert.equal(el['status-badge'].textContent, 'Completed');
  assert.equal(el['status-message'].textContent, 'Verified bundle: /verified.chunks');

  openDeferred.reject(new Error('Stale picker error should be ignored'));
  await stalePick;

  assert.equal(el['split-input-path'].value, '/existing/source.bin');
  assert.equal(el['status-badge'].textContent, 'Completed');
  assert.equal(el['status-message'].textContent, 'Verified bundle: /verified.chunks');
});

test('operation counter advances on valid Split and Merge submits, not on invalid inputs', async () => {
  // 1. Invalid Split submit does not advance counter, so a current open picker still applies.
  const currentOpen = createDeferred();
  const domInvalid = createFakeDom();
  const tauriInvalid = createFakeTauri({
    open: () => currentOpen.promise,
  });
  app.mountUi({ document: domInvalid.doc, window: domInvalid.win, tauri: tauriInvalid });
  domInvalid.el['split-input-path'].value = '';
  domInvalid.el['split-output-dir'].value = '/keep/out';
  const pickAfterInvalid = domInvalid.el['split-pick-input'].trigger('click');
  await domInvalid.el['split-submit'].trigger('click');
  assert.equal(domInvalid.el['status-badge'].textContent, 'Error');
  currentOpen.resolve('/selected/after_invalid.bin');
  await pickAfterInvalid;
  assert.equal(domInvalid.el['split-input-path'].value, '/selected/after_invalid.bin');

  // 2. Valid Split completion invalidates an earlier pending picker.
  const staleSplitPick = createDeferred();
  const domSplit = createFakeDom();
  const tauriSplit = createFakeTauri({
    open: () => staleSplitPick.promise,
    invoke: async (cmd, args) => {
      assert.equal(cmd, 'run_split');
      return { bundle_path: `${args.inputPath}.chunks`, reused_chunks: 0 };
    },
  });
  app.mountUi({ document: domSplit.doc, window: domSplit.win, tauri: tauriSplit });
  domSplit.el['split-input-path'].value = '/real/input.bin';
  domSplit.el['split-chunk-size'].value = '500';
  const pendingSplit = domSplit.el['split-pick-input'].trigger('click');
  await domSplit.el['split-submit'].trigger('click');
  assert.equal(domSplit.el['status-badge'].textContent, 'Completed');
  staleSplitPick.resolve('/stale/after_split.bin');
  await pendingSplit;
  assert.equal(domSplit.el['split-input-path'].value, '/real/input.bin');

  // 3. Valid Merge (including forced retry) invalidates an earlier pending picker.
  const staleMergePick = createDeferred();
  const domMerge = createFakeDom();
  let mergeCalls = 0;
  const tauriMerge = createFakeTauri({
    save: () => staleMergePick.promise,
    invoke: async (cmd, args) => {
      assert.equal(cmd, 'run_merge');
      mergeCalls += 1;
      if (!args.force) {
        throw {
          code: 'DestinationAlreadyExists',
          message: 'Exists',
          path: '/real/merged.bin',
        };
      }
      return { destination_path: args.outputPath };
    },
    ask: async () => true,
  });
  app.mountUi({ document: domMerge.doc, window: domMerge.win, tauri: tauriMerge });
  domMerge.el['merge-bundle-path'].value = '/real/merged.bin.chunks';
  domMerge.el['merge-output-path'].value = '/real/user_dest.bin';
  const pendingMerge = domMerge.el['merge-pick-output'].trigger('click');
  await domMerge.el['merge-submit'].trigger('click');
  assert.equal(mergeCalls, 2);
  assert.equal(domMerge.el['status-badge'].textContent, 'Completed');
  assert.equal(domMerge.el['status-message'].textContent, 'Merged file: /real/merged.bin');
  staleMergePick.reject(new Error('Stale save error after merge'));
  await pendingMerge;
  assert.equal(domMerge.el['merge-output-path'].value, '/real/user_dest.bin');
  assert.equal(domMerge.el['status-badge'].textContent, 'Completed');
  assert.equal(domMerge.el['status-message'].textContent, 'Merged file: /real/merged.bin');
});

test('invalid Verify preserves a pending picker', async () => {
  const openDeferred = createDeferred();
  let invokeCalls = 0;
  const { doc, win, el } = createFakeDom();
  const tauri = createFakeTauri({
    open: () => openDeferred.promise,
    invoke: async () => {
      invokeCalls += 1;
      return {};
    },
  });

  app.mountUi({ document: doc, window: win, tauri });
  el['verify-bundle-path'].value = '';
  el['split-input-path'].value = '/keep/existing.bin';

  const pendingPick = el['split-pick-input'].trigger('click');
  await el['verify-submit'].trigger('click');

  assert.equal(invokeCalls, 0);
  assert.equal(
    el['status-message'].textContent,
    'Invalid input: please choose a bundle folder to verify.',
  );

  openDeferred.resolve('/selected/after_invalid.bin ');
  await pendingPick;

  assert.equal(el['split-input-path'].value, '/selected/after_invalid.bin ');
});

test('invalid Merge preserves a pending picker', async () => {
  const openDeferred = createDeferred();
  let invokeCalls = 0;
  const { doc, win, el } = createFakeDom();
  const tauri = createFakeTauri({
    open: () => openDeferred.promise,
    invoke: async () => {
      invokeCalls += 1;
      return {};
    },
  });

  app.mountUi({ document: doc, window: win, tauri });
  el['merge-bundle-path'].value = '';
  el['split-input-path'].value = '/keep/existing.bin';

  const pendingPick = el['split-pick-input'].trigger('click');
  await el['merge-submit'].trigger('click');

  assert.equal(invokeCalls, 0);
  assert.equal(
    el['status-message'].textContent,
    'Invalid input: please choose a bundle folder to merge.',
  );

  openDeferred.resolve('/selected/after_invalid.bin ');
  await pendingPick;

  assert.equal(el['split-input-path'].value, '/selected/after_invalid.bin ');
});

test('zero Split size preserves a pending picker', async () => {
  const openDeferred = createDeferred();
  let invokeCalls = 0;
  const { doc, win, el } = createFakeDom();
  const tauri = createFakeTauri({
    open: () => openDeferred.promise,
    invoke: async () => {
      invokeCalls += 1;
      return {};
    },
  });

  app.mountUi({ document: doc, window: win, tauri });
  el['split-input-path'].value = '/valid/input.bin';
  el['split-chunk-size'].value = '0';
  el['split-output-dir'].value = '/keep/out';

  const pendingPick = el['split-pick-output'].trigger('click');
  await el['split-submit'].trigger('click');

  assert.equal(invokeCalls, 0);
  assert.equal(
    el['status-message'].textContent,
    'Invalid input: chunk size must be at least 1 MiB',
  );

  openDeferred.resolve('/selected/after_invalid.bin ');
  await pendingPick;

  assert.equal(el['split-output-dir'].value, '/selected/after_invalid.bin ');
});

test('appearance defaults to System on missing or invalid storage, persists explicit choices, and follows live OS changes in System mode', async () => {
  // 1. Missing stored value -> system; invalid stored value -> system; follows OS changes.
  const dom1 = createFakeDom({
    osDark: false,
    initialStorage: { 'chunker.appearance': 'neon-invalid' },
  });
  app.mountUi({ document: dom1.doc, window: dom1.win, tauri: createFakeTauri() });

  assert.equal(dom1.el['appearance-select'].value, 'system');
  assert.equal(dom1.doc.documentElement.dataset.appearance, 'system');
  assert.equal(dom1.doc.documentElement.dataset.resolvedAppearance, 'light');

  dom1.win.setMediaMatch('(prefers-color-scheme: dark)', true);
  assert.equal(dom1.doc.documentElement.dataset.resolvedAppearance, 'dark');

  // 2. Explicit dark choice persists and ignores OS changes to light.
  dom1.el['appearance-select'].value = 'dark';
  await dom1.el['appearance-select'].trigger('change');
  assert.equal(dom1.doc.documentElement.dataset.appearance, 'dark');
  assert.equal(dom1.doc.documentElement.dataset.resolvedAppearance, 'dark');
  assert.equal(dom1.storageMap.get('chunker.appearance'), 'dark');

  dom1.win.setMediaMatch('(prefers-color-scheme: dark)', false);
  assert.equal(dom1.doc.documentElement.dataset.resolvedAppearance, 'dark');

  // 3. Fresh mount restores stored dark choice cleanly.
  const dom2 = createFakeDom({
    osDark: false,
    initialStorage: Object.fromEntries(dom1.storageMap.entries()),
  });
  app.mountUi({ document: dom2.doc, window: dom2.win, tauri: createFakeTauri() });
  assert.equal(dom2.el['appearance-select'].value, 'dark');
  assert.equal(dom2.doc.documentElement.dataset.appearance, 'dark');
  assert.equal(dom2.doc.documentElement.dataset.resolvedAppearance, 'dark');

  // 4. Switching back to system resumes tracking OS scheme.
  dom2.el['appearance-select'].value = 'system';
  await dom2.el['appearance-select'].trigger('change');
  assert.equal(dom2.doc.documentElement.dataset.appearance, 'system');
  assert.equal(dom2.doc.documentElement.dataset.resolvedAppearance, 'light');
  dom2.win.setMediaMatch('(prefers-color-scheme: dark)', true);
  assert.equal(dom2.doc.documentElement.dataset.resolvedAppearance, 'dark');
});

test('appearance changes during active job preserve job, inputs, and tab without Tauri calls, and recover when storage throws', async () => {
  const verifyDeferred = createDeferred();
  let invokeCalls = 0;
  let capturedProgressChannel = null;
  const throwingStorage = {
    getItem() {
      throw new Error('storage read blocked');
    },
    setItem() {
      throw new Error('storage write blocked');
    },
  };
  const dom = createFakeDom({
    osDark: false,
    storage: throwingStorage,
  });
  const tauri = createFakeTauri({
    invoke: async (cmd, args) => {
      invokeCalls += 1;
      assert.equal(cmd, 'run_verify');
      capturedProgressChannel = args.onProgress;
      return verifyDeferred.promise;
    },
  });

  app.mountUi({ document: dom.doc, window: dom.win, tauri });
  assert.equal(dom.el['appearance-select'].value, 'system');

  await dom.el['tab-verify'].trigger('click');
  dom.el['split-input-path'].value = '/keep/path.bin';
  dom.el['verify-bundle-path'].value = '/work/bundle.chunks';
  const runningVerify = dom.el['verify-submit'].trigger('click');

  assert.equal(invokeCalls, 1);
  assert.ok(capturedProgressChannel, 'expected onProgress channel passed to run_verify');
  assert.equal(dom.el['status-badge'].textContent, 'Verify');
  assert.equal(dom.el['verify-submit'].disabled, true);
  assert.equal(dom.el['cancel-button'].disabled, false);
  assert.equal(dom.el['appearance-select'].disabled, false);

  // 1. Mid-operation progress update -> verify metrics, test OS change in System mode, then switch System -> Dark.
  capturedProgressChannel.onmessage({
    total_chunks: 10,
    current_chunk: 4,
    total_bytes: 1000,
    bytes_processed: 500,
  });
  assert.equal(dom.el['status-percent'].textContent, '50%');
  assert.equal(dom.el['status-progress'].value, 50);
  assert.equal(dom.el['status-progress-fill'].style.width, '50%');
  assert.equal(dom.el['status-chunks'].textContent, '5 / 10 chunks');
  assert.equal(dom.el['status-bytes'].textContent, '500 bytes / 1000 bytes');

  dom.win.setMediaMatch('(prefers-color-scheme: dark)', true);
  assert.equal(dom.el['appearance-select'].value, 'system');
  assert.equal(dom.doc.documentElement.dataset.appearance, 'system');
  assert.equal(dom.doc.documentElement.dataset.resolvedAppearance, 'dark');
  assert.equal(dom.el['status-percent'].textContent, '50%');
  assert.equal(dom.el['status-progress'].value, 50);
  assert.equal(dom.el['status-progress-fill'].style.width, '50%');
  assert.equal(dom.el['status-chunks'].textContent, '5 / 10 chunks');
  assert.equal(dom.el['status-bytes'].textContent, '500 bytes / 1000 bytes');
  assert.equal(dom.el['status-badge'].textContent, 'Verify');
  assert.equal(dom.el['split-input-path'].value, '/keep/path.bin');
  assert.equal(dom.el['verify-bundle-path'].value, '/work/bundle.chunks');
  assert.equal(dom.el['panel-verify'].hidden, false);
  assert.equal(dom.el['panel-verify'].inert, false);
  assert.equal(dom.el['verify-submit'].disabled, true);
  assert.equal(dom.el['cancel-button'].disabled, false);
  assert.equal(dom.el['appearance-select'].disabled, false);
  assert.equal(invokeCalls, 1);

  dom.el['appearance-select'].value = 'dark';
  await dom.el['appearance-select'].trigger('change');

  assert.equal(dom.doc.documentElement.dataset.appearance, 'dark');
  assert.equal(dom.doc.documentElement.dataset.resolvedAppearance, 'dark');
  assert.equal(dom.el['status-percent'].textContent, '50%');
  assert.equal(dom.el['status-progress'].value, 50);
  assert.equal(dom.el['status-progress-fill'].style.width, '50%');
  assert.equal(dom.el['status-chunks'].textContent, '5 / 10 chunks');
  assert.equal(dom.el['status-bytes'].textContent, '500 bytes / 1000 bytes');
  assert.equal(dom.el['status-badge'].textContent, 'Verify');
  assert.equal(dom.el['split-input-path'].value, '/keep/path.bin');
  assert.equal(dom.el['verify-bundle-path'].value, '/work/bundle.chunks');
  assert.equal(dom.el['panel-verify'].hidden, false);
  assert.equal(dom.el['verify-submit'].disabled, true);
  assert.equal(dom.el['cancel-button'].disabled, false);
  assert.equal(dom.el['appearance-select'].disabled, false);
  assert.equal(invokeCalls, 1);

  // 2. Finalizing progress update while Verify still pending -> verify values, then switch Dark -> Light.
  capturedProgressChannel.onmessage({
    total_chunks: 10,
    current_chunk: 9,
    total_bytes: 1000,
    bytes_processed: 1000,
  });
  assert.equal(dom.el['status-badge'].textContent, 'Finalizing');
  assert.equal(dom.el['status-percent'].textContent, '100%');
  assert.equal(dom.el['status-progress'].value, 100);
  assert.equal(dom.el['status-progress-fill'].style.width, '100%');
  assert.equal(dom.el['status-chunks'].textContent, '10 / 10 chunks');
  assert.equal(dom.el['status-bytes'].textContent, '1000 bytes / 1000 bytes');

  dom.el['appearance-select'].value = 'light';
  await dom.el['appearance-select'].trigger('change');

  assert.equal(dom.doc.documentElement.dataset.appearance, 'light');
  assert.equal(dom.doc.documentElement.dataset.resolvedAppearance, 'light');
  assert.equal(dom.el['status-badge'].textContent, 'Finalizing');
  assert.equal(dom.el['status-percent'].textContent, '100%');
  assert.equal(dom.el['status-progress'].value, 100);
  assert.equal(dom.el['status-progress-fill'].style.width, '100%');
  assert.equal(dom.el['status-chunks'].textContent, '10 / 10 chunks');
  assert.equal(dom.el['status-bytes'].textContent, '1000 bytes / 1000 bytes');
  assert.equal(dom.el['split-input-path'].value, '/keep/path.bin');
  assert.equal(dom.el['verify-bundle-path'].value, '/work/bundle.chunks');
  assert.equal(dom.el['panel-verify'].hidden, false);
  assert.equal(dom.el['verify-submit'].disabled, true);
  assert.equal(dom.el['cancel-button'].disabled, false);
  assert.equal(dom.el['appearance-select'].disabled, false);
  assert.equal(invokeCalls, 1);

  // 3. Verify completes cleanly.
  verifyDeferred.resolve({ bundle_path: '/work/bundle.chunks' });
  await runningVerify;
  assert.equal(dom.el['status-badge'].textContent, 'Completed');
  assert.equal(dom.el['status-message'].textContent, 'Verified bundle: /work/bundle.chunks');
});

test('tab transitions keep inactive panels hidden and inert, retain latest result, cancel superseded animations, and respect reduced motion', async () => {
  // 1. Standard motion: visible/inert sync, result retention, and animation cancellation on rapid switch.
  const dom = createFakeDom({ reducedMotion: false });
  const tauri = createFakeTauri({
    invoke: async (_cmd, args) => ({ bundle_path: args.bundlePath }),
  });
  app.mountUi({ document: dom.doc, window: dom.win, tauri });

  dom.el['verify-bundle-path'].value = '/work/sample.chunks';
  await dom.el['tab-verify'].trigger('click');
  assert.equal(dom.el['tab-verify'].getAttribute('aria-selected'), 'true');
  assert.equal(dom.el['panel-verify'].hidden, false);
  assert.equal(dom.el['panel-verify'].inert, false);
  assert.equal(dom.el['panel-split'].hidden, true);
  assert.equal(dom.el['panel-split'].inert, true);
  assert.equal(dom.el['panel-verify'].animations.length, 1);
  const verifyAnim = dom.el['panel-verify'].animations[0];
  assert.equal(verifyAnim.opts.duration, 150);

  await dom.el['verify-submit'].trigger('click');
  assert.equal(dom.el['status-badge'].textContent, 'Completed');
  assert.equal(dom.el['status-message'].textContent, 'Verified bundle: /work/sample.chunks');

  // Rapid switch: Verify -> Merge -> Split cancels the Verify and Merge animations while retaining result.
  await dom.el['tab-merge'].trigger('click');
  assert.equal(verifyAnim.cancelled, true);
  const mergeAnim = dom.el['panel-merge'].animations[0];
  assert.equal(mergeAnim.cancelled, false);

  await dom.el['tab-split'].trigger('click');
  assert.equal(mergeAnim.cancelled, true);
  assert.equal(dom.el['panel-split'].animations.length, 1);
  assert.equal(dom.el['panel-split'].animations[0].cancelled, false);
  assert.equal(dom.el['panel-split'].hidden, false);
  assert.equal(dom.el['panel-split'].inert, false);
  assert.equal(dom.el['panel-merge'].hidden, true);
  assert.equal(dom.el['panel-merge'].inert, true);
  assert.equal(dom.el['status-badge'].textContent, 'Completed');
  assert.equal(dom.el['status-message'].textContent, 'Verified bundle: /work/sample.chunks');

  // 2. Reduced motion: instant switch starts zero animations.
  const domReduced = createFakeDom({ reducedMotion: true });
  app.mountUi({ document: domReduced.doc, window: domReduced.win, tauri: createFakeTauri() });
  await domReduced.el['tab-verify'].trigger('click');
  assert.equal(domReduced.el['panel-verify'].hidden, false);
  assert.equal(domReduced.el['panel-verify'].inert, false);
  assert.equal(domReduced.el['panel-verify'].animations.length, 0);
});

test('pointer glow coalesces updates to one animation frame, resets on leave without restoring stale position, and skips when reduced motion is active', async () => {
  // 1. Coalesce rapid pointermove events to one rAF update using latest coordinates.
  const dom = createFakeDom({ reducedMotion: false, hover: true });
  app.mountUi({ document: dom.doc, window: dom.win, tauri: createFakeTauri() });
  const pane = dom.el['panel-split'];

  await pane.trigger('pointermove', { clientX: 40, clientY: 30 });
  await pane.trigger('pointermove', { clientX: 200, clientY: 150 });
  await pane.trigger('pointermove', { clientX: 300, clientY: 225 });
  assert.equal(dom.win.pendingFrameCount(), 1);
  assert.equal(pane.style.getPropertyValue('--mx'), '');

  assert.equal(dom.win.flushNextFrame(), true);
  assert.equal(dom.win.pendingFrameCount(), 0);
  assert.equal(pane.style.getPropertyValue('--mx'), '75%');
  assert.equal(pane.style.getPropertyValue('--my'), '75%');
  assert.equal(pane.style.getPropertyValue('--dx'), '-2px');
  assert.equal(pane.style.getPropertyValue('--dy'), '-2px');

  // 2. Queued update cancelled & cleared on pointerleave, never restores stale position.
  await pane.trigger('pointermove', { clientX: 100, clientY: 60 });
  assert.equal(dom.win.pendingFrameCount(), 1);
  await pane.trigger('pointerleave');
  assert.equal(dom.win.pendingFrameCount(), 0);
  assert.equal(dom.win.cancelledFrames.length, 1);
  assert.equal(pane.style.getPropertyValue('--dx'), '0px');
  assert.equal(pane.style.getPropertyValue('--dy'), '0px');
  assert.equal(pane.style.getPropertyValue('--mx'), '50%');
  assert.equal(pane.style.getPropertyValue('--my'), '50%');

  // 3. Reduced motion schedules no frames and keeps controls functional.
  const domReduced = createFakeDom({ reducedMotion: true, hover: false });
  app.mountUi({ document: domReduced.doc, window: domReduced.win, tauri: createFakeTauri() });
  await domReduced.el['panel-split'].trigger('pointermove', { clientX: 120, clientY: 90 });
  assert.equal(domReduced.win.pendingFrameCount(), 0);
});

function trackPropertyWrites(obj, prop) {
  let current = obj[prop];
  let writes = 0;
  Object.defineProperty(obj, prop, {
    configurable: true,
    enumerable: true,
    get() {
      return current;
    },
    set(next) {
      writes += 1;
      current = next;
    },
  });
  return {
    count: () => writes,
  };
}

test('result live region skips redundant DOM writes during progress and updates once on phase change', async () => {
  const verifyDeferred = createDeferred();
  let capturedProgressChannel = null;
  const dom = createFakeDom();
  const tauri = createFakeTauri({
    invoke: async (cmd, args) => {
      assert.equal(cmd, 'run_verify');
      capturedProgressChannel = args.onProgress;
      return verifyDeferred.promise;
    },
  });

  app.mountUi({ document: dom.doc, window: dom.win, tauri });
  await dom.el['tab-verify'].trigger('click');
  dom.el['verify-bundle-path'].value = '/work/live.chunks';
  const runningVerify = dom.el['verify-submit'].trigger('click');

  assert.equal(dom.el['status-result-title'].textContent, 'Verify running');
  assert.equal(dom.el['status-message'].textContent, 'Verify in progress...');
  assert.equal(dom.el['status-reuse'].textContent, '');
  assert.equal(dom.el['status-reuse'].hidden, true);

  const titleWrites = trackPropertyWrites(dom.el['status-result-title'], 'textContent');
  const messageWrites = trackPropertyWrites(dom.el['status-message'], 'textContent');
  const reuseTextWrites = trackPropertyWrites(dom.el['status-reuse'], 'textContent');
  const reuseHiddenWrites = trackPropertyWrites(dom.el['status-reuse'], 'hidden');

  for (let step = 1; step <= 10; step += 1) {
    capturedProgressChannel.onmessage({
      total_chunks: 20,
      current_chunk: step - 1,
      total_bytes: 1000,
      bytes_processed: step * 50,
    });
    assert.equal(dom.el['status-progress'].value, step * 5);
    assert.equal(dom.el['status-progress-fill'].style.width, `${step * 5}%`);
    assert.equal(dom.el['status-percent'].textContent, `${step * 5}%`);
    assert.equal(dom.el['status-chunks'].textContent, `${step} / 20 chunks`);
    assert.equal(dom.el['status-bytes'].textContent, `${step * 50} bytes / 1000 bytes`);
  }

  assert.equal(titleWrites.count(), 0);
  assert.equal(messageWrites.count(), 0);
  assert.equal(reuseTextWrites.count(), 0);
  assert.equal(reuseHiddenWrites.count(), 0);

  capturedProgressChannel.onmessage({
    total_chunks: 20,
    current_chunk: 19,
    total_bytes: 1000,
    bytes_processed: 1000,
  });
  assert.equal(dom.el['status-badge'].textContent, 'Finalizing');
  assert.equal(dom.el['status-result-title'].textContent, 'Finishing operation');
  assert.equal(dom.el['status-message'].textContent, 'Finalizing verification and file output...');
  assert.equal(titleWrites.count(), 1);
  assert.equal(messageWrites.count(), 1);
  assert.equal(reuseTextWrites.count(), 0);
  assert.equal(reuseHiddenWrites.count(), 0);

  verifyDeferred.resolve({ bundle_path: '/work/live.chunks' });
  await runningVerify;
  assert.equal(dom.el['status-badge'].textContent, 'Completed');
  assert.equal(dom.el['status-result-title'].textContent, 'Complete');
  assert.equal(dom.el['status-message'].textContent, 'Verified bundle: /work/live.chunks');
  assert.equal(titleWrites.count(), 2);
  assert.equal(messageWrites.count(), 2);
  assert.equal(reuseTextWrites.count(), 0);
  assert.equal(reuseHiddenWrites.count(), 0);
});

test('pointer glow honors live reduced-motion changes, cancels queued frames, and resumes when re-enabled', async () => {
  const pointerMediaQuery = '(hover: hover) and (prefers-reduced-motion: no-preference)';
  const dom = createFakeDom({ reducedMotion: false, hover: true });
  app.mountUi({ document: dom.doc, window: dom.win, tauri: createFakeTauri() });
  const pane = dom.el['panel-split'];

  // Establish nonzero glow and shadow offsets.
  await pane.trigger('pointermove', { clientX: 300, clientY: 225 });
  assert.equal(dom.win.pendingFrameCount(), 1);
  assert.equal(dom.win.flushNextFrame(), true);
  assert.equal(pane.style.getPropertyValue('--dx'), '-2px');
  assert.equal(pane.style.getPropertyValue('--dy'), '-2px');
  assert.equal(pane.style.getPropertyValue('--mx'), '75%');
  assert.equal(pane.style.getPropertyValue('--my'), '75%');

  // Queue another pointer update, then disable pointer effects via reduced motion before flush.
  await pane.trigger('pointermove', { clientX: 80, clientY: 60 });
  assert.equal(dom.win.pendingFrameCount(), 1);
  dom.win.setMediaMatch(pointerMediaQuery, false);

  assert.equal(dom.win.pendingFrameCount(), 0);
  assert.equal(dom.win.cancelledFrames.length, 1);
  assert.equal(pane.style.getPropertyValue('--dx'), '0px');
  assert.equal(pane.style.getPropertyValue('--dy'), '0px');
  assert.equal(pane.style.getPropertyValue('--mx'), '50%');
  assert.equal(pane.style.getPropertyValue('--my'), '50%');
  assert.equal(dom.win.flushNextFrame(), false);
  assert.equal(pane.style.getPropertyValue('--dx'), '0px');
  assert.equal(pane.style.getPropertyValue('--dy'), '0px');

  // Further movement schedules no frame while reduced motion stays active.
  await pane.trigger('pointermove', { clientX: 120, clientY: 90 });
  assert.equal(dom.win.pendingFrameCount(), 0);

  // Re-enabling motion on a hover-capable device restores pointer effects on next move.
  dom.win.setMediaMatch(pointerMediaQuery, true);
  await pane.trigger('pointermove', { clientX: 300, clientY: 225 });
  assert.equal(dom.win.pendingFrameCount(), 1);
  assert.equal(dom.win.flushNextFrame(), true);
  assert.equal(pane.style.getPropertyValue('--dx'), '-2px');
  assert.equal(pane.style.getPropertyValue('--dy'), '-2px');
  assert.equal(pane.style.getPropertyValue('--mx'), '75%');
  assert.equal(pane.style.getPropertyValue('--my'), '75%');

  // Teardown detaches media listeners cleanly.
  await pane.trigger('pointermove', { clientX: 100, clientY: 75 });
  dom.win.trigger('pagehide');
  const cancelledAtPagehide = dom.win.cancelledFrames.length;
  dom.win.setMediaMatch(pointerMediaQuery, false);
  assert.equal(dom.win.cancelledFrames.length, cancelledAtPagehide);
});

test('real index.html enforces accessibility markup, initial panel state, and external-only assets', () => {
  const htmlUrl = new URL('./index.html', import.meta.url);
  const cssUrl = new URL('./styles.css', import.meta.url);
  const jsUrl = new URL('./app.js', import.meta.url);
  const html = readFileSync(htmlUrl, 'utf8');

  assert.equal(existsSync(cssUrl), true);
  assert.equal(existsSync(jsUrl), true);
  assert.ok(readFileSync(cssUrl, 'utf8').length > 0);
  assert.ok(readFileSync(jsUrl, 'utf8').length > 0);

  const progressMatch = html.match(/<progress\b[^>]*\bid="status-progress"[^>]*>/i);
  assert.ok(progressMatch, 'expected #status-progress element in index.html');
  assert.match(progressMatch[0], /\baria-label="Operation progress"/);

  const statusPanelMatch = html.match(/<aside\b[^>]*\bid="status-panel"[^>]*>/i);
  assert.ok(statusPanelMatch, 'expected #status-panel element in index.html');
  assert.equal(/\baria-live\s*=/i.test(statusPanelMatch[0]), false);

  const roleStatusMatches = html.match(/\brole\s*=\s*(["'])status\1/gi) || [];
  assert.equal(roleStatusMatches.length, 1);

  for (const panelId of ['panel-verify', 'panel-merge']) {
    const panelMatch = html.match(new RegExp(`<section\\b[^>]*\\bid="${panelId}"[^>]*>`, 'i'));
    assert.ok(panelMatch, `expected #${panelId} section in index.html`);
    assert.match(panelMatch[0], /\bhidden\b/i);
    assert.match(panelMatch[0], /\binert\b/i);
  }

  assert.equal(/\sstyle\s*=/i.test(html), false, 'index.html must not contain inline style attributes');
  assert.equal(/<style[\s>]/i.test(html), false, 'index.html must not contain <style> blocks');

  const stylesheetMatches = [...html.matchAll(/<link\b[^>]*\brel="stylesheet"[^>]*>/gi)];
  assert.equal(stylesheetMatches.length, 1);
  assert.match(stylesheetMatches[0][0], /\bhref="styles\.css"/);

  const scriptMatches = [...html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)];
  assert.equal(scriptMatches.length, 1);
  assert.match(scriptMatches[0][1], /\bsrc="app\.js"/);
  assert.equal(scriptMatches[0][2].trim(), '', 'index.html must not contain inline script content');
});

test('successful split with reused chunks shows the reuse line', async () => {
  const dom = createFakeDom();
  const tauri = createFakeTauri({
    invoke: async (command) => {
      assert.equal(command, 'run_split');
      return { bundle_path: '/tmp/input.chunks', reused_chunks: 3 };
    },
  });
  app.mountUi({ document: dom.doc, window: dom.win, tauri });
  dom.el['split-input-path'].value = '/tmp/input';
  await dom.el['split-submit'].trigger('click');

  assert.equal(dom.el['status-badge'].textContent, 'Completed');
  assert.equal(dom.el['status-reuse'].textContent, 'Reused chunks: 3');
  assert.equal(dom.el['status-reuse'].hidden, false);
});

test('Studio source cards display prominent basename, keep exact trailing-space paths, handle clear, and lock during work', async () => {
  const splitDeferred = createDeferred();
  let lastInvokedInput = null;
  const dom = createFakeDom();
  const tauri = createFakeTauri({
    open: async (opts) => {
      if (opts.title === 'Select File to Split') {
        return '/tmp/dir/space file ';
      }
      return '/work/merge.chunks';
    },
    invoke: async (cmd, args) => {
      assert.equal(cmd, 'run_split');
      lastInvokedInput = args.inputPath;
      return splitDeferred.promise;
    },
  });

  app.mountUi({ document: dom.doc, window: dom.win, tauri });

  // Initial empty state across Split, Verify, and Merge.
  assert.equal(dom.el['split-source-title'].textContent, 'Choose your file.');
  assert.equal(dom.el['split-pick-input-label'].textContent, 'Browse files');
  assert.equal(dom.el['split-clear-input'].hidden, true);
  assert.equal(dom.el['verify-bundle-title'].textContent, 'Choose a bundle folder.');
  assert.equal(dom.el['verify-clear-bundle'].hidden, true);
  assert.equal(dom.el['merge-bundle-title'].textContent, 'Choose a bundle folder.');
  assert.equal(dom.el['merge-clear-bundle'].hidden, true);

  // Pick Split file with literal trailing space -> prominent basename shown, full path preserved.
  await dom.el['split-pick-input'].trigger('click');
  assert.equal(dom.el['split-input-path'].value, '/tmp/dir/space file ');
  assert.equal(dom.el['split-source-title'].textContent, 'space file ');
  assert.equal(dom.el['split-pick-input-label'].textContent, 'Change file');
  assert.equal(dom.el['split-clear-input'].hidden, false);

  // Manual typed Verify folder with trailing separator preserves exact input value.
  dom.el['verify-bundle-path'].value = 'C:\\work\\bundle.chunks\\';
  await dom.el['verify-bundle-path'].trigger('input');
  assert.equal(dom.el['verify-bundle-path'].value, 'C:\\work\\bundle.chunks\\');
  assert.equal(dom.el['verify-bundle-title'].textContent, 'bundle.chunks');
  assert.equal(dom.el['verify-pick-bundle-label'].textContent, 'Change folder');
  assert.equal(dom.el['verify-clear-bundle'].hidden, false);

  // Pick Merge folder.
  await dom.el['merge-pick-bundle'].trigger('click');
  assert.equal(dom.el['merge-bundle-path'].value, '/work/merge.chunks');
  assert.equal(dom.el['merge-bundle-title'].textContent, 'merge.chunks');
  assert.equal(dom.el['merge-clear-bundle'].hidden, false);

  // During active Split, Remove buttons lock and cannot clear paths.
  const runningSplit = dom.el['split-submit'].trigger('click');
  assert.equal(lastInvokedInput, '/tmp/dir/space file ');
  assert.equal(dom.el['split-clear-input'].disabled, true);
  assert.equal(dom.el['verify-clear-bundle'].disabled, true);
  assert.equal(dom.el['merge-clear-bundle'].disabled, true);
  await dom.el['split-clear-input'].trigger('click');
  assert.equal(dom.el['split-input-path'].value, '/tmp/dir/space file ');

  splitDeferred.resolve({ bundle_path: '/tmp/dir/space file .chunks', reused_chunks: 0 });
  await runningSplit;
  assert.equal(dom.el['split-clear-input'].disabled, false);

  // After completion, Remove clears the input and restores idle hero copy.
  await dom.el['split-clear-input'].trigger('click');
  assert.equal(dom.el['split-input-path'].value, '');
  assert.equal(dom.el['split-source-title'].textContent, 'Choose your file.');
  assert.equal(dom.el['split-pick-input-label'].textContent, 'Browse files');
  assert.equal(dom.el['split-clear-input'].hidden, true);
});

test('Studio status progress blocks track real percent through finalizing, completion, and zero-percent reset', async () => {
  const splitDeferred = createDeferred();
  let capturedProgress = null;
  const dom = createFakeDom();
  const tauri = createFakeTauri({
    invoke: async (_cmd, args) => {
      capturedProgress = args.onProgress;
      return splitDeferred.promise;
    },
  });

  app.mountUi({ document: dom.doc, window: dom.win, tauri });
  const litBlocks = () =>
    dom.doc
      .querySelectorAll('.studio-block')
      .filter((b) => b.classList.contains('is-done')).length;

  assert.equal(litBlocks(), 0);
  dom.el['split-input-path'].value = '/work/movie.mkv';
  const runningSplit = dom.el['split-submit'].trigger('click');
  assert.equal(litBlocks(), 0);

  capturedProgress.onmessage({
    total_chunks: 10,
    current_chunk: 4,
    total_bytes: 1000,
    bytes_processed: 500,
  });
  assert.equal(dom.el['status-percent'].textContent, '50%');
  assert.equal(litBlocks(), 4);

  capturedProgress.onmessage({
    total_chunks: 10,
    current_chunk: 9,
    total_bytes: 1000,
    bytes_processed: 1000,
  });
  assert.equal(dom.el['status-badge'].textContent, 'Finalizing');
  assert.equal(litBlocks(), 9);

  splitDeferred.resolve({ bundle_path: '/work/movie.mkv.chunks', reused_chunks: 2 });
  await runningSplit;
  assert.equal(dom.el['status-badge'].textContent, 'Completed');
  assert.equal(litBlocks(), 9);
  assert.equal(dom.el['status-reuse'].textContent, 'Reused chunks: 2');

  // Empty Verify submit resets metrics/progress to 0%.
  await dom.el['tab-verify'].trigger('click');
  dom.el['verify-bundle-path'].value = '';
  await dom.el['verify-submit'].trigger('click');
  assert.equal(litBlocks(), 0);
});

test('Studio index.html and styles.css enforce sidebar rail, palette tokens, pointer glow geometry, and no prototype placeholders', () => {
  const html = readFileSync(new URL('./index.html', import.meta.url), 'utf8');
  const css = readFileSync(new URL('./styles.css', import.meta.url), 'utf8');

  assert.match(html, /class="studio-sidebar"/);
  assert.match(html, /src="icon\.svg"/);
  assert.match(html, /id="split-chunk-size"[^>]*value="500"/s);
  assert.equal((html.match(/class="cp-pane"|cp-pane\b/g) || []).length >= 4, true);
  assert.equal((html.match(/class="studio-block"/g) || []).length, 9);

  for (const forbidden of ['Design preview', 'Try sample', 'Estimated output', 'Resumable splitting', '>Pause<', '>Activity<', '>Settings<']) {
    assert.equal(html.includes(forbidden), false, `unexpected placeholder markup: ${forbidden}`);
  }

  for (const token of [
    '--canvas: #f6f7fa',
    '--sidebar: #edf0f4',
    '--ink: #252a35',
    '--accent: #5145cd',
    '--card-rim: #d5dbe5',
    'width: 156px',
    'width: 49px',
    'ellipse 270px 200px',
    'min-height: 278px',
    'scroll-margin-block',
  ]) {
    assert.equal(css.includes(token), true, `missing expected Studio token/rule: ${token}`);
  }
  assert.equal(/scroll-behavior\s*:\s*smooth/i.test(css), false);

  const tablistMatch = html.match(/<nav\b[^>]*\brole="tablist"[^>]*>/i);
  assert.ok(tablistMatch, 'expected tablist nav in index.html');
  assert.match(tablistMatch[0], /\baria-orientation="vertical"/);
  assert.match(html, /id="tab-split"[^>]*\btabindex="0"/s);
  assert.match(html, /id="tab-verify"[^>]*\btabindex="-1"/s);
  assert.match(html, /id="tab-merge"[^>]*\btabindex="-1"/s);
});

test('consecutive invalid Verify clicks reveal .studio-result twice, send zero commands, and deterministically replay the unchanged error', async () => {
  let invokeCalls = 0;
  const dom = createFakeDom();
  const tauri = createFakeTauri({
    invoke: async () => {
      invokeCalls += 1;
      return {};
    },
  });

  app.mountUi({ document: dom.doc, window: dom.win, tauri });
  await dom.el['tab-verify'].trigger('click');
  dom.el['verify-bundle-path'].value = '';

  const actionsEl = dom.el['status-actions'];
  const resultEl = dom.el['status-result'];
  const messageEl = dom.el['status-message'];

  // First click: establishes error and reveals .studio-result once.
  await dom.el['verify-submit'].trigger('click');
  assert.equal(invokeCalls, 0);
  assert.equal(messageEl.textContent, 'Invalid input: please choose a bundle folder to verify.');
  assert.equal(resultEl.scrollCalls.length, 1);
  assert.deepEqual(resultEl.scrollCalls[0], { block: 'nearest', inline: 'nearest', behavior: 'smooth' });
  assert.equal(actionsEl.scrollCalls.length, 0);
  assert.equal(dom.win.pendingFrameCount(), 0);

  // Track writes on status-message before the repeated click.
  const messageWrites = trackPropertyWrites(messageEl, 'textContent');

  // Second consecutive invalid click: reveals .studio-result again and replays the unchanged message across turns.
  await dom.el['verify-submit'].trigger('click');
  assert.equal(invokeCalls, 0);
  assert.equal(resultEl.scrollCalls.length, 2);
  assert.equal(actionsEl.scrollCalls.length, 0);
  assert.equal(messageEl.textContent, 'Invalid input: please choose a bundle folder to verify.');
  assert.equal(dom.win.pendingFrameCount(), 1);
  assert.equal(dom.win.flushNextFrame(), true);
  assert.equal(messageEl.textContent, '');
  assert.equal(dom.win.pendingFrameCount(), 1);
  assert.equal(dom.win.flushNextFrame(), true);
  assert.equal(dom.win.pendingFrameCount(), 0);
  assert.equal(messageEl.textContent, 'Invalid input: please choose a bundle folder to verify.');
  assert.equal(messageWrites.count(), 2);
});

test('status reveals target actions on start, result on outcomes and current picker errors, ignore stale rejections and ticks, and use auto for reduced motion', async () => {
  const pickerDeferred = createDeferred();
  const verifyDeferred = createDeferred();
  const stalePickerDeferred = createDeferred();
  let pickerMode = 'reject-current';
  let progressChannel = null;
  let invokeHandler = async (_cmd, args) => {
    progressChannel = args.onProgress;
    return verifyDeferred.promise;
  };

  const dom = createFakeDom({ reducedMotion: false });
  const tauri = createFakeTauri({
    open: async () => {
      if (pickerMode === 'reject-current') {
        return pickerDeferred.promise;
      }
      return stalePickerDeferred.promise;
    },
    invoke: (cmd, args) => invokeHandler(cmd, args),
  });

  app.mountUi({ document: dom.doc, window: dom.win, tauri });
  const actionsEl = dom.el['status-actions'];
  const resultEl = dom.el['status-result'];
  const cancelBtn = dom.el['cancel-button'];

  // 1. Current picker rejection reveals .studio-result.
  const pendingPick = dom.el['split-pick-input'].trigger('click');
  pickerDeferred.reject(new Error('Disk unreadable'));
  await pendingPick;
  assert.equal(dom.el['status-message'].textContent, 'Disk unreadable');
  assert.equal(resultEl.scrollCalls.length, 1);
  assert.equal(actionsEl.scrollCalls.length, 0);

  // 2. Starting stale picker then launching Verify invalidates stale picker, reveals .studio-status-actions, and keeps Cancel unfocused.
  pickerMode = 'stale';
  await dom.el['tab-verify'].trigger('click');
  assert.equal(resultEl.scrollCalls.length, 1);
  assert.equal(actionsEl.scrollCalls.length, 0);

  dom.el['verify-bundle-path'].value = '/work/bundle.chunks';
  const stalePick = dom.el['verify-pick-bundle'].trigger('click');

  const runningVerify = dom.el['verify-submit'].trigger('click');
  assert.equal(actionsEl.scrollCalls.length, 1);
  assert.deepEqual(actionsEl.scrollCalls[0], { block: 'nearest', inline: 'nearest', behavior: 'smooth' });
  assert.equal(cancelBtn.focused, false);

  // Ordinary progress ticks and appearance changes cause zero reveals and zero live-region writes.
  const messageWrites = trackPropertyWrites(dom.el['status-message'], 'textContent');
  progressChannel.onmessage({
    total_chunks: 4,
    current_chunk: 1,
    total_bytes: 400,
    bytes_processed: 200,
  });
  dom.el['appearance-select'].value = 'dark';
  await dom.el['appearance-select'].trigger('change');
  assert.equal(actionsEl.scrollCalls.length, 1);
  assert.equal(resultEl.scrollCalls.length, 1);
  assert.equal(messageWrites.count(), 0);

  // Stale picker rejects while running -> zero reveals.
  stalePickerDeferred.reject(new Error('Late dialog crash'));
  await stalePick;
  assert.equal(actionsEl.scrollCalls.length, 1);
  assert.equal(resultEl.scrollCalls.length, 1);
  assert.equal(dom.el['status-badge'].textContent, 'Verify');

  // Completion reveals .studio-result.
  verifyDeferred.resolve({ bundle_path: '/work/bundle.chunks' });
  await runningVerify;
  assert.equal(resultEl.scrollCalls.length, 2);
  assert.equal(actionsEl.scrollCalls.length, 1);
  assert.equal(dom.el['status-message'].textContent, 'Verified bundle: /work/bundle.chunks');

  // Cancellation and command error reveal .studio-result, using behavior: 'auto' under reduced motion.
  dom.win.setMediaMatch('(prefers-reduced-motion: reduce)', true);
  invokeHandler = async () => {
    throw { code: 'Cancelled', message: 'Operation cancelled.' };
  };
  await dom.el['verify-submit'].trigger('click');
  assert.equal(actionsEl.scrollCalls.length, 2);
  assert.deepEqual(actionsEl.scrollCalls[1], { block: 'nearest', inline: 'nearest', behavior: 'auto' });
  assert.equal(resultEl.scrollCalls.length, 3);
  assert.deepEqual(resultEl.scrollCalls[2], { block: 'nearest', inline: 'nearest', behavior: 'auto' });

  invokeHandler = async () => {
    throw { code: 'Io', message: 'File system error: denied' };
  };
  await dom.el['verify-submit'].trigger('click');
  assert.equal(actionsEl.scrollCalls.length, 3);
  assert.equal(resultEl.scrollCalls.length, 4);
  assert.deepEqual(resultEl.scrollCalls[3], { block: 'nearest', inline: 'nearest', behavior: 'auto' });
});

test('superseded error replay cannot overwrite a newer error, newly started operation, or shutdown', async () => {
  // 1. Newer error supersedes pending replay (including after clear turn).
  const domErr = createFakeDom();
  app.mountUi({ document: domErr.doc, window: domErr.win, tauri: createFakeTauri() });
  await domErr.el['tab-verify'].trigger('click');
  domErr.el['verify-bundle-path'].value = '';
  await domErr.el['verify-submit'].trigger('click');
  await domErr.el['verify-submit'].trigger('click');
  assert.equal(domErr.win.flushNextFrame(), true);
  assert.equal(domErr.el['status-message'].textContent, '');
  assert.equal(domErr.win.pendingFrameCount(), 1);

  await domErr.el['tab-merge'].trigger('click');
  domErr.el['merge-bundle-path'].value = '';
  await domErr.el['merge-submit'].trigger('click');
  assert.equal(domErr.el['status-message'].textContent, 'Invalid input: please choose a bundle folder to merge.');
  domErr.win.flushNextFrame();
  assert.equal(domErr.el['status-message'].textContent, 'Invalid input: please choose a bundle folder to merge.');

  // 2. Newly started operation supersedes pending replay.
  const verifyDeferred = createDeferred();
  const domRun = createFakeDom();
  app.mountUi({
    document: domRun.doc,
    window: domRun.win,
    tauri: createFakeTauri({ invoke: async () => verifyDeferred.promise }),
  });
  await domRun.el['tab-verify'].trigger('click');
  domRun.el['verify-bundle-path'].value = '';
  await domRun.el['verify-submit'].trigger('click');
  await domRun.el['verify-submit'].trigger('click');
  assert.equal(domRun.win.flushNextFrame(), true);
  assert.equal(domRun.el['status-message'].textContent, '');

  domRun.el['verify-bundle-path'].value = '/work/valid.chunks';
  const runningVerify = domRun.el['verify-submit'].trigger('click');
  assert.equal(domRun.el['status-message'].textContent, 'Verify in progress...');
  domRun.win.flushNextFrame();
  assert.equal(domRun.el['status-message'].textContent, 'Verify in progress...');
  verifyDeferred.resolve({ bundle_path: '/work/valid.chunks' });
  await runningVerify;

  // 3. Shutdown supersedes pending replay without letting any deferred frame write later.
  const domClose = createFakeDom();
  const tauriClose = createFakeTauri();
  app.mountUi({ document: domClose.doc, window: domClose.win, tauri: tauriClose });
  await Promise.resolve();
  await domClose.el['tab-verify'].trigger('click');
  domClose.el['verify-bundle-path'].value = '';
  await domClose.el['verify-submit'].trigger('click');
  await domClose.el['verify-submit'].trigger('click');
  assert.equal(domClose.win.flushNextFrame(), true);
  assert.equal(domClose.el['status-message'].textContent, '');
  assert.equal(domClose.win.pendingFrameCount(), 1);

  tauriClose.emitEvent('cancelling-on-close');
  assert.equal(domClose.el['status-badge'].textContent, 'Closing');
  assert.equal(domClose.el['status-result-title'].textContent, 'Closing');
  assert.equal(domClose.win.pendingFrameCount(), 0);
  const afterCloseWrites = trackPropertyWrites(domClose.el['status-message'], 'textContent');
  assert.equal(domClose.win.flushNextFrame(), false);
  assert.equal(afterCloseWrites.count(), 0);
});

test('pagehide cancels the pending repeated-error announcement', async () => {
  const dom = createFakeDom();
  app.mountUi({ document: dom.doc, window: dom.win, tauri: createFakeTauri() });
  await dom.el['tab-verify'].trigger('click');
  await dom.el['verify-submit'].trigger('click');

  const message = dom.el['status-message'];
  assert.equal(message.textContent, 'Invalid input: please choose a bundle folder to verify.');
  await dom.el['verify-submit'].trigger('click');
  assert.equal(dom.win.flushNextFrame(), true);
  assert.equal(message.textContent, '');
  assert.equal(dom.win.pendingFrameCount(), 1);

  const messageWrites = trackPropertyWrites(message, 'textContent');
  const cancellationsBeforeHide = dom.win.cancelledFrames.length;
  dom.win.trigger('pagehide');

  assert.equal(dom.win.cancelledFrames.length, cancellationsBeforeHide + 1);
  assert.equal(dom.win.pendingFrameCount(), 0);
  assert.equal(dom.win.flushNextFrame(), false);
  assert.equal(messageWrites.count(), 0);
});

test('vertical sidebar supports Up/Down wrapping, single roving tabindex, locks during work and shutdown, and Remove returns focus to Browse', async () => {
  const verifyDeferred = createDeferred();
  const dom = createFakeDom();
  const tauri = createFakeTauri({ invoke: async () => verifyDeferred.promise });
  app.mountUi({ document: dom.doc, window: dom.win, tauri });

  const tabSplit = dom.el['tab-split'];
  const tabVerify = dom.el['tab-verify'];
  const tabMerge = dom.el['tab-merge'];

  assert.equal(tabSplit.getAttribute('tabindex'), '0');
  assert.equal(tabVerify.getAttribute('tabindex'), '-1');
  assert.equal(tabMerge.getAttribute('tabindex'), '-1');

  // ArrowDown: Split -> Verify -> Merge -> Split (wrap).
  await tabSplit.trigger('keydown', { key: 'ArrowDown' });
  assert.equal(tabVerify.getAttribute('aria-selected'), 'true');
  assert.equal(tabVerify.getAttribute('tabindex'), '0');
  assert.equal(tabSplit.getAttribute('tabindex'), '-1');
  assert.equal(tabVerify.focused, true);
  assert.equal(dom.el['panel-verify'].hidden, false);
  assert.equal(dom.el['panel-verify'].inert, false);
  assert.equal(dom.el['panel-split'].hidden, true);
  assert.equal(dom.el['panel-split'].inert, true);

  await tabVerify.trigger('keydown', { key: 'ArrowDown' });
  assert.equal(tabMerge.getAttribute('aria-selected'), 'true');
  assert.equal(tabMerge.getAttribute('tabindex'), '0');
  assert.equal(tabVerify.getAttribute('tabindex'), '-1');
  assert.equal(tabMerge.focused, true);
  assert.equal(dom.el['panel-merge'].hidden, false);

  await tabMerge.trigger('keydown', { key: 'ArrowDown' });
  assert.equal(tabSplit.getAttribute('aria-selected'), 'true');
  assert.equal(tabSplit.getAttribute('tabindex'), '0');
  assert.equal(tabMerge.getAttribute('tabindex'), '-1');
  assert.equal(tabSplit.focused, true);

  // ArrowUp from Split wraps back to Merge.
  tabMerge.focused = false;
  await tabSplit.trigger('keydown', { key: 'ArrowUp' });
  assert.equal(tabMerge.getAttribute('aria-selected'), 'true');
  assert.equal(tabMerge.getAttribute('tabindex'), '0');
  assert.equal(tabMerge.focused, true);

  // Locked during active Verify job -> Up/Down cannot switch tabs or refocus.
  await tabMerge.trigger('keydown', { key: 'ArrowUp' }); // Merge -> Verify
  dom.el['verify-bundle-path'].value = '/work/bundle.chunks';
  const runningVerify = dom.el['verify-submit'].trigger('click');
  tabMerge.focused = false;
  await tabVerify.trigger('keydown', { key: 'ArrowDown' });
  assert.equal(tabVerify.getAttribute('aria-selected'), 'true');
  assert.equal(tabVerify.getAttribute('tabindex'), '0');
  assert.equal(tabMerge.focused, false);

  verifyDeferred.resolve({ bundle_path: '/work/bundle.chunks' });
  await runningVerify;

  // Remove returns focus to each card's Browse button.
  dom.el['split-input-path'].value = '/work/a.bin';
  await dom.el['split-input-path'].trigger('input');
  dom.el['split-pick-input'].focused = false;
  await dom.el['split-clear-input'].trigger('click');
  assert.equal(dom.el['split-clear-input'].hidden, true);
  assert.equal(dom.el['split-pick-input'].focused, true);

  dom.el['verify-bundle-path'].value = '/work/b.chunks';
  await dom.el['verify-bundle-path'].trigger('input');
  dom.el['verify-pick-bundle'].focused = false;
  await dom.el['verify-clear-bundle'].trigger('click');
  assert.equal(dom.el['verify-clear-bundle'].hidden, true);
  assert.equal(dom.el['verify-pick-bundle'].focused, true);

  dom.el['merge-bundle-path'].value = '/work/c.chunks';
  await dom.el['merge-bundle-path'].trigger('input');
  dom.el['merge-pick-bundle'].focused = false;
  await dom.el['merge-clear-bundle'].trigger('click');
  assert.equal(dom.el['merge-clear-bundle'].hidden, true);
  assert.equal(dom.el['merge-pick-bundle'].focused, true);

  // Locked during shutdown -> Up/Down cannot switch tabs.
  tauri.emitEvent('cancelling-on-close');
  tabMerge.focused = false;
  await tabVerify.trigger('keydown', { key: 'ArrowDown' });
  assert.equal(tabVerify.getAttribute('aria-selected'), 'true');
  assert.equal(tabMerge.focused, false);
});

test('source-card basename treats POSIX backslashes literally, trims Windows trailing separators, and keeps exact IPC paths', async () => {
  const invoked = [];
  const dom = createFakeDom();
  const tauri = createFakeTauri({
    invoke: async (cmd, args) => {
      invoked.push({ cmd, args });
      if (cmd === 'run_verify') {
        return { bundle_path: args.bundlePath };
      }
      return { bundle_path: `${args.inputPath}.chunks`, reused_chunks: 0 };
    },
  });

  app.mountUi({ document: dom.doc, window: dom.win, tauri });

  // POSIX path containing literal backslash.
  dom.el['split-input-path'].value = '/tmp/daily\\backup.chunks';
  await dom.el['split-input-path'].trigger('input');
  assert.equal(dom.el['split-source-title'].textContent, 'daily\\backup.chunks');
  assert.equal(dom.el['split-input-path'].value, '/tmp/daily\\backup.chunks');
  await dom.el['split-submit'].trigger('click');
  assert.equal(invoked[0].args.inputPath, '/tmp/daily\\backup.chunks');

  // Windows path with trailing separator.
  await dom.el['tab-verify'].trigger('click');
  dom.el['verify-bundle-path'].value = 'C:\\work\\bundle.chunks\\';
  await dom.el['verify-bundle-path'].trigger('input');
  assert.equal(dom.el['verify-bundle-title'].textContent, 'bundle.chunks');
  assert.equal(dom.el['verify-bundle-path'].value, 'C:\\work\\bundle.chunks\\');
  await dom.el['verify-submit'].trigger('click');
  assert.equal(invoked[1].args.bundlePath, 'C:\\work\\bundle.chunks\\');
});

test('MergeDurabilityUnconfirmed replaces Finalizing with terminal warning, displays path, unlocks controls, and skips consent or retry', async () => {
  const mergeDeferred = createDeferred();
  const invokes = [];
  let askCalls = 0;

  const { doc, win, el } = createFakeDom();
  const tauri = createFakeTauri({
    invoke: async (cmd, args) => {
      invokes.push({ cmd, args });
      return mergeDeferred.promise;
    },
    ask: async () => {
      askCalls += 1;
      return true;
    },
  });

  app.mountUi({ document: doc, window: win, tauri });

  await el['tab-merge'].trigger('click');
  el['merge-bundle-path'].value = '/work/sample.bin.chunks';
  el['merge-output-path'].value = '/work/restored.bin';

  const submitPromise = el['merge-submit'].trigger('click');
  assert.equal(invokes.length, 1);
  assert.equal(invokes[0].cmd, 'run_merge');
  assert.equal(invokes[0].args.force, false);
  assert.equal(el['merge-submit'].disabled, true);
  assert.equal(el['cancel-button'].disabled, false);

  invokes[0].args.onProgress.onmessage({
    kind: 'Merge',
    current_chunk: 0,
    total_chunks: 1,
    bytes_processed: 1024,
    total_bytes: 1024,
  });

  assert.equal(el['status-badge'].textContent, 'Finalizing');
  assert.equal(el['status-panel'].dataset.state, 'finalizing');
  assert.equal(el['status-result-title'].textContent, 'Finishing operation');

  const expectedMessage =
    "Merged, but couldn't confirm it's safely on disk. Output: /work/restored.bin. Directory sync error: Input/output error (os error 5).";
  mergeDeferred.reject({
    code: 'MergeDurabilityUnconfirmed',
    message: expectedMessage,
    path: '/work/restored.bin',
  });
  await submitPromise;

  assert.equal(el['status-panel'].dataset.state, 'warning');
  assert.equal(el['status-badge'].textContent, 'Warning');
  assert.equal(el['status-badge'].className, 'badge badge-warning');
  assert.equal(
    el['status-result-title'].textContent,
    "Merged, but couldn't confirm it's safely on disk",
  );
  assert.equal(el['status-message'].textContent, expectedMessage);
  assert.equal(el['status-message'].textContent.includes('/work/restored.bin'), true);
  assert.equal(
    ['Completed', 'Done', 'Error', 'Cancelled', 'Finalizing'].includes(el['status-badge'].textContent),
    false,
  );
  assert.equal(
    ['Complete', 'Operation failed', 'Operation cancelled', 'Finishing operation'].includes(
      el['status-result-title'].textContent,
    ),
    false,
  );
  assert.equal(el['merge-submit'].disabled, false);
  assert.equal(el['merge-bundle-path'].disabled, false);
  assert.equal(el['merge-output-path'].disabled, false);
  assert.equal(el['tab-split'].disabled, false);
  assert.equal(el['cancel-button'].disabled, true);
  assert.equal(askCalls, 0);
  assert.equal(invokes.length, 1);
});
