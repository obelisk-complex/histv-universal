const { describe, it } = require('node:test');
const assert = require('node:assert/strict');
const {
  formatBytes,
  formatDuration,
  formatEta,
  computeTargetBitrateLabel,
  computeEstimatedSize,
  formatEstimatedSize,
  statusLabel,
  encoderSummaryText,
  choiceDialogs,
} = require('./lib.js');

// ── formatBytes ────────────────────────────────────────────────

describe('formatBytes', () => {
  it('returns dash for zero', () => {
    assert.equal(formatBytes(0), '-');
  });

  it('returns dash for negative', () => {
    assert.equal(formatBytes(-100), '-');
  });

  it('returns dash for null/undefined', () => {
    assert.equal(formatBytes(null), '-');
    assert.equal(formatBytes(undefined), '-');
  });

  it('formats MB range', () => {
    assert.equal(formatBytes(1500000), '1.5 MB');
    assert.equal(formatBytes(999999999), '1000.0 MB');
  });

  it('formats GB range', () => {
    assert.equal(formatBytes(1000000000), '1.00 GB');
    assert.equal(formatBytes(2500000000), '2.50 GB');
  });

  it('formats small values in MB', () => {
    assert.equal(formatBytes(500000), '0.5 MB');
  });
});

// ── formatDuration ─────────────────────────────────────────────

describe('formatDuration', () => {
  it('formats seconds only', () => {
    assert.equal(formatDuration(45), '0:45');
  });

  it('formats minutes and seconds', () => {
    assert.equal(formatDuration(125), '2:05');
  });

  it('formats hours', () => {
    assert.equal(formatDuration(3661), '1:01:01');
  });

  it('zero-pads correctly', () => {
    assert.equal(formatDuration(3600), '1:00:00');
    assert.equal(formatDuration(60), '1:00');
  });

  it('handles zero', () => {
    assert.equal(formatDuration(0), '0:00');
  });
});

// ── formatEta ──────────────────────────────────────────────────

describe('formatEta', () => {
  it('returns empty for negative', () => {
    assert.equal(formatEta(-1), '');
  });

  it('returns empty for Infinity', () => {
    assert.equal(formatEta(Infinity), '');
  });

  it('returns empty for NaN', () => {
    assert.equal(formatEta(NaN), '');
  });

  it('formats seconds', () => {
    assert.equal(formatEta(30), '30s');
    assert.equal(formatEta(59), '59s');
  });

  it('formats minutes', () => {
    assert.equal(formatEta(120), '2m 00s');
    assert.equal(formatEta(90), '1m 30s');
  });

  it('formats hours', () => {
    assert.equal(formatEta(3600), '1h 00m');
    assert.equal(formatEta(3661), '1h 01m');
  });
});

// ── computeTargetBitrateLabel ──────────────────────────────────

describe('Compatibility mode rows', () => {
  const settings = {
    compat: true, target: 4, peakMultiplier: 1.5, targetCodecFamily: 'h264',
    rcMode: 'QP', qpI: 20, qpP: 22, crf: 20,
  };
  const row = (videoCodec, pixFmt, isHdr = false) => ({
    videoCodec, pixFmt, isHdr, videoBitrateMbps: 3, sourceBytes: 1000, durationSecs: 8,
  });

  it('says what will be re-encoded', () => {
    for (const item of [
      row('hevc', 'yuv420p'), row('av1', 'yuv420p'), row('mpeg4', 'yuv420p'),
      row('h264', 'yuv420p10le'), row('h264', 'yuv422p'), row('h264', 'yuv420p', true),
    ]) {
      const what = `${item.videoCodec} ${item.pixFmt} hdr ${item.isHdr}`;
      assert.equal(computeTargetBitrateLabel(item, settings), 'CQP (20/22)', what);
      assert.equal(computeEstimatedSize(item, settings).approx, true, what);
    }
  });

  it('says Copy for 8-bit 4:2:0 H.264', () => {
    for (const pixFmt of ['yuv420p', 'yuvj420p']) {
      assert.equal(computeTargetBitrateLabel(row('h264', pixFmt), settings), 'Copy');
    }
  });
});

