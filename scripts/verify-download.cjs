// node scripts/verify-download.cjs — 真实下载状态、命令封装和播放 store，隔离原生 I/O。
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const ts = require('typescript');
const { test } = require('node:test');

function load(file, mocks) {
  const source = fs.readFileSync(path.join(__dirname, '..', 'src', file), 'utf8');
  const js = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText;
  const exports = {};
  vm.runInNewContext(js, { exports, require: (id) => mocks[id], setTimeout: () => 1 }, { filename: file });
  return exports;
}

function setup() {
  const pending = [], revealed = [];
  const zustand = require('zustand');
  const store = load('store.ts', { zustand, './engine': { hooks: {}, bindReporter() {} } });
  const api = load('api.ts', {
    '@tauri-apps/api/core': {
      Channel: class { constructor(report) { this.onmessage = report; } },
      invoke: (cmd, args) => new Promise((resolve, reject) => pending.push({ cmd, ...args, resolve, reject })),
    },
  });
  const { useDownloads } = load('audioDownload.ts', {
    zustand, './api': api, './store': store,
    '@tauri-apps/plugin-opener': { revealItemInDir: async (file) => revealed.push(file) },
  });
  return { pending, revealed, ...store, download: useDownloads.getState().download, progress: () => useDownloads.getState().progress };
}

const first = { bvid: 'BV1cLeE6yE9R', cid: 1, title: '第一首' };
const second = { ...first, cid: 2, title: '第二首' };

test('按分 P 下载，同一行去重，完成只清理自己的进度并可定位实际文件', async () => {
  const h = setup();
  const a = h.download(first);
  await h.download({ ...first });
  const b = h.download(second);
  assert.equal(h.pending.length, 2);
  const [one, two] = h.pending;
  assert.equal(two.cmd, 'download_audio');
  assert.deepEqual([two.bvid, two.cid, two.title], [second.bvid, second.cid, second.title]);
  one.onProgress.onmessage(31);
  two.onProgress.onmessage(78);
  assert.equal(h.progress()[h.keyOf(second)], 78);
  two.resolve('/Downloads/第二首 (1).m4a');
  await b;
  assert.equal(h.progress()[h.keyOf(first)], 31);
  assert.equal(h.progress()[h.keyOf(second)], undefined);
  h.usePlayer.getState().toast.action.run();
  assert.deepEqual(h.revealed, ['/Downloads/第二首 (1).m4a']);
  one.resolve('/Downloads/第一首.m4a');
  await a;
  assert.equal(Object.keys(h.progress()).length, 0);
});

test('失败后可重试，迟到的进度不覆盖新任务，切歌不受影响', async () => {
  const h = setup();
  const tracks = [{ ...first, uid: 'a' }, { ...second, uid: 'b' }];
  h.usePlayer.setState({ tracks, currentId: 'a', playing: true });
  const task = h.download(first);
  h.pending[0].reject('网络异常');
  await task;
  const { toast } = h.usePlayer.getState();
  assert.match(toast.text, /网络异常/);
  assert.equal(toast.action.label, '重试');
  toast.action.run();
  const retry = h.pending[1];
  retry.onProgress.onmessage(12);
  h.pending[0].onProgress.onmessage(90);
  assert.equal(h.progress()[h.keyOf(first)], 12);
  h.usePlayer.setState({ currentId: 'b', position: 27 });
  retry.resolve('/Downloads/第一首.m4a');
  await new Promise(setImmediate);
  const state = h.usePlayer.getState();
  assert.equal(state.tracks, tracks);
  assert.deepEqual([state.currentId, state.playing, state.position], ['b', true, 27]);
  assert.equal(h.progress()[h.keyOf(first)], undefined);
});
