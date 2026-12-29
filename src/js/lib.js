// Pure utility functions extracted from app.js for testability.
// These are used by both app.js and lib.test.js.

function formatBytes(n) {
  if (!n || n <= 0) return '-';
  if (n >= 1000000000) return (n / 1000000000).toFixed(2) + ' GB';
  return (n / 1000000).toFixed(1) + ' MB';
}

function formatDuration(secs) {
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = Math.floor(secs % 60);
  if (h > 0) return `${h}:${String(m).padStart(2,'0')}:${String(s).padStart(2,'0')}`;
  return `${m}:${String(s).padStart(2,'0')}`;
}

function formatEta(secs) {
  if (!isFinite(secs) || secs < 0) return '';
  const s = Math.round(secs);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const rs = s % 60;
  if (m < 60) return `${m}m ${String(rs).padStart(2,'0')}s`;
  const h = Math.floor(m / 60);
  const rm = m % 60;
  return `${h}h ${String(rm).padStart(2,'0')}m`;
}

// Compatibility mode copies only what it would write: 8-bit 4:2:0 H.264 in SDR.
function compatReencodes(item, settings) {
  if (!settings.compat) return false;
  const codec = (item.videoCodec || '').toLowerCase();
  return codec !== 'h264' || item.isHdr || !['yuv420p', 'yuvj420p'].includes(item.pixFmt);
}

function computeTargetBitrateLabel(item, settings) {
  const mbps = item.videoBitrateMbps;
  const sourceCodec = (item.videoCodec || '').toLowerCase();
  const isNonCopyable = ['gif', 'apng', 'mjpeg', 'webp'].includes(sourceCodec);
  const mustEncode = isNonCopyable || compatReencodes(item, settings);

  if (!mbps || mbps <= 0) {
    if (settings.rcMode === 'CRF') {
      return `CRF ${settings.crf}`;
    }
    return `CQP (${settings.qpI}/${settings.qpP})`;
  }

  const isSameCodec = sourceCodec === resolveFamilyForCodec(sourceCodec, settings);

  if (mbps > settings.target * 1.15 || (mbps > settings.target && !isSameCodec)) {
    const peak = (settings.target * settings.peakMultiplier).toFixed(1).replace(/\.0$/, '');
    return `${settings.target}/${peak}Mbps (VBR)`;
  } else if (mustEncode) {
    if (settings.rcMode === 'CRF') {
      return `CRF ${settings.crf}`;
    }
    return `CQP (${settings.qpI}/${settings.qpP})`;
  } else if (mbps > 0) {
    return 'Copy';
  } else {
    if (settings.rcMode === 'CRF') {
      return `CRF ${settings.crf}`;
    }
    return `CQP (${settings.qpI}/${settings.qpP})`;
  }
}

function computeEstimatedSize(item, settings) {
  if (!item.sourceBytes || item.sourceBytes <= 0) return null;

  const mbps = item.videoBitrateMbps;
  const sourceCodec = (item.videoCodec || '').toLowerCase();
  const isNonCopyable = ['gif', 'apng', 'mjpeg', 'webp'].includes(sourceCodec);
  const mustEncode = isNonCopyable || compatReencodes(item, settings);

  if (!mbps || mbps <= 0) {
    if (!item.videoCodec) return null;
    return { kind: 'variable' };
  }

  const isSameCodec = sourceCodec === resolveFamilyForCodec(sourceCodec, settings);

  if (mbps > settings.target * 1.15 || (mbps > settings.target && !isSameCodec)) {
    if (!(item.durationSecs > 0)) return null;
    const audioKbps = (item.audioStreams || []).reduce((sum, s) => sum + (s.bitrateKbps || 0), 0);
    const budget = ((settings.target * 1000000 + audioKbps * 1000) * item.durationSecs) / 8;
    return { bytes: Math.round(budget), kind: 'budget' };
  } else if (mustEncode) {
    return { kind: 'variable' };
  } else if (mbps > 0) {
    return { bytes: item.sourceBytes, kind: 'copy' };
  }

  return null;
}

function formatEstimatedSize(item, settings) {
  const est = computeEstimatedSize(item, settings);
  if (!est) return '-';
  if (est.kind === 'variable') return 'Variable';
  const formatted = formatBytes(est.bytes);
  return est.kind === 'budget' ? '≤ ' + formatted : formatted;
}

// Codec family the backend encodes a single source to (mirrors the codec_family
// "auto" branch of resolve_file_settings in encoder.rs): compatibility mode
// gives H.264; an H.264 source stays H.264; HEVC stays HEVC; AV1 stays AV1
// only when Preserve AV1 is on; everything else is converted to HEVC.
function resolveFamilyForCodec(codec, opts) {
  if (opts.compat) return 'h264';
  const c = (codec || '').toLowerCase();
  if (c === 'h264') return 'h264';
  if (c === 'hevc' || c === 'h265') return 'hevc';
  if (opts.preserveAv1 && c === 'av1') return 'av1';
  return 'hevc';
}

