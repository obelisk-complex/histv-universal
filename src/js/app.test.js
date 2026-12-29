// Loads the real app.js against a stub page and backend, then drives it through
// the same listeners a user's clicks and key presses reach.
const { describe, it } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, 'app.js'), 'utf8');

function element(id, doc) {
  const listeners = {};
  const classes = new Set();
  const el = {
    id,
    value: '',
    checked: false,
    disabled: false,
    textContent: '',
    style: { setProperty() {}, removeProperty() {} },
    dataset: {},
    children: [],
    classList: {
      add: (...c) => c.forEach(x => classes.add(x)),
      remove: (...c) => c.forEach(x => classes.delete(x)),
      contains: c => classes.has(c),
      toggle(c, on = !classes.has(c)) { on ? classes.add(c) : classes.delete(c); return on; },
    },
    addEventListener(type, fn) { (listeners[type] ||= []).push(fn); },
    removeEventListener(type, fn) { listeners[type] = (listeners[type] || []).filter(f => f !== fn); },
    dispatch(type, event = {}) { for (const fn of [...(listeners[type] || [])]) fn({ type, preventDefault() {}, target: el, ...event }); },
    // As in a browser, a disabled button gets no click.
    click() { if (!el.disabled) { el.focus(); el.dispatch('click'); } },
    appendChild() {},
    focus() { if (!el.disabled) doc.activeElement = el; },
    // The dialog the element sits in, if that dialog is closed.
    closest: () => null,
    setAttribute() {},
    querySelector: () => null,
    querySelectorAll: () => [],
  };
  return el;
}

// Each dialog's buttons, in page order.
const DIALOG_BUTTONS = {
  'modal-delete-confirm': ['#dc-yes', '#dc-no'],
  'modal-replace-confirm': ['#rc-yes', '#rc-no'],
  'modal-preflight': ['#pf-download', '#pf-continue', '#pf-cancel'],
  'modal-unknown-codec': ['#uc-continue', '#uc-cancel'],
};

