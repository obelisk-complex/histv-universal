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
    append(...c) { el.children.push(...c); },
    replaceChildren(...c) { el.children = c; el.textContent = c.map(x => x.textContent).join(''); },
    focus() { if (!el.disabled && el.style.display !== 'none') doc.activeElement = el; },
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
  'modal-start-notice': ['#sn-ok'],
  'modal-unclean': ['#uq-always', '#uq-keep', '#uq-copy', '#uq-transcode', '#uq-cancel'],
  'modal-ffmpeg-missing': ['#ffmpeg-dl-yes', '#ffmpeg-dl-no'],
};

// `replies` overrides what a backend command answers.
function loadApp({ replies = {}, codec = 'h264', listening = () => {} } = {}) {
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
    window: {
      addEventListener() {},
      __TAURI__: {
        core: {
          invoke: async (command, args) => {
            calls.push({ command, args });
            if (replies[command]) return replies[command]();
            if (command === 'get_queue') return queue.map(item => ({ ...item }));
            if (command === 'preflight_check') return [];
            return null;
          },
        },
        event: { listen: (name, fn) => { events[name] = fn; return listening(name); }, emit() {} },
      },
    },
    setTimeout: () => 0,
    clearTimeout() {},
    requestAnimationFrame() {},
  });
  vm.runInContext(source, context);
  vm.runInContext('setupModalButtons(); setupBottomButtons(); setupClipboardPaste(); listenTauriEvents();', context);
  // The queue table is not under test; the button states it refreshes are.
  context.renderQueue = () => context.updateBatchButtons();
  vm.runInContext(`encoderDetectionDone = true; queueData = ${JSON.stringify(queue)}; updateBatchButtons();`, context);

  const settle = () => new Promise(resolve => setImmediate(resolve));
  return {
    $: get,
    doc,
    settle,
    run: code => vm.runInContext(code, context),
    commands: () => calls.map(c => c.command),
    calls,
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

describe('Overwrite prompt', () => {
  it('puts keyboard focus on the button that keeps the existing file', async () => {
    const app = loadApp();
    await app.emit('overwrite-prompt', 'holiday.mkv');
    assert.equal(app.doc.activeElement, app.$('#ow-no'));
  });
});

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

  it('puts keyboard focus in the pre-flight dialog when no tool is missing', async () => {
    const warnings = () => [{ fileName: 'holiday.mkv', missingTool: null }];
    const app = loadApp({ replies: { preflight_check: warnings } });
    await app.click('#btn-start');
    assert.equal(app.doc.activeElement, app.$('#pf-continue'));
  });

  it('starts straight away when the box is not ticked', async () => {
    const app = loadApp();
    await app.click('#btn-start');
    assert.equal(app.dialogOpen(), false);
    assert.equal(app.startCalls()[0].args.settings.deleteSource, false);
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

describe('Files that do not copy cleanly', () => {
  const MODE = 'input[name="output-mode"]:checked';
  const found = () => Promise.resolve([
    { fileName: 'film.avi', fault: 'Frames play out of order in a copy' },
    { fileName: 'holiday.mp4', fault: '1.2 s of trimmed footage plays in a copy' },
  ]);
  // Delete source ticked and confirmed, then the dialog.
  const atDialog = async (options = {}) => {
    const app = loadApp({ ...options, replies: { unclean_copies: found, ...options.replies } });
    app.run('setTimeout = fn => { fn(); return 0; };');
    app.$('#sel-unclean').value = 'ask';
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    await app.click('#dc-yes');
    return app;
  };
  const asking = app => app.$('#modal-unclean').classList.contains('visible');
  const sent = app => app.startCalls().map(c => c.args.settings.uncleanCopies);
  const saved = app => app.calls.filter(c => c.command === 'save_config').map(c => c.args.config.uncleanCopies);

  it('lists each file with its fault in one dialog before anything starts', async () => {
    const app = await atDialog();
    assert.equal(asking(app), true);
    assert.equal(app.$('#modal-unclean-title').textContent, '2 files do not copy cleanly');
    assert.equal(app.$('#unclean-files').textContent,
      'film.avi: Frames play out of order in a copyholiday.mp4: 1.2 s of trimmed footage plays in a copy');
    assert.equal(app.startCalls().length, 0);
  });

  it('says "1 file does" for one', async () => {
    const one = () => Promise.resolve([{ fileName: 'film.avi', fault: 'Frames play out of order in a copy' }]);
    const app = await atDialog({ replies: { unclean_copies: one } });
    assert.equal(app.$('#modal-unclean-title').textContent, '1 file does not copy cleanly');
  });

  it('puts keyboard focus on the button that keeps the originals', async () => {
    const app = await atDialog();
    assert.equal(app.doc.activeElement, app.$('#uq-keep'));
  });

  it('keeps Tab inside the dialog', async () => {
    const app = await atDialog();
    app.$('#uq-cancel').focus();
    app.$('#modal-unclean').dispatch('keydown', { key: 'Tab' });
    assert.equal(app.doc.activeElement, app.$('#uq-always'));
    app.$('#modal-unclean').dispatch('keydown', { key: 'Tab', shiftKey: true });
    assert.equal(app.doc.activeElement, app.$('#uq-cancel'));
  });

  for (const [how, cancel] of [['Cancel', app => app.click('#uq-cancel')], ['Escape', app => app.escape()]]) {
    it(`starts nothing on ${how}, even with "Always do this" ticked, and asks again`, async () => {
      const app = await atDialog();
      app.$('#uq-always').checked = true;
      await cancel(app);
      assert.equal(asking(app), false);
      assert.equal(app.startCalls().length, 0);
      assert.equal(app.$('#btn-start').disabled, false);
      assert.equal(app.$('#sel-unclean').value, 'ask');
      await app.click('#btn-start');
      await app.click('#dc-yes');
      assert.equal(asking(app), true);
      assert.equal(app.$('#uq-always').checked, false);
    });
  }

  for (const [button, choice] of [['#uq-keep', 'keep'], ['#uq-copy', 'copy'], ['#uq-transcode', 'transcode']]) {
    it(`starts with "${choice}" and saves nothing`, async () => {
      const app = await atDialog();
      await app.click(button);
      assert.deepEqual(sent(app), [choice]);
      assert.equal(app.$('#sel-unclean').value, 'ask');
      assert.equal(saved(app).includes(choice), false);
    });

    it(`saves "${choice}" with "Always do this", and does not ask again`, async () => {
      const app = await atDialog();
      app.$('#uq-always').checked = true;
      await app.click(button);
      assert.equal(app.$('#sel-unclean').value, choice);
      assert.equal(saved(app).at(-1), choice);
      await app.emit('batch-started');
      await app.emit('batch-finished', {});
      await app.click('#btn-start');
      await app.click('#dc-yes');
      assert.equal(asking(app), false);
      assert.deepEqual(sent(app), [choice, choice]);
    });
  }

  it('gives files added to the batch the same answer', async () => {
    const app = await atDialog();
    await app.click('#uq-copy');
    await app.finishBatch();
    assert.equal(asking(app), false);
    assert.deepEqual(sent(app), ['copy', 'copy']);
  });

  const film = { fileName: 'film.avi', status: 'Pending', videoCodec: 'h264' };
  const clean = { fileName: 'new.mkv', status: 'Pending', videoCodec: 'h264' };
  const fault = { fileName: 'film.avi', fault: 'Frames play out of order in a copy' };
  // A batch with nothing to ask about, during which `added` join the queue.
  const addedDuring = async (added, options = {}) => {
    let queue = added;
    let looks = 0;
    const app = await atDialog({ replies: {
      get_queue: () => Promise.resolve(queue.map(item => ({ ...item }))),
      unclean_copies: () => Promise.resolve(looks++ && queue.includes(film) ? [fault] : []),
      ...options.replies,
    } });
    app.leaveQueued = files => { queue = files; };
    app.run('var logged = []; appendLog = m => logged.push(m);');
    await app.finishBatch();
    return app;
  };
  const held = app => app.startCalls().map(c => !!c.args.settings.holdUnanswered);
  const did = (app, command) => app.commands().filter(c => c === command).length;
  const logged = app => app.run('logged.join("\\n")');

  it('starts nothing before Start has its answer', async () => {
    const app = await atDialog();
    await app.emit('toast', 'x');
    assert.equal(did(app, 'start_batch'), 0);
  });

  it('starts added files without a fault and leaves the rest queued, saying why', async () => {
    const app = await addedDuring([film, clean]);
    assert.equal(asking(app), false);
    assert.deepEqual(held(app), [false, true]);
    app.leaveQueued([film]);
    await app.finishBatch();
    assert.equal(asking(app), false);
    assert.equal(app.startCalls().length, 2);
    assert.match(logged(app),
      /film\.avi: Not converted, frames play out of order in a copy \(press Start to choose\)/);
  });

  it('asks about a file left queued at the next Start, before anything runs', async () => {
    const app = await addedDuring([film]);
    await app.click('#btn-start');
    await app.click('#dc-yes');
    assert.equal(asking(app), true);
    assert.equal(app.startCalls().length, 1);
  });

  it('holds back a file added while Start was asking nothing', async () => {
    let answer;
    const app = await atDialog({ replies: {
      unclean_copies: () => new Promise(resolve => { answer = resolve; }),
      add_files_to_queue: () => Promise.resolve({ startIndex: 1, count: 0 }),
    } });
    await app.run("addFilesToQueue(['/late.avi'])");
    answer([]);
    await app.settle();
    assert.deepEqual(held(app), [true]);
  });

  const afterwards = async app => {
    await app.emit('toast', 'Done: 1  Failed: 0  Skipped: 0');
    await app.emit('post-batch', { action: 'Sleep', countdown: 0 });
  };

  it('notifies and runs the post-batch action when only files with a fault are left', async () => {
    const app = await addedDuring([film]);
    await afterwards(app);
    assert.equal(did(app, 'plugin:notification|notify'), 1);
    assert.equal(did(app, 'execute_post_batch_action'), 1);
  });

  it('leaves the post-batch action to the batch that added files start', async () => {
    let answer;
    let looks = 0;
    const app = await addedDuring([clean], { replies: {
      unclean_copies: () => looks++ ? new Promise(resolve => { answer = resolve; }) : Promise.resolve([]),
    } });
    await afterwards(app);
    assert.equal(did(app, 'execute_post_batch_action'), 0);
    answer([]);
    await app.settle();
    await app.emit('batch-started');
    assert.equal(app.startCalls().length, 2);
    assert.equal(did(app, 'execute_post_batch_action'), 0);
  });

  it('holds back a folder still being read when Start is pressed', async () => {
    const app = loadApp({ replies: { add_files_to_queue: () => new Promise(() => {}) } });
    app.run("addFilesToQueue(['/folder'])");
    await app.click('#btn-start');
    assert.deepEqual(held(app), [true]);
  });

  it('forgets the answer at the next Start', async () => {
    const app = await atDialog();
    await app.click('#uq-copy');
    await app.emit('batch-started');
    await app.emit('batch-finished', {});
    await app.click('#btn-start');
    await app.click('#dc-yes');
    assert.equal(asking(app), true);
  });

  it('asks in Replace mode', async () => {
    const app = loadApp({ replies: { unclean_copies: found } });
    app.$(MODE).value = 'replace';
    app.$('#sel-unclean').value = 'ask';
    await app.click('#btn-start');
    await app.click('#rc-yes');
    assert.equal(asking(app), true);
  });

  it('does not look when nothing would be removed', async () => {
    const app = loadApp({ replies: { unclean_copies: found } });
    app.$('#sel-unclean').value = 'ask';
    await app.click('#btn-start');
    assert.equal(asking(app), false);
    assert.equal(app.commands().includes('unclean_copies'), false);
    assert.equal(app.startCalls().length, 1);
  });

  // The backend keeps those originals and logs why.
  it('says so to the backend when the files could not be looked at', async () => {
    const broken = () => Promise.reject(new Error('no ffprobe'));
    const app = await atDialog({ replies: { unclean_copies: broken } });
    assert.deepEqual(sent(app), ['unchecked']);
    await app.finishBatch();
    assert.deepEqual(sent(app), ['unchecked', 'ask']);
  });

  it('shows the saved setting and saves a change to it', async () => {
    const app = loadApp({ replies: { get_config: () => Promise.resolve({ uncleanCopies: 'keep' }) } });
    await app.run('loadConfig()');
    assert.equal(app.$('#sel-unclean').value, 'keep');
    app.run('setTimeout = fn => { fn(); return 0; };');
    app.$('#sel-unclean').value = 'ask';
    app.$('#sel-unclean').dispatch('change');
    await app.settle();
    assert.equal(saved(app).at(-1), 'ask');
  });

  it('asks by default', async () => {
    const app = loadApp({ replies: { get_config: () => Promise.resolve({}) } });
    await app.run('loadConfig()');
    assert.equal(app.$('#sel-unclean').value, 'ask');
  });
});

describe('Added files that need an answer', () => {
  const file = (fileName, videoCodec = 'h264') =>
    ({ fileName, fullPath: '/v/' + fileName, status: 'Pending', videoCodec });
  const odd = file('odd.mkv', 'odd');
  const clean = file('new.mkv');
  const cut = file('cut.mp4');
  const fault = { fileName: 'cut.mp4', fullPath: '/v/cut.mp4', fault: 'Frames play out of order in a copy' };
  // Start, then `added` join the queue and the batch ends.
  const addedDuring = async (added, { during = () => {}, faults = [] } = {}) => {
    let queue = added;
    let looks = 0;
    const app = loadApp({ replies: {
      get_queue: () => Promise.resolve(queue.map(item => ({ ...item }))),
      // Nothing to ask about when Start was pressed.
      unclean_copies: () => Promise.resolve(looks++ ? faults : []),
    } });
    app.run('setTimeout = fn => { fn(); return 0; }; var logged = []; appendLog = m => logged.push(m);');
    app.$('#sel-unclean').value = 'ask';
    // Only a batch that removes originals looks for copy faults.
    app.$('#chk-delete-source').checked = faults.length > 0;
    await app.click('#btn-start');
    if (faults.length) await app.click('#dc-yes');
    app.leaveQueued = files => { queue = files; };
    during(app);
    await app.finishBatch();
    return app;
  };
  const logged = app => app.run('logged.join("\\n")');
  const open = (app, id) => app.$(id).classList.contains('visible');
  const postBatch = async app => {
    await app.emit('post-batch', { action: 'Sleep', countdown: 0 });
    return app.commands().filter(c => c === 'execute_post_batch_action').length;
  };
  const NOT_DELETING = /Not started: Delete source needs confirming \(press Start\)/;
  const UNKNOWN = /odd\.mkv: Not converted, video codec unknown \(press Start to confirm\)/;
  const tick = app => { app.$('#chk-delete-source').checked = true; };

  it('does not ask to delete sources ticked during the batch', async () => {
    const app = await addedDuring([clean], { during: tick });
    assert.equal(app.dialogOpen(), false);
    assert.equal(app.startCalls().length, 1);
    assert.match(logged(app), NOT_DELETING);
    assert.equal(app.$('#btn-start').disabled, false);
    assert.equal(await postBatch(app), 1);
    await app.click('#btn-start');
    assert.equal(app.dialogOpen(), true);
    assert.equal(app.startCalls().length, 1);
  });

  it('does not ask about an added file\'s unknown codec', async () => {
    const app = await addedDuring([odd]);
    assert.equal(open(app, '#modal-unknown-codec'), false);
    assert.equal(app.startCalls().length, 1);
    assert.match(logged(app), UNKNOWN);
    assert.equal(await postBatch(app), 1);
    await app.click('#btn-start');
    assert.equal(open(app, '#modal-unknown-codec'), true);
    assert.equal(app.startCalls().length, 1);
  });

  it('starts only the added files that need no answer', async () => {
    const app = await addedDuring([odd, clean]);
    assert.equal(open(app, '#modal-unknown-codec'), false);
    assert.equal(app.startCalls().length, 2);
    const { settings } = app.startCalls()[1].args;
    assert.deepEqual([settings.holdUnanswered, settings.only], [true, ['/v/new.mkv']]);
    app.leaveQueued([odd]);
    await app.finishBatch();
    assert.equal(app.startCalls().length, 2);
    assert.match(logged(app), UNKNOWN);
  });

  it('starts nothing when each added file has one question or the other', async () => {
    const app = await addedDuring([odd, cut], { faults: [fault] });
    assert.equal(app.startCalls().length, 1);
    assert.match(logged(app), UNKNOWN);
    assert.match(logged(app), /cut\.mp4: Not converted, frames play out of order in a copy/);
    assert.doesNotMatch(logged(app), /ERROR/);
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
    assert.equal(app.dialogOpen(), false);
    await app.click('#btn-start');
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

  it('adds files copied in a file manager, which offers them as URIs', async () => {
    const uris = 'file:///media/my%20clip%20%C3%A9.mkv\nfile://localhost/media/100%25.mp4';
    for (const text of [uris, 'x-special/nautilus-clipboard\ncopy\n' + uris + '\n']) {
      const app = loadApp({ replies: clipboard(text) });
      await paste(app);
      const add = app.calls.find(c => c.command === 'add_files_to_queue');
      assert.deepEqual(Array.from(add.args.paths), ['/media/my clip é.mkv', '/media/100%.mp4'], text);
    }
  });

  it('still adds them while a checkbox or radio button has focus', async () => {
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

describe('Start-up', () => {
  it('asks for the buffered log lines only once it can hear them', async () => {
    let heard;
    const app = loadApp({
      listening: name => name === 'log' ? new Promise(resolve => { heard = resolve; }) : undefined,
    });
    app.run(`loadConfig = loadThemes = setupSplitter = setupQueueButtons = setupSettingsListeners =
      setupProfiles = setupBottomPanel = setupLogFilters = setupContextMenu = setupDragAndDrop =
      setupClipboardPaste = setupKeyboardShortcuts = setupDragReorder = setupColumnResize =
      setupTooltips = setupModalButtons = setupBottomButtons = () => {};`);
    app.doc.dispatch('DOMContentLoaded');
    await app.settle();
    assert.equal(app.commands().includes('attach_log_listener'), false);
    heard();
    await app.settle();
    assert.equal(app.commands().includes('attach_log_listener'), true);
  });
});

describe('The notice before converting', () => {
  const open = app => app.$('#modal-start-notice').classList.contains('visible');
  const dismissed = app => app.calls.filter(c => c.command === 'save_config')
    .map(c => c.args.config.startNoticeDismissed);
  const started = async (saved = {}, replies = {}) => {
    const app = loadApp({ replies: { get_config: () => Promise.resolve(saved), ...replies } });
    await app.run('loadConfig()');
    return app;
  };
  const detected = async (saved) => {
    const app = await started(saved);
    await app.emit('encoder-detection-done');
    return app;
  };
  // The page's own start-up, without the parts that need a real page.
  const boot = async (replies) => {
    const app = loadApp({ replies });
    app.run(`loadThemes = setupSplitter = setupQueueButtons = setupSettingsListeners =
      setupProfiles = setupBottomPanel = setupLogFilters = setupContextMenu = setupDragAndDrop =
      setupClipboardPaste = setupKeyboardShortcuts = setupDragReorder = setupColumnResize =
      setupTooltips = setupModalButtons = setupBottomButtons = listenTauriEvents = () => {};`);
    app.doc.dispatch('DOMContentLoaded');
    await app.settle();
    return app;
  };

  it('is shown at start-up, with OK focused', async () => {
    const app = await detected({});
    assert.equal(open(app), true);
    assert.equal(app.doc.activeElement, app.$('#sn-ok'));
  });

  it('is shown when the encoders were detected before the page was ready', async () => {
    const app = await boot({ get_encoder_detection_status: () => Promise.resolve(true) });
    assert.equal(open(app), true);
  });

  it('is not shown once dismissed for good', async () => {
    assert.equal(open(await detected({ startNoticeDismissed: true })), false);
  });

  it('is dismissed for good, at once, by OK with the box ticked', async () => {
    const app = await detected({});
    app.$('#sn-dont-show').checked = true;
    await app.click('#sn-ok');
    assert.equal(open(app), false);
    assert.deepEqual(dismissed(app), [true]);
  });

  it('comes back next time after OK with the box clear', async () => {
    const app = await detected({});
    await app.click('#sn-ok');
    assert.equal(open(app), false);
    assert.equal(dismissed(app).includes(true), false);
  });

  it('comes back next time after Escape, ticked or not', async () => {
    const app = await detected({});
    app.$('#sn-dont-show').checked = true;
    await app.escape();
    assert.equal(open(app), false);
    assert.equal(dismissed(app).includes(true), false);
  });

  it('is shown once per run', async () => {
    const app = await detected({});
    await app.click('#sn-ok');
    await app.emit('encoder-detection-done');
    assert.equal(open(app), false);
  });

  it('waits for the missing ffmpeg dialog to close', async () => {
    const app = await boot({
      get_encoder_detection_status: () => Promise.resolve(false),
      get_ffmpeg_missing_status: () => Promise.resolve(true),
    });
    assert.equal(app.$('#modal-ffmpeg-missing').classList.contains('visible'), true);
    assert.equal(open(app), false);
    app.$('#ffmpeg-dl-no').onclick();
    assert.equal(open(app), true);
  });

  it('waits for it too when ffmpeg is found missing later', async () => {
    const app = await started();
    await app.emit('ffmpeg-missing');
    assert.equal(open(app), false);
    app.$('#ffmpeg-dl-no').onclick();
    assert.equal(open(app), true);
  });
});

// What an element built from others reads as.
const read = el => el.children.length ? el.children.map(read).join(' ') : el.textContent;

describe('Status bar', () => {
  it('keeps the count apart from a file name that may be cut', async () => {
    const app = loadApp();
    await app.emit('check-progress', ['Reading a very long name.mkv (2 of 16)', 50]);
    assert.deepEqual(app.$('#job-status').children.map(c => c.textContent),
      ['Reading a very long name.mkv', ' (2 of 16)']);
  });
});

describe('Settings at start-up', () => {
  const compatAfter = (firstRun) => {
    const app = loadApp();
    app.$('#chk-compat').checked = true;
    app.run(`setupProfiles(${firstRun})`);
    return app.$('#chk-compat').checked;
  };

  it('keeps saved settings when no profile has been chosen', () => {
    assert.equal(compatAfter(false), true);
  });

  it('applies the default profile on a first run', () => {
    assert.equal(compatAfter(true), false);
  });
});

describe('What a conversion drops', () => {
  const sent = async (saved) => {
    const app = loadApp({ replies: { get_config: () => Promise.resolve(saved) } });
    await app.run('loadConfig()');
    await app.click('#btn-start');
    return { app, settings: app.startCalls()[0]?.args.settings };
  };

  it('starts the batch without asking', async () => {
    const { app, settings } = await sent({});
    assert.equal(app.startCalls().length, 1);
    assert.equal(app.commands().includes('encode_questions'), false);
    assert.equal(settings.fullColour, 'fast');
    assert.equal(settings.interlaced, 'h264');
    assert.equal('dataLoss' in settings, false);
  });

  it('reads a saved "ask" as the default', async () => {
    const { settings } = await sent({ fullColour: 'ask', interlaced: 'ask', dataLoss: 'ask' });
    assert.equal(settings.fullColour, 'fast');
    assert.equal(settings.interlaced, 'h264');
  });

  it('keeps a saved choice', async () => {
    const { settings } = await sent({ fullColour: 'preserve', interlaced: 'skip' });
    assert.equal(settings.fullColour, 'preserve');
    assert.equal(settings.interlaced, 'skip');
  });
});

describe('Rows while a batch is starting', () => {
  // Start pressed, and the backend still looking at the files.
  const starting = async () => {
    const app = loadApp();
    app.run('setupQueueButtons(); setupKeyboardShortcuts(); setupContextMenu(); setupDragReorder();');
    app.run("queueData.push({ fileName: 'b.mkv', status: 'Pending', videoCodec: 'h264' });");
    await app.click('#btn-start');
    app.run('selectedRows.add(0);');
    return app;
  };
  const edits = app => app.commands().filter(c => /^(move_queue_item|remove_queue_items|clear_)/.test(c));

  for (const button of ['#btn-clear-all', '#ctx-remove-selected', '#ctx-clear-completed', '#ctx-clear-all']) {
    it(`are not changed by ${button}`, async () => {
      const app = await starting();
      await app.click(button);
      assert.deepEqual(edits(app), []);
    });
  }

  it('are not removed by the Delete key', async () => {
    const app = await starting();
    app.doc.dispatch('keydown', { key: 'Delete' });
    await app.settle();
    assert.deepEqual(edits(app), []);
  });

  const row = top => {
    const el = element('', {});
    el.getBoundingClientRect = () => ({ top, bottom: top + 10, height: 10 });
    return el;
  };
  const drag = async (app, between = () => {}) => {
    app.$('#queue-body').children = [row(0), row(10)];
    const tr = { dataset: { index: '0' } };
    app.$('#queue-body').dispatch('mousedown', { button: 0, clientY: 5, target: { closest: () => tr } });
    app.doc.dispatch('mousemove', { clientY: 18 });
    between();
    app.doc.dispatch('mouseup', {});
    await app.settle();
  };

  it('are not moved by a drag', async () => {
    const app = await starting();
    await drag(app);
    assert.deepEqual(edits(app), []);
  });

  it('are not moved by a drag that began before Start', async () => {
    const app = loadApp();
    app.run('setupDragReorder();');
    app.run("queueData.push({ fileName: 'b.mkv', status: 'Pending', videoCodec: 'h264' });");
    await drag(app, () => app.run('setStartPending(true)'));
    assert.deepEqual(edits(app), []);
  });

  it('can be moved when nothing is starting', async () => {
    const app = loadApp();
    app.run('setupDragReorder();');
    app.run("queueData.push({ fileName: 'b.mkv', status: 'Pending', videoCodec: 'h264' });");
    await drag(app);
    assert.deepEqual(edits(app), ['move_queue_item']);
  });
});

describe('Auto-clear of completed files', () => {
  it('waits until the statuses are written back to the queue', async () => {
    const app = loadApp();
    app.$('#chk-auto-clear').checked = true;
    await app.emit('batch-started');
    await app.emit('batch-finished', {});
    assert.ok(!app.commands().includes('clear_completed'));
    await app.emit('queue-sync-complete');
    assert.equal(app.commands().filter(c => c === 'clear_completed').length, 1);
  });
});
