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

  if (!mbps || mbps <= 0) {
    if (settings.rcMode === 'CRF') {
      return `CRF ${settings.crf}`;
    }
    return `CQP (${settings.qpI}/${settings.qpP})`;
  }

  const isSameCodec = sourceCodec === settings.targetCodecFamily;

  if (mbps > settings.target * 1.15 || (mbps > settings.target && !isSameCodec)) {
    const peak = (settings.target * settings.peakMultiplier).toFixed(1).replace(/\.0$/, '');
    return `${settings.target}/${peak}Mbps (VBR)`;
  } else if (isNonCopyable || compatReencodes(item, settings)) {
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

  if (!mbps || mbps <= 0) {
    if (!item.videoCodec) return null;
    return { bytes: item.sourceBytes, approx: true };
  }

  const isSameCodec = sourceCodec === settings.targetCodecFamily;

  if (mbps > settings.target * 1.15 || (mbps > settings.target && !isSameCodec)) {
    const estimatedBytes = (settings.target * 1000000 * item.durationSecs) / 8;
    return { bytes: Math.round(estimatedBytes), approx: false };
  } else if (isNonCopyable || compatReencodes(item, settings)) {
    return { bytes: item.sourceBytes, approx: true };
  } else if (mbps > 0) {
    return { bytes: item.sourceBytes, approx: false };
  }

  return null;
}

function formatEstimatedSize(item, settings) {
  const est = computeEstimatedSize(item, settings);
  if (!est) return '-';
  const formatted = formatBytes(est.bytes);
  return est.approx ? '~' + formatted : formatted;
}

// Queue status names as shown on a row.
function statusLabel(status) {
  if (status === 'NotConverted') return 'Not converted';
  if (status === 'MetadataLost') return 'Metadata lost';
  if (status === 'OriginalKept') return 'Original kept';
  if (status === 'UnverifiedExists') return 'Not re-encoded';
  return status || 'Pending';
}

// The encoder line: what each queued file will be encoded with. Mirrors the
// per-file codec choice in resolve_file_settings (encoder.rs).
function encoderSummaryText(items, options, encoders) {
  const software = { h264: 'libx264', hevc: 'libx265', av1: 'libsvtav1' };
  const labels = { h264: 'H.264', hevc: 'HEVC', av1: 'AV1' };
  const hardware = family => {
    const found = encoders.filter(e => e.codecFamily === family);
    const match = found.find(e => e.isHardware) || found[0];
    return options.precision || !match ? software[family] : match.name;
  };
  // More than 8 bits is kept outside compatibility mode, and no hardware H.264
  // encoder writes it.
  const uses = items.map(item => {
    const source = (item.videoCodec || '').toLowerCase();
    let family = 'hevc';
    if (options.compat || source === 'h264') family = 'h264';
    else if (source === 'av1' && options.preserveAv1) family = 'av1';
    const deep = !options.compat && /(p(9|10|12|14|16)|p[024](10|12|16)|y2(10|12|16)|gray(9|10|12|14|16))(le|be)$/.test(item.pixFmt || '');
    let name = family === 'h264' && deep ? software.h264 : hardware(family);
    // av1_vaapi on AMD pads a picture whose sides are not multiples of 64 and 16.
    if (family === 'av1' && encoders.some(e => e.name === name && e.padsSizes)) {
      const turned = item.orientation?.[0] === 0 && item.orientation?.[3] === 0;
      const sides = [item.videoWidth, item.videoHeight];
      const [w, h] = turned ? sides.reverse() : sides;
      if (w % 64 || h % 16) name = software.av1;
    }
    return { family, name };
  });
  if (uses.length === 0) {
    const family = options.compat ? 'h264' : 'hevc';
    uses.push({ family, name: hardware(family) });
  }
  const parts = [];
  for (const family of Object.keys(labels)) {
    const names = new Set(uses.filter(u => u.family === family).map(u => u.name));
    // Software first, so the order does not depend on the queue's.
    for (const name of [...names].sort((a, b) => b.startsWith('lib') - a.startsWith('lib'))) {
      parts.push(`${name} (${name.startsWith('lib') ? 'SW' : 'HW'}) - ${labels[family]}`);
    }
  }
  return `Encoder: ${parts.join(', ')}`;
}

// The questions to ask before a batch: what a conversion would lose that the
// user can choose about. `saved` holds 'ask' or a remembered choice.
function choiceDialogs(found, saved, replacing) {
  const dialogs = [];
  const colour = found.colourFiles || 0;
  if (colour > 0 && saved.fullColour === 'ask') {
    dialogs.push({
      key: 'fullColour',
      title: colour === 1 ? '1 file has extra colour detail' : `${colour} files have extra colour detail`,
      body: 'GPU encoding on this computer blurs coloured text and sharp coloured edges.',
      options: [
        { value: 'preserve', label: 'Preserve colour (CPU)',
          why: 'Preserves colour data up to 10-bit. Takes longer than GPU.' },
        { value: 'fast', label: 'Encode fast (GPU)',
          why: 'Fast encoding, loses half to 75% of colour data.' },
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
      files: lossy.map(f => ({ name: f.name, losses: f.losses.join('; ') })),
      options: [
        { value: 'convert', label: 'Convert anyway',
          why: `Listed data is lost. Originals are ${replacing ? 'replaced' : 'deleted'}.` },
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
  encoderSummaryText,
  statusLabel,
  formatBytes,
  formatDuration,
  formatEta,
  computeTargetBitrateLabel,
  computeEstimatedSize,
  formatEstimatedSize,
};