describe('computeTargetBitrateLabel', () => {
  const baseSettings = {
    target: 4,
    peakMultiplier: 1.5,
    targetCodecFamily: 'hevc',
    rcMode: 'QP',
    qpI: 20,
    qpP: 22,
    crf: 20,
  };

  it('returns Copy for same codec below threshold', () => {
    const item = { videoBitrateMbps: 3.0, videoCodec: 'hevc' };
    assert.equal(computeTargetBitrateLabel(item, baseSettings), 'Copy');
  });

  it('returns VBR for above threshold', () => {
    const item = { videoBitrateMbps: 10.0, videoCodec: 'hevc' };
    const label = computeTargetBitrateLabel(item, baseSettings);
    assert.match(label, /VBR/);
    assert.match(label, /4\/6Mbps/);
  });

  it('returns CQP for zero bitrate in QP mode', () => {
    const item = { videoBitrateMbps: 0, videoCodec: 'hevc' };
    assert.equal(computeTargetBitrateLabel(item, baseSettings), 'CQP (20/22)');
  });

  it('returns CRF for zero bitrate in CRF mode', () => {
    const item = { videoBitrateMbps: 0, videoCodec: 'hevc' };
    const crfSettings = { ...baseSettings, rcMode: 'CRF' };
    assert.equal(computeTargetBitrateLabel(item, crfSettings), 'CRF 20');
  });

  it('non-copyable codec uses quality mode even below threshold', () => {
    const item = { videoBitrateMbps: 2.0, videoCodec: 'gif' };
    const label = computeTargetBitrateLabel(item, baseSettings);
    assert.equal(label, 'CQP (20/22)');
  });

  it('different codec family at threshold gets VBR', () => {
    const item = { videoBitrateMbps: 4.5, videoCodec: 'h264' };
    const label = computeTargetBitrateLabel(item, baseSettings);
    assert.match(label, /VBR/);
  });
});

// ── computeEstimatedSize ───────────────────────────────────────

describe('computeEstimatedSize', () => {
  const baseSettings = {
    target: 4,
    peakMultiplier: 1.5,
    targetCodecFamily: 'hevc',
    rcMode: 'QP',
    qpI: 20,
    qpP: 22,
    crf: 20,
  };

  it('returns null for zero sourceBytes', () => {
    const item = { sourceBytes: 0, videoBitrateMbps: 10 };
    assert.equal(computeEstimatedSize(item, baseSettings), null);
  });

  it('returns copy size for below threshold', () => {
    const item = { sourceBytes: 50000000, videoBitrateMbps: 3.0, videoCodec: 'hevc', durationSecs: 60 };
    const est = computeEstimatedSize(item, baseSettings);
    assert.equal(est.bytes, 50000000);
    assert.equal(est.approx, false);
  });

  it('returns VBR estimate for above threshold', () => {
    const item = { sourceBytes: 200000000, videoBitrateMbps: 10.0, videoCodec: 'hevc', durationSecs: 100 };
    const est = computeEstimatedSize(item, baseSettings);
    // 4Mbps * 100s / 8 = 50MB
    assert.equal(est.bytes, 50000000);
    assert.equal(est.approx, false);
  });

  it('returns approximate for quality mode', () => {
    const item = { sourceBytes: 50000000, videoBitrateMbps: 0, videoCodec: 'hevc', durationSecs: 60 };
    const est = computeEstimatedSize(item, baseSettings);
    assert.equal(est.bytes, 50000000);
    assert.equal(est.approx, true);
  });
});

// ── formatEstimatedSize ────────────────────────────────────────

describe('formatEstimatedSize', () => {
  const baseSettings = {
    target: 4,
    peakMultiplier: 1.5,
    targetCodecFamily: 'hevc',
    rcMode: 'QP',
    qpI: 20,
    qpP: 22,
    crf: 20,
  };

  it('returns dash for no estimate', () => {
    const item = { sourceBytes: 0 };
    assert.equal(formatEstimatedSize(item, baseSettings), '-');
  });

  it('formats exact estimate without tilde', () => {
    const item = { sourceBytes: 50000000, videoBitrateMbps: 3.0, videoCodec: 'hevc', durationSecs: 60 };
    const result = formatEstimatedSize(item, baseSettings);
    assert.ok(!result.startsWith('~'));
    assert.match(result, /MB/);
  });

  it('formats approximate estimate with tilde', () => {
    const item = { sourceBytes: 50000000, videoBitrateMbps: 0, videoCodec: 'hevc', durationSecs: 60 };
    const result = formatEstimatedSize(item, baseSettings);
    assert.ok(result.startsWith('~'));
  });
});

// ── statusLabel ────────────────────────────────────────────────