// Codec families the backend will encode to for the files still to be
// processed. Returns the de-duplicated set in the order hevc, h264, av1;
// ['hevc'] for an empty queue and ['h264'] in compatibility mode.
function resolveEncoderFamilies(items, opts) {
  if (opts.compat) return ['h264'];
  const active = (items || []).filter(it =>
    ['pending', 'probing', 'encoding'].includes((it.status || '').toLowerCase()));
  if (active.length === 0) return ['hevc'];
  const found = new Set(active.map(it => resolveFamilyForCodec(it.videoCodec, opts)));
  return ['hevc', 'h264', 'av1'].filter(f => found.has(f));
}

// Interface style from a config value: 'classic', or 'doublet' for anything
// else (missing, unknown, wrong type). Mirrors deserialize_ui_style in
// src-tauri/src/config.rs.
function normaliseUiStyle(value) {
  return value === 'classic' ? 'classic' : 'doublet';
}

// Which interface style owns an inline custom property on <html>: 'doublet'
// for the --dx-* tokens, 'classic' for the pre-Doublet palette and glass
// tokens, null for names both styles accept from a theme (log-* and other
// pass-through keys).
function uiStyleOfProperty(prop) {
  if (prop.startsWith('--dx-')) return 'doublet';
  if (/^--(glass|row|progress|icon)-/.test(prop)) return 'classic';
  const classicCore = ['--background', '--surface', '--text', '--primary', '--success', '--error',
    '--surface-dim', '--surface-bright', '--text-muted', '--accent', '--text-on-primary'];
  return classicCore.includes(prop) ? 'classic' : null;
}

// Queue status names as shown on a row.
function statusLabel(status) {
  if (status === 'NotConverted') return 'Not converted';
  if (status === 'MetadataLost') return 'Metadata lost';
  if (status === 'OriginalKept') return 'Original kept';
  if (status === 'UnverifiedExists') return 'Not re-encoded';
  return status || 'Pending';
}

// The questions to ask before a batch: what a conversion would lose that the
// user can choose about. `saved` holds 'ask' or a remembered choice.
function choiceDialogs(found, saved) {
  const dialogs = [];
  const colour = found.colourFiles || 0;
  if (colour > 0 && saved.fullColour === 'ask') {
    dialogs.push({
      key: 'fullColour',
      title: colour === 1 ? '1 file has full colour detail' : `${colour} files have full colour detail`,
      body: 'GPU encoding on this computer blurs coloured text and sharp coloured edges.',
      options: [
        { value: 'preserve', label: 'Preserve colour (CPU)',
          why: 'Preserves colour data up to 10-bit. Takes longer than GPU.' },
        { value: 'fast', label: 'Encode fast (GPU)',
          why: 'Fast encoding, loses 75% of colour data.' },
      ],
    });
  }
  const interlaced = found.interlacedFiles || 0;
  if (interlaced > 0 && saved.interlaced === 'ask') {
    const codec = found.interlacedCodec;
    const one = interlaced === 1;
    dialogs.push({
      key: 'interlaced',
      title: one ? '1 file is interlaced' : `${interlaced} files are interlaced`,
      body: `Each frame combines two pictures from different moments. ${codec} on this computer drops the label that tells players to separate them.`,
      options: [
        { value: 'h264', label: 'Use H.264',
          why: 'Stays interlaced, larger file. Motion unaffected.' },
        { value: 'keep-codec', label: `Use ${codec} anyway`,
          why: 'Smaller file, but moving edges can show comb-shaped lines.' },
        { value: 'skip', label: one ? 'Skip this file' : 'Skip these files', why: '' },
      ],
    });
  }
  const lossy = found.losses || [];
  if (lossy.length > 0 && saved.dataLoss === 'ask') {
    dialogs.push({
      key: 'dataLoss',
      title: lossy.length === 1 ? '1 file will lose data' : `${lossy.length} files will lose data`,
      body: lossy.map(f => `${f.name}: ${f.losses.join('; ')}`).join('\n'),
      options: [
        { value: 'convert', label: 'Convert anyway',
          why: 'Listed data is lost. Your setting for originals applies.' },
        { value: 'keep', label: 'Keep originals',
          why: 'Converts to new files. Originals stay.' },
        { value: 'skip', label: 'Skip these files' },
      ],
    });
  }
  return dialogs;
}

module.exports = {
  choiceDialogs,
  formatBytes,
  formatDuration,
  formatEta,
  computeTargetBitrateLabel,
  computeEstimatedSize,
  formatEstimatedSize,
  resolveFamilyForCodec,
  resolveEncoderFamilies,
  normaliseUiStyle,
  uiStyleOfProperty,
  statusLabel,
};
