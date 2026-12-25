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
    click() { el.dispatch('click'); },
    focus() { doc.activeElement = el; },
    setAttribute() {},
    querySelector: () => null,
    querySelectorAll: () => [],
  };
  return el;
}

// The delete dialog's buttons, in page order.
const DIALOG_BUTTONS = { 'modal-delete-confirm': ['#dc-yes', '#dc-no'] };

function loadApp() {
  const elements = new Map();
  const calls = [];
  const events = {};
  const doc = element('document');
  const get = selector => {
    if (!elements.has(selector)) {
      const el = element(selector.replace(/^#/, ''), doc);
      el.querySelectorAll = () => (DIALOG_BUTTONS[el.id] || []).map(get);
      elements.set(selector, el);
    }
    return elements.get(selector);
  };
  doc.querySelector = get;
  doc.querySelectorAll = selector => selector === '.modal-overlay.visible'
    ? [...elements.values()].filter(e => e.id.startsWith('modal-') && e.classList.contains('visible'))
    : [];
  doc.title = '';

  const queue = [{ fileName: 'holiday.mkv', status: 'Pending', videoCodec: 'h264' }];
  const context = vm.createContext({
    console,
    document: doc,
    window: {
      addEventListener() {},
      __TAURI__: {
        core: {
          invoke: async (command, args) => {
            calls.push({ command, args });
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
  // The queue table is not under test.
  context.renderQueue = () => {};
  vm.runInContext(`queueData = ${JSON.stringify(queue)};`, context);

  const settle = () => new Promise(resolve => setImmediate(resolve));
  return {
    $: get,
    doc,
    settle,
    commands: () => calls.map(c => c.command),
    startCalls: () => calls.filter(c => c.command === 'start_batch'),
    dialogOpen: () => get('#modal-delete-confirm').classList.contains('visible'),
    async click(selector) { get(selector).click(); await settle(); },
    async emit(name) { await events[name]({}); await settle(); },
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
    await app.emit('queue-sync-complete');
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

  it('does not ask again for files added to a confirmed batch', async () => {
    const app = loadApp();
    app.$('#chk-delete-source').checked = true;
    await app.click('#btn-start');
    await app.click('#dc-yes');
    await app.emit('queue-sync-complete');
    assert.equal(app.dialogOpen(), false);
    assert.equal(app.startCalls().length, 2);
  });
});