describe('statusLabel', () => {
  it('spells out the two metadata statuses', () => {
    assert.equal(statusLabel('NotConverted'), 'Not converted');
    assert.equal(statusLabel('MetadataLost'), 'Metadata lost');
    assert.equal(statusLabel('OriginalKept'), 'Original kept');
    assert.equal(statusLabel('UnverifiedExists'), 'Not re-encoded');
  });

  it('leaves other statuses as they are', () => {
    assert.equal(statusLabel('Done'), 'Done');
    assert.equal(statusLabel(undefined), 'Pending');
  });
});

// ── Rows the stylesheet hides ──────────────────────────────────
// `.hidden` is `display: none !important`, so an inline display cannot show
// such a row. These run app.js's own functions against stand-in elements.

describe('rows that start hidden', () => {
  const fs = require('node:fs');
  const path = require('node:path');
  const app = fs.readFileSync(path.join(__dirname, 'app.js'), 'utf8');
  const html = fs.readFileSync(path.join(__dirname, '..', 'index.html'), 'utf8');

  // An element as index.html declares it.
  function element(id) {
    const tag = html.match(new RegExp(`<[^>]*\\bid="${id}"[^>]*>`))[0];
    const classes = new Set((tag.match(/class="([^"]*)"/)?.[1] ?? '').split(' '));
    const el = {
      style: { display: '' },
      classList: {
        toggle(name, on) {
          if (on) classes.add(name);
          else classes.delete(name);
        },
      },
    };
    el.shown = () => !classes.has('hidden') && el.style.display !== 'none';
    return el;
  }

  // The source of a function declared in app.js.
  function source(name) {
    const from = app.indexOf(`    function ${name}(`);
    return app.slice(from, app.indexOf('\n    }\n', from) + 6);
  }

  function load(name, scope) {
    return new Function(...Object.keys(scope), `${source(name)}; return ${name};`)(
      ...Object.values(scope),
    );
  }

  it('shows the CRF value in CRF mode only', () => {
    const rowQp = element('row-qp');
    const rowCrf = element('row-crf');
    const rcToggle = { querySelectorAll: () => [] };
    const set = load('setRateControlMode', { rcToggle, rowQp, rowCrf });
    for (const [mode, qp, crf] of [['CRF', false, true], ['QP', true, false], ['CRF', false, true]]) {
      set(mode);
      assert.deepEqual([rowQp.shown(), rowCrf.shown()], [qp, crf], mode);
    }
  });

  it('shows the custom command and countdown for the actions that use them', () => {
    const rowCustomCmd = element('row-custom-command');
    const rowCountdown = element('row-countdown');
    const selPostAction = { value: 'None' };
    const toggle = load('toggleCustomCommand', { selPostAction, rowCustomCmd, rowCountdown });
    for (const [value, command, countdown] of [
      ['Shutdown', false, true],
      ['Custom Command', true, true],
      ['None', false, false],
    ]) {
      selPostAction.value = value;
      toggle();
      assert.deepEqual([rowCustomCmd.shown(), rowCountdown.shown()], [command, countdown], value);
    }
  });

  it('are never shown by setting an inline display', () => {
    const ids = [...html.matchAll(/<[^>]*class="[^"]*\bhidden\b[^"]*"[^>]*>/g)]
      .map((m) => m[0].match(/\bid="([^"]+)"/)?.[1])
      .filter(Boolean);
    assert.ok(ids.includes('row-crf'));
    for (const id of ids) {
      const name = app.match(new RegExp(`const (\\w+)\\s*=\\s*\\$\\('#${id}'\\)`))?.[1];
      if (name) assert.doesNotMatch(app, new RegExp(`\\b${name}\\.style\\.display`), id);
    }
  });
});

// ── encoderSummaryText ─────────────────────────────────────────

describe('encoderSummaryText', () => {
  const encoders = [
    { name: 'h264_vaapi', codecFamily: 'h264', isHardware: true },
    { name: 'libx264', codecFamily: 'h264', isHardware: false },
    { name: 'hevc_vaapi', codecFamily: 'hevc', isHardware: true },
    { name: 'libsvtav1', codecFamily: 'av1', isHardware: false },
  ];
  const files = (...codecs) => codecs.map(videoCodec => ({ videoCodec }));
  const preserve = { compat: false, preserveAv1: true, precision: false };

  it('names no AV1 encoder when no queued file is AV1', () => {
    assert.equal(encoderSummaryText(files('h264'), preserve, encoders),
      'Encoder: h264_vaapi (HW) - H.264');
    assert.equal(encoderSummaryText(files('mpeg2video'), preserve, encoders),
      'Encoder: hevc_vaapi (HW) - HEVC');
    assert.equal(encoderSummaryText([], preserve, encoders),
      'Encoder: hevc_vaapi (HW) - HEVC');
  });

  it('names every encoder the queue will use', () => {
    assert.equal(encoderSummaryText(files('hevc', 'h264', 'av1', 'h264'), preserve, encoders),
      'Encoder: h264_vaapi (HW) - H.264, hevc_vaapi (HW) - HEVC, libsvtav1 (SW) - AV1');
  });

  it('names H.264 alone in compatibility mode, and software with precision', () => {
    assert.equal(encoderSummaryText(files('av1', 'hevc'), { compat: true }, encoders),
      'Encoder: h264_vaapi (HW) - H.264');
    assert.equal(encoderSummaryText(files('h264'), { precision: true }, encoders),
      'Encoder: libx264 (SW) - H.264');
  });

  it('names libsvtav1 for a size the hardware would pad', () => {
    const list = padsSizes => [
      { name: 'av1_vaapi', codecFamily: 'av1', isHardware: true, padsSizes },
      { name: 'libsvtav1', codecFamily: 'av1', isHardware: false },
    ];
    const av1 = (videoWidth, videoHeight, orientation) =>
      [{ videoCodec: 'av1', videoWidth, videoHeight, orientation }];
    const soft = 'Encoder: libsvtav1 (SW) - AV1';
    const hard = 'Encoder: av1_vaapi (HW) - AV1';
    assert.equal(encoderSummaryText(av1(1920, 1080), preserve, list(true)), soft);
    assert.equal(encoderSummaryText(av1(854, 480), preserve, list(true)), soft);
    assert.equal(encoderSummaryText(av1(3840, 2160), preserve, list(true)), hard);
    assert.equal(encoderSummaryText(av1(1080, 1920, [0, 1, -1, 0]), preserve, list(true)), soft);
    assert.equal(encoderSummaryText(av1(720, 1280, [0, 1, -1, 0]), preserve, list(true)), hard);
    assert.equal(encoderSummaryText(av1(1920, 1080), preserve, list(false)), hard);
  });

  it('counts semi-planar and grey sources as deep', () => {
    for (const pixFmt of ['p010le', 'p016le', 'p210le', 'gray10le', 'gray12be']) {
      assert.equal(encoderSummaryText([{ videoCodec: 'h264', pixFmt }], preserve, encoders),
        'Encoder: libx264 (SW) - H.264', pixFmt);
    }
    for (const pixFmt of ['nv12', 'gray', 'yuv420p', 'yuv410p']) {
      assert.equal(encoderSummaryText([{ videoCodec: 'h264', pixFmt }], preserve, encoders),
        'Encoder: h264_vaapi (HW) - H.264', pixFmt);
    }
  });

  it('names software H.264 for a 10-bit H.264 file, which hardware would cut to 8-bit', () => {
    const deep = [{ videoCodec: 'h264', pixFmt: 'yuv420p10le' }];
    assert.equal(encoderSummaryText(deep, preserve, encoders), 'Encoder: libx264 (SW) - H.264');
    assert.equal(encoderSummaryText([...deep, ...files('h264')], preserve, encoders),
      'Encoder: libx264 (SW) - H.264, h264_vaapi (HW) - H.264');
    assert.equal(encoderSummaryText(deep, { compat: true }, encoders),
      'Encoder: h264_vaapi (HW) - H.264');
  });
});

// ── Post-batch custom command ──────────────────────────────────

describe('post-batch custom command', () => {
  const app = require('node:fs').readFileSync(require('node:path').join(__dirname, 'app.js'), 'utf8');

  it('leaves Cancel usable while the command runs', async () => {
    const from = app.indexOf('    async function executePostAction(');
    const source = app.slice(from, app.indexOf('\n    }\n', from) + 6);
    const seen = [];
    const run = new Function('invoke', 'txtCustomCmd', 'appendLog', 'updateBatchButtons', `
      let customCommandRunning = false;
      const state = () => customCommandRunning;
      ${source}; return [executePostAction, state];`);
    let state;
    const [execute, running] = run(async () => seen.push(state()), { value: 'x' }, () => {}, () => {});
    state = running;
    await execute('Custom Command');
    assert.deepEqual([...seen, running()], [true, false]);
  });

  it('sends the typed command, and nothing else, to the backend', async () => {
    const from = app.indexOf('    async function executePostAction(');
    const source = app.slice(from, app.indexOf('\n    }\n', from) + 6);
    const calls = [];
    const names = ['invoke', 'txtCustomCmd', 'appendLog', 'updateBatchButtons'];
    const run = new Function(...names, `${source}; return executePostAction;`)(
      async (...args) => calls.push(args),
      { value: 'notify-send "$(date)"' },
      () => {},
      () => {},
    );
    await run('Custom Command');
    assert.deepEqual(calls, [['run_custom_command', { command: 'notify-send "$(date)"' }]]);
  });
});

// ── choiceDialogs ──────────────────────────────────────────────

describe('choiceDialogs', () => {
  const saved = { fullColour: 'ask', interlaced: 'ask' };
  const found = { colourFiles: 3, interlacedFiles: 2, interlacedCodec: 'HEVC' };

  it('asks about both, in the agreed words', () => {
    const [colour, interlaced] = choiceDialogs(found, saved);
    assert.deepEqual(colour, {
      key: 'fullColour',
      title: '3 files have extra colour detail',
      body: 'GPU encoding on this computer blurs coloured text and sharp coloured edges.',
      options: [
        { value: 'preserve', label: 'Preserve colour (CPU)',
          why: 'Preserves colour data up to 10-bit. Takes longer than GPU.' },
        { value: 'fast', label: 'Encode fast (GPU)',
          why: 'Fast encoding, loses half to 75% of colour data.' },
      ],
    });
    assert.deepEqual(interlaced, {
      key: 'interlaced',
      title: '2 files are interlaced',
      body: 'Each frame combines two pictures from different moments. HEVC on this computer drops the label that tells players to separate them.',
      options: [
        { value: 'h264', label: 'Use H.264',
          why: 'Stays interlaced, larger file. Motion unaffected.' },
        { value: 'keep-codec', label: 'Use HEVC anyway',
          why: 'Smaller file, but moving edges can show comb-shaped lines.' },
        { value: 'skip', label: 'Skip these files', why: '' },
      ],
    });
  });

  it('writes one file in the singular', () => {
    const [colour, interlaced] = choiceDialogs(
      { ...found, colourFiles: 1, interlacedFiles: 1 }, saved);
    assert.equal(colour.title, '1 file has extra colour detail');
    assert.equal(interlaced.title, '1 file is interlaced');
    assert.equal(interlaced.options[2].label, 'Skip this file');
  });

  it('names the codec in use', () => {
    const [, interlaced] = choiceDialogs({ ...found, interlacedCodec: 'AV1' }, saved);
    assert.equal(interlaced.options[1].label, 'Use AV1 anyway');
    assert.match(interlaced.body, /AV1 on this computer/);
  });

  it('does not ask what is settled or not there', () => {
    assert.deepEqual(choiceDialogs(found, { fullColour: 'fast', interlaced: 'skip' }), []);
    assert.deepEqual(choiceDialogs({ colourFiles: 0, interlacedFiles: 0 }, saved), []);
  });
});

describe('choiceDialogs for files that would lose data', () => {
  const saved = { fullColour: 'ask', interlaced: 'ask', dataLoss: 'ask' };
  const file = (name, ...losses) => ({ name, losses });

  it('names each file and what it loses', () => {
    const found = { losses: [file('a.mkv', 'subtitle styling'), file('b.mkv', 'Dolby Vision', 'HDR10+')] };
    const [dialog] = choiceDialogs(found, saved);
    assert.deepEqual(dialog, {
      key: 'dataLoss',
      title: '2 files will lose data',
      files: [
        { name: 'a.mkv', losses: 'subtitle styling' },
        { name: 'b.mkv', losses: 'Dolby Vision; HDR10+' },
      ],
      options: [
        { value: 'convert', label: 'Convert anyway',
          why: 'Listed data is lost. Originals are deleted.' },
        { value: 'keep', label: 'Keep originals',
          why: 'Converts to new files. Originals stay.' },
        { value: 'skip', label: 'Skip these files' },
      ],
    });
  });

  it('says originals are replaced when the new files take their place', () => {
    const [dialog] = choiceDialogs({ losses: [file('a.mkv', 'transparency')] }, saved, true);
    assert.equal(dialog.options[0].why, 'Listed data is lost. Originals are replaced.');
  });

  it('says one file in the singular, and nothing once a choice is saved', () => {
    const found = { losses: [file('a.mkv', 'transparency')] };
    assert.equal(choiceDialogs(found, saved)[0].title, '1 file will lose data');
    assert.deepEqual(choiceDialogs(found, { ...saved, dataLoss: 'keep' }), []);
  });
});
