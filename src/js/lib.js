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
  const families = new Set(items.map(item => {
    const source = (item.videoCodec || '').toLowerCase();
    if (options.compat || source === 'h264') return 'h264';
    if (source === 'av1' && options.preserveAv1) return 'av1';
    return 'hevc';
  }));
  if (families.size === 0) families.add(options.compat ? 'h264' : 'hevc');
  const software = { h264: 'libx264', hevc: 'libx265', av1: 'libsvtav1' };
  const labels = { h264: 'H.264', hevc: 'HEVC', av1: 'AV1' };
  const parts = Object.keys(labels).filter(f => families.has(f)).map(family => {
    const found = encoders.filter(e => e.codecFamily === family);
    const match = found.find(e => e.isHardware) || found[0];
    const name = options.precision || !match ? software[family] : match.name;
    return `${name} (${name.startsWith('lib') ? 'SW' : 'HW'}) - ${labels[family]}`;
  });
  return `Encoder: ${parts.join(', ')}`;
}

module.exports = {
  encoderSummaryText,
  statusLabel,
  formatBytes,
  formatDuration,
  formatEta,
  computeTargetBitrateLabel,
  computeEstimatedSize,
  formatEstimatedSize,
};