// `replies` overrides what a backend command answers.
function loadApp({ replies = {}, codec = 'h264' } = {}) {
  const elements = new Map();
  const calls = [];
  const events = {};
  const doc = element('document');
  const get = selector => {
    if (!elements.has(selector)) {
      const el = element(selector.replace(/^#/, ''), doc);
      el.querySelectorAll = () => (DIALOG_BUTTONS[el.id] || []).map(get);
      elements.set(selector, el);
      for (const [dialog, buttons] of Object.entries(DIALOG_BUTTONS)) {
        if (buttons.includes(selector)) {
          el.closest = () => get('#' + dialog).classList.contains('visible') ? null : get('#' + dialog);
        }
      }
    }
    return elements.get(selector);
  };
  doc.querySelector = get;
  doc.querySelectorAll = selector => selector === '.modal-overlay.visible'
    ? [...elements.values()].filter(e => e.id.startsWith('modal-') && e.classList.contains('visible'))
    : [];
  doc.title = '';
  doc.body = element('body', doc);
  doc.activeElement = doc.body;
  doc.createElement = () => element('', doc);

  const queue = [{ fileName: 'holiday.mkv', status: 'Pending', videoCodec: codec }];
  const context = vm.createContext({
    console,
    document: doc,
    navigator: { clipboard: { readText: () => Promise.reject(new Error('NotAllowedError')) } },
    window: {
      addEventListener() {},
      __TAURI__: {
        core: {
          invoke: async (command, args) => {
            calls.push({ command, args });
            if (replies[command]) return replies[command](args);
            if (command === 'get_queue') return queue.map(item => ({ ...item }));
            if (command === 'preflight_check') return [];
            return null;
          },
        },
        event: { listen: (name, fn) => { events[name] = fn; }, emit() {} },
      },
    },
    setTimeout: () => 0,
    clearTimeout() {},
    requestAnimationFrame() {},
  });
  vm.runInContext(source, context);
  vm.runInContext('setupModalButtons(); setupBottomButtons(); listenTauriEvents();', context);
  // The queue table is not under test; the button states it refreshes are.
  context.renderQueue = () => context.updateBatchButtons();
  vm.runInContext(`encoderDetectionDone = true; queueData = ${JSON.stringify(queue)}; updateBatchButtons();`, context);

  const settle = () => new Promise(resolve => setImmediate(resolve));
  return {
    $: get,
    doc,
    settle,
    calls,
    run: code => vm.runInContext(code, context),
    commands: () => calls.map(c => c.command),
    startCalls: () => calls.filter(c => c.command === 'start_batch'),
    dialogOpen: () => get('#modal-delete-confirm').classList.contains('visible'),
    async click(selector) { get(selector).click(); await settle(); },
    async emit(name, payload) { await events[name]({ payload }); await settle(); },
    // The events a batch sends, in order.
    async finishBatch() {
      for (const name of ['batch-started', 'batch-finished', 'queue-sync-complete']) await this.emit(name, {});
    },
    async escape() { doc.dispatch('keydown', { key: 'Escape' }); await settle(); },
  };
}

describe('Delete source after encode', () => {
  it('asks before anything starts', async () => {
    const app = loadApp();
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    assert.equal(app.dialogOpen(), true);
    assert.deepEqual(app.commands(), []);
  });

  it('starts nothing when cancelled, and asks again next time', async () => {
    const app = loadApp();
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    await app.click('#dc-no');
    assert.equal(app.dialogOpen(), false);
    assert.deepEqual(app.commands(), []);
    await app.click('#btn-start');
    assert.equal(app.dialogOpen(), true);
    await app.click('#dc-yes');
    assert.equal(app.startCalls().length, 1);
  });

  it('starts nothing when dismissed with Escape', async () => {
    const app = loadApp();
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    app.doc.dispatch('keydown', { key: 'Escape' });
    await app.settle();
    assert.equal(app.dialogOpen(), false);
    assert.deepEqual(app.commands(), []);
  });

  it('puts keyboard focus on Cancel', async () => {
    const app = loadApp();
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    assert.equal(app.doc.activeElement, app.$('#dc-no'));
  });

  it('deletes sources once confirmed', async () => {
    const app = loadApp();
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    await app.click('#dc-yes');
    assert.equal(app.startCalls().length, 1);
    assert.equal(app.startCalls()[0].args.settings.deleteSource, true);
  });

  it('starts straight away when the box is not ticked', async () => {
    const app = loadApp();
    await app.click('#btn-start');
    assert.equal(app.dialogOpen(), false);
    assert.equal(app.startCalls()[0].args.settings.deleteSource, false);
  });

  it('asks before the next batch if ticked while one is running', async () => {
    const app = loadApp();
    await app.click('#btn-start');
    app.$('#chk-delete-source').checked = true;
    await app.finishBatch();
    assert.equal(app.dialogOpen(), true);
    assert.equal(app.startCalls().length, 1);
  });

  it('deletes nothing if ticked while the pre-flight check is running', async () => {
    const app = loadApp();
    app.$('#btn-start').click();
    app.$('#chk-delete-source').checked = true;
    await app.settle();
    assert.equal(app.startCalls()[0].args.settings.deleteSource, false);
  });

  it('tells a running batch when the box is unticked', async () => {
    const app = loadApp();
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    await app.click('#dc-yes');
    await app.emit('batch-started');
    app.$('#chk-delete-source').checked = false;
    app.$('#chk-delete-source').dispatch('change');
    await app.settle();
    const sent = app.calls.filter(c => c.command === 'set_delete_source');
    assert.deepEqual(sent.map(c => c.args.enabled), [false]);
  });

  it('does not ask again for files added to a confirmed batch', async () => {
    const app = loadApp();
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    await app.click('#dc-yes');
    await app.finishBatch();
    assert.equal(app.dialogOpen(), false);
    assert.equal(app.startCalls().length, 2);
  });
});

describe('Replace source confirmation', () => {
  const MODE = 'input[name="output-mode"]:checked';
  const replacing = options => {
    const app = loadApp(options);
    app.$(MODE).value = 'replace';
    return app;
  };
  const asking = app => app.$('#modal-replace-confirm').classList.contains('visible');

  it('asks before anything starts, naming the files', async () => {
    const app = replacing();
    await app.click('#btn-start');
    assert.equal(asking(app), true);
    assert.deepEqual(app.commands(), []);
    assert.equal(app.$('#modal-replace-title').textContent, 'Replace 1 source file?');
    assert.equal(app.$('#replace-confirm-files').textContent, 'holiday.mkv');
  });

  it('names files that are still being probed', async () => {
    const app = replacing();
    app.run("queueData.push({ fileName: 'late.mkv', status: 'probing' })");
    await app.click('#btn-start');
    assert.equal(app.$('#modal-replace-title').textContent, 'Replace 2 source files?');
    assert.equal(app.$('#replace-confirm-files').textContent, 'holiday.mkv\nlate.mkv');
  });

  it('puts keyboard focus on Cancel', async () => {
    const app = replacing();
    await app.click('#btn-start');
    assert.equal(app.doc.activeElement, app.$('#rc-no'));
  });

  for (const [how, cancel] of [['Cancel', app => app.click('#rc-no')], ['Escape', app => app.escape()]]) {
    it(`starts nothing on ${how}, even with "Don't ask again" ticked`, async () => {
      const app = replacing();
      await app.click('#btn-start');
      app.$('#rc-dont-ask').checked = true;
      await cancel(app);
      assert.equal(asking(app), false);
      assert.deepEqual(app.commands(), []);
      await app.click('#btn-start');
      assert.equal(asking(app), true);
    });
  }

  it('starts once confirmed, and asks again for the next batch', async () => {
    const app = replacing();
    await app.click('#btn-start');
    await app.click('#rc-yes');
    assert.equal(app.startCalls()[0].args.settings.outputMode, 'replace');
    await app.emit('batch-started');
    await app.emit('batch-finished', {});
    await app.click('#btn-start');
    assert.equal(asking(app), true);
    assert.equal(app.startCalls().length, 1);
  });

  it('does not ask again once told not to, and saves that', async () => {
    const app = replacing();
    app.run('setTimeout = fn => { fn(); return 0; };');
    await app.click('#btn-start');
    app.$('#rc-dont-ask').checked = true;
    await app.click('#rc-yes');
    const saved = app.calls.filter(c => c.command === 'save_config');
    assert.equal(saved.at(-1).args.config.skipReplaceConfirm, true);
    await app.emit('batch-started');
    await app.emit('batch-finished', {});
    await app.click('#btn-start');
    assert.equal(asking(app), false);
    assert.equal(app.startCalls().length, 2);
  });

  it('honours the saved choice after a restart', async () => {
    const app = loadApp({ replies: { get_config: () => Promise.resolve({ skipReplaceConfirm: true, outputMode: 'replace' }) } });
    app.doc.documentElement = { dataset: {} };
    // From ui-style.js and lib.js, which the page loads before app.js.
    app.run("normaliseUiStyle = s => s; applyUiStyle = () => {};");
    await app.run('loadConfig()');
    app.$(MODE).value = 'replace';
    await app.click('#btn-start');
    assert.equal(asking(app), false);
    assert.equal(app.startCalls().length, 1);
  });

  it('does not ask again for files added to a confirmed batch', async () => {
    const app = replacing();
    await app.click('#btn-start');
    await app.click('#rc-yes');
    await app.finishBatch();
    assert.equal(asking(app), false);
    assert.equal(app.startCalls().length, 2);
  });

  it('neither asks nor starts added files if Replace was picked during the batch', async () => {
    const app = loadApp();
    await app.click('#btn-start');
    app.$(MODE).value = 'replace';
    await app.finishBatch();
    assert.equal(asking(app), false);
    assert.equal(app.startCalls().length, 1);
    assert.equal(app.$('#btn-start').disabled, false);
    await app.click('#btn-start');
    assert.equal(asking(app), true);
  });

  it('starts nothing if Replace is picked while the pre-flight check is running', async () => {
    const app = loadApp();
    app.$('#btn-start').click();
    app.$(MODE).value = 'replace';
    await app.settle();
    assert.equal(app.startCalls().length, 0);
    assert.equal(app.$('#btn-start').disabled, false);
  });

  it('asks about replacing and then about deleting when both are set', async () => {
    const app = replacing();
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    assert.equal(app.dialogOpen(), false);
    await app.click('#rc-yes');
    assert.equal(app.dialogOpen(), true);
    assert.deepEqual(app.commands(), []);
  });
});

describe('One start at a time', () => {
  const warnings = () => [{ fileName: 'holiday.mkv', missingTool: 'MP4Box' }];
  const fail = () => Promise.reject(new Error('refused'));
  const startDisabled = app => app.$('#btn-start').disabled;

  it('holds Start from the click until the batch has started', async () => {
    const app = loadApp();
    await app.click('#btn-start');
    assert.equal(startDisabled(app), true);
    await app.click('#btn-start');
    assert.equal(app.startCalls().length, 1);
    await app.emit('batch-started');
    await app.emit('batch-finished', {});
    assert.equal(startDisabled(app), false);
  });

  it('ignores a second click during the pre-flight check', async () => {
    const held = [];
    const app = loadApp({ replies: { preflight_check: () => new Promise(r => held.push(r)) } });
    await app.click('#btn-start');
    await app.click('#btn-start');
    held.forEach(release => release([]));
    await app.settle();
    assert.equal(app.startCalls().length, 1);
  });

  it('keeps a second attempt from confirming deletion for the batch that is starting', async () => {
    let release;
    let checks = 0;
    const app = loadApp({ replies: {
      preflight_check: () => ++checks === 1 ? new Promise(r => { release = r; }) : warnings(),
    } });
    await app.click('#btn-start');
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    if (app.dialogOpen()) {
      await app.click('#dc-yes');
      await app.click('#pf-cancel');
    }
    release([]);
    await app.settle();
    await app.finishBatch();
    assert.equal(app.dialogOpen(), true);
    assert.deepEqual(app.startCalls().map(c => c.args.settings.deleteSource), [false]);
  });

  const exits = {
    'the delete dialog is cancelled': [{}, async app => {
      app.$('#chk-delete-source').checked = true;
      await app.click('#btn-start');
      await app.click('#dc-no');
    }],
    'the delete dialog is dismissed with Escape': [{}, async app => {
      app.$('#chk-delete-source').checked = true;
      await app.click('#btn-start');
      await app.escape();
    }],
    'the pre-flight dialog is cancelled': [{ replies: { preflight_check: warnings } }, async app => {
      await app.click('#btn-start');
      await app.click('#pf-cancel');
    }],
    'the pre-flight dialog is dismissed with Escape': [{ replies: { preflight_check: warnings } }, async app => {
      await app.click('#btn-start');
      await app.escape();
    }],
    'the MP4Box download fails': [{ replies: { preflight_check: warnings, download_mp4box: fail } }, async app => {
      await app.click('#btn-start');
      await app.click('#pf-download');
    }],
    'the unknown codec dialog is cancelled': [{ codec: 'odd' }, async app => {
      await app.click('#btn-start');
      await app.click('#uc-cancel');
    }],
    'the unknown codec dialog is dismissed with Escape': [{ codec: 'odd' }, async app => {
      await app.click('#btn-start');
      await app.escape();
    }],
    'the backend refuses the batch': [{ replies: { start_batch: fail } }, async app => {
      await app.click('#btn-start');
    }],
  };
  for (const [name, [options, leave]] of Object.entries(exits)) {
    it(`gives Start back when ${name}`, async () => {
      const app = loadApp(options);
      await leave(app);
      assert.equal(startDisabled(app), false);
      assert.equal(app.doc.activeElement, app.$('#btn-start'));
      const before = app.commands().length;
      app.$('#chk-delete-source').checked = false;
      await app.click('#btn-start');
      assert.ok(app.commands().length > before);
    });
  }

  it('keeps Start held while the unknown codec dialog is open and after Continue', async () => {
    const app = loadApp({ codec: 'odd' });
    await app.click('#btn-start');
    assert.equal(startDisabled(app), true);
    await app.click('#uc-continue');
    assert.equal(startDisabled(app), true);
    assert.equal(app.startCalls().length, 1);
  });

  it('moves focus from Start to Pause once the batch has started', async () => {
    const app = loadApp();
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    await app.click('#dc-yes');
    await app.emit('batch-started');
    assert.equal(app.doc.activeElement, app.$('#btn-pause'));
  });

  it('leaves focus where the user has since put it', async () => {
    const app = loadApp();
    await app.click('#btn-start');
    app.$('#txt-output-folder').focus();
    await app.emit('batch-started');
    assert.equal(app.doc.activeElement, app.$('#txt-output-folder'));
  });
});

describe('Ctrl+V in the queue', () => {
  const paste = async app => {
    app.run('setupClipboardPaste();');
    app.doc.dispatch('keydown', { key: 'v', ctrlKey: true });
    await app.settle();
  };
  // The webview refuses navigator.clipboard, so the app's own plugin reads it.
  const clipboard = text => ({
    'plugin:clipboard-manager|read_text': () => text,
    add_files_to_queue: () => ({ startIndex: 0, count: 0 }),
  });

  it('adds the file paths on the clipboard', async () => {
    const app = loadApp({ replies: clipboard('/media/a.mkv\n/media/b c.mp4\n') });
    await paste(app);
    const add = app.calls.find(c => c.command === 'add_files_to_queue');
    assert.deepEqual(Array.from(add.args.paths), ['/media/a.mkv', '/media/b c.mp4']);
  });

  it('works after a row checkbox or a radio button was clicked', async () => {
    for (const type of ['checkbox', 'radio']) {
      const app = loadApp({ replies: clipboard('/media/a.mkv') });
      app.doc.activeElement = { tagName: 'INPUT', type };
      await paste(app);
      assert.ok(app.commands().includes('add_files_to_queue'), type);
    }
  });

  it('leaves a text field its own paste', async () => {
    const app = loadApp({ replies: clipboard('/media/a.mkv') });
    app.doc.activeElement = { tagName: 'INPUT' };
    await paste(app);
    assert.deepEqual(app.commands(), []);
  });
});

describe('Encoder line', () => {
  const line = (items, compat = false) => {
    const app = loadApp();
    app.$('#chk-compat').checked = compat;
    app.run(`videoEncoders = [{ name: 'h264_vaapi', codecFamily: 'h264', isHardware: true }];
      queueData = ${JSON.stringify(items)};`);
    return app.run('encoderSummaryText()');
  };
  const h264 = pixFmt => ({ videoCodec: 'h264', pixFmt, status: 'Pending' });

  it('names software H.264 for a 10-bit H.264 file, which hardware would cut to 8-bit', () => {
    assert.equal(line([h264('yuv420p10le')]), 'Encoder: libx264 (SW), H.264');
    assert.equal(line([h264('yuv420p10le'), h264('yuv420p')]),
      'Encoder: libx264 (SW), H.264; h264_vaapi (HW), H.264');
    assert.equal(line([h264('yuv420p10le')], true), 'Encoder: h264_vaapi (HW), H.264');
  });

  it('counts semi-planar and grey sources as deep', () => {
    for (const pixFmt of ['p010le', 'p016le', 'p210le', 'gray10le', 'gray12be']) {
      assert.equal(line([h264(pixFmt)]), 'Encoder: libx264 (SW), H.264', pixFmt);
    }
    for (const pixFmt of ['nv12', 'gray', 'yuv420p', 'yuv410p']) {
      assert.equal(line([h264(pixFmt)]), 'Encoder: h264_vaapi (HW), H.264', pixFmt);
    }
  });
});

describe('Encoder line for AV1 sizes', () => {
  const av1 = (videoWidth, videoHeight) =>
    ({ videoCodec: 'av1', videoWidth, videoHeight, status: 'Pending' });
  // As the backend answers on AMD VCN 4.
  const replies = { encoder_writes_size: args => args.width === 1280 && args.height === 720 };

  async function line(items) {
    const app = loadApp({ replies });
    app.$('#chk-preserve-av1').checked = true;
    app.run(`videoEncoders = [{ name: 'av1_vaapi', codecFamily: 'av1', isHardware: true }];
      queueData = ${JSON.stringify(items)};`);
    app.run('encoderSummaryText()');
    await app.settle();
    return app.run('encoderSummaryText()');
  }

  it('names libsvtav1 for a size the hardware cannot write', async () => {
    assert.equal(await line([av1(1366, 768)]), 'Encoder: libsvtav1 (SW), AV1');
    assert.equal(await line([av1(1280, 720)]), 'Encoder: av1_vaapi (HW), AV1');
    assert.equal(await line([av1(1366, 768), av1(1280, 720)]),
      'Encoder: libsvtav1 (SW), AV1; av1_vaapi (HW), AV1');
  });
});

describe('Checking an output against its original', () => {
  it('names the step and shows how far it is', async () => {
    const app = loadApp();
    await app.emit('batch-started');
    await app.emit('check-progress', ["Checking the original's picture", 42]);
    assert.equal(app.$('#job-status').textContent, "Checking the original's picture");
    assert.equal(app.$('#job-progress-text').textContent, '42%');
    assert.equal(app.$('#progress-bar').style.width, '42%');
    assert.equal(app.$('#live-status').textContent, "Checking the original's picture");
  });
});

describe('Tauri plugins', () => {
  it('each one the page calls is loaded and granted', () => {
    const read = p => fs.readFileSync(path.join(__dirname, '../../src-tauri', p), 'utf8');
    const page = fs.readFileSync(path.join(__dirname, 'app.js'), 'utf8');
    const { permissions } = JSON.parse(read('capabilities/default.json'));
    const used = new Set([...page.matchAll(/plugin:([a-z-]+)\|/g)].map(m => m[1]));
    assert.ok(used.size > 0);
    for (const name of used) {
      assert.ok(read('src/lib.rs').includes(`tauri_plugin_${name.replaceAll('-', '_')}::init()`), name);
      assert.ok(permissions.some(p => p.startsWith(`${name}:`)), name);
    }
  });
});

describe('Graphics card choice', () => {
  const CARDS = [{ id: '0000:03:00.0', name: 'AMD Radeon RX 7900 XTX' }, { id: '0000:13:00.0', name: 'AMD Raphael' }];

  async function withCards({ devices = CARDS, note = null, saved = '', replies = {} } = {}) {
    const app = loadApp({ replies: { get_gpu_devices: () => ({ devices, note }), set_gpu_device: () => true, ...replies } });
    const options = [];
    app.$('#sel-gpu').appendChild = o => options.push(o);
    app.run(`gpuDevice = ${JSON.stringify(saved)}`);
    await app.run('loadGpuDevices()');
    return { app, options, select: app.$('#sel-gpu') };
  }

  async function choose(app, select, id) {
    select.value = id;
    select.dispatch('change');
    await app.settle();
  }

  it('lists Automatic first, then each card by name', async () => {
    const { app, options, select } = await withCards();
    assert.deepEqual(options.map(o => o.textContent), ['Automatic', 'AMD Radeon RX 7900 XTX', 'AMD Raphael']);
    assert.equal(select.value, '');
    assert.equal(app.$('#row-gpu').classList.contains('hidden'), false);
  });

  it('is hidden with one card and nothing chosen', async () => {
    const { app } = await withCards({ devices: CARDS.slice(0, 1) });
    assert.equal(app.$('#row-gpu').classList.contains('hidden'), true);
  });

  it('keeps a chosen card that is not there, and says so', async () => {
    const note = 'The chosen graphics card was not found, so HISTV chose one automatically.';
    const { app, options, select } = await withCards({ devices: CARDS.slice(0, 1), saved: '0000:41:00.0', note });
    assert.equal(select.value, '0000:41:00.0');
    assert.equal(options.at(-1).textContent, 'Chosen card (not found)');
    assert.equal(app.$('#row-gpu').classList.contains('hidden'), false);
    assert.equal(app.$('#gpu-note').textContent, note);
  });

  it('sends the choice, waits for detection before Start, and saves it', async () => {
    const { app, select } = await withCards();
    app.run('setTimeout = fn => { fn(); return 0; }');
    await choose(app, select, '0000:13:00.0');
    assert.equal(app.calls.find(c => c.command === 'set_gpu_device').args.device, '0000:13:00.0');
    assert.equal(app.calls.find(c => c.command === 'save_config').args.config.gpuDevice, '0000:13:00.0');
    assert.equal(app.$('#btn-start').disabled, true);
    await app.emit('encoder-detection-done', {});
    assert.equal(app.$('#btn-start').disabled, false);
  });

  it('goes back to the old card when the change is refused', async () => {
    const refused = 'The graphics card cannot change while files are encoding.';
    const { app, select } = await withCards({ replies: { set_gpu_device: () => Promise.reject(refused) } });
    await choose(app, select, '0000:13:00.0');
    assert.equal(select.value, '');
    assert.equal(app.$('#gpu-note').textContent, refused);
    assert.equal(app.$('#btn-start').disabled, false);
  });

  it('cannot be changed while a batch runs', async () => {
    const { app, select } = await withCards();
    await app.emit('batch-started', {});
    assert.equal(select.disabled, true);
  });
});

describe('Choosing what a conversion keeps', () => {
  const found = { colourFiles: 2, interlacedFiles: 0, interlacedCodec: '' };
  const asking = (questions = found) => {
    const app = loadApp({ replies: { encode_questions: () =>
      Promise.resolve(typeof questions === 'function' ? questions() : questions) } });
    app.$('#sel-full-colour').value = 'ask';
    app.$('#sel-interlaced').value = 'ask';
    let buttons = [];
    app.$('#choice-options').replaceChildren = (...rows) => { buttons = rows.map(r => r.children[0]); };
    app.doc.createElement = () => {
      const el = app.$(`#made-${Math.random()}`);
      el.append = (...c) => el.children.push(...c);
      return el;
    };
    return { app, choose: async n => { buttons[n].onclick(); await app.settle(); } };
  };
  const open = app => app.$('#modal-choice').classList.contains('visible');

  it('asks before starting and sends the answer with the batch', async () => {
    const { app, choose } = asking();
    await app.click('#btn-start');
    assert.equal(open(app), true);
    assert.equal(app.startCalls().length, 0);
    await choose(1);
    assert.equal(open(app), false);
    assert.equal(app.startCalls()[0].args.settings.fullColour, 'fast');
    assert.equal(app.$('#sel-full-colour').value, 'ask');
  });

  it('asks about files that would lose data and sends the answer', async () => {
    const { app, choose } = asking({ losses: [{ name: 'a.mkv', losses: ['transparency'] }] });
    app.$('#sel-data-loss').value = 'ask';
    await app.click('#btn-start');
    assert.equal(app.$('#choice-body').textContent, 'a.mkv: transparency');
    await choose(1);
    assert.equal(app.startCalls()[0].args.settings.dataLoss, 'keep');
  });

  const lossy = { losses: [{ name: 'a.mkv', path: '/v/a.mkv', losses: ['transparency'] }] };

  it('accepts a loss for the files it listed and no others', async () => {
    const { app, choose } = asking(lossy);
    app.$('#sel-data-loss').value = 'ask';
    await app.click('#btn-start');
    await choose(0);
    const sent = app.startCalls()[0].args.settings;
    assert.equal(sent.dataLoss, 'convert');
    assert.equal(JSON.stringify(sent.listedLosses), '{"/v/a.mkv":["transparency"]}');
  });

  it('accepts a remembered choice for every file', async () => {
    const { app, choose } = asking(lossy);
    app.$('#sel-data-loss').value = 'ask';
    await app.click('#btn-start');
    app.$('#choice-remember').checked = true;
    await choose(0);
    assert.equal(app.startCalls()[0].args.settings.listedLosses, null);
  });

  it('lists losses for the answers already given', async () => {
    const asked = [];
    const { app, choose } = asking(() => {
      asked.push(app.$('#sel-full-colour').value);
      return { colourFiles: 1, losses: lossy.losses };
    });
    app.$('#sel-data-loss').value = 'ask';
    await app.click('#btn-start');
    await choose(1);
    assert.equal(asked.length, 2);
  });

  it('asks about losses once the other answers are in', async () => {
    let asked = 0;
    const { app, choose } = asking(() => ++asked === 1
      ? { colourFiles: 1, lossesPending: true }
      : { colourFiles: 1, ...lossy });
    app.$('#sel-data-loss').value = 'ask';
    await app.click('#btn-start');
    await choose(0);
    assert.equal(app.$('#choice-body').textContent, 'a.mkv: transparency');
    await choose(1);
    assert.equal(app.startCalls()[0].args.settings.dataLoss, 'keep');
  });

  it('can be cancelled while the files are read', async () => {
    let finish;
    const { app } = asking(() => new Promise(resolve => { finish = resolve; }));
    await app.click('#btn-start');
    assert.equal(app.$('#btn-cancel-all').disabled, false);
    assert.equal(app.$('#job-status').textContent, 'Reading files');
    await app.click('#btn-cancel-all');
    assert.equal(app.commands().includes('cancel_questions'), true);
    finish({ cancelled: true });
    await app.settle();
    assert.equal(open(app), false);
    assert.equal(app.startCalls().length, 0);
    assert.equal(app.$('#btn-cancel-all').disabled, true);
  });

  it('remembers the choice when told not to show it again', async () => {
    const { app, choose } = asking();
    await app.click('#btn-start');
    app.$('#choice-remember').checked = true;
    await choose(0);
    assert.equal(app.$('#sel-full-colour').value, 'preserve');
  });

  it('starts nothing when cancelled', async () => {
    const { app } = asking();
    await app.click('#btn-start');
    app.$('#choice-cancel').onclick();
    await app.settle();
    assert.equal(open(app), false);
    assert.equal(app.startCalls().length, 0);
  });

  it('never asks when a running batch is carried on', async () => {
    const { app } = asking();
    await app.run('startBatch(true, true)');
    await app.settle();
    assert.equal(open(app), false);
    assert.equal(app.startCalls().length, 1);
  });
});
