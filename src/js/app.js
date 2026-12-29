    // ═══════════════════════════════════════════════════════════════
    //  HISTV Tauri Frontend - app.js
    // ═══════════════════════════════════════════════════════════════
    const { invoke } = window.__TAURI__.core;
    const { listen, emit } = window.__TAURI__.event;

    // Dialog helper - wraps the Tauri v2 dialog plugin.
    // With withGlobalTauri: true, plugins may expose their API on a global,
    // or we can invoke the plugin command directly.
    async function dialogOpen(opts) {
      try {
        if (window.__TAURI_PLUGIN_DIALOG__ && window.__TAURI_PLUGIN_DIALOG__.open) {
          return await window.__TAURI_PLUGIN_DIALOG__.open(opts);
        }
      } catch (_) { /* fall through */ }
      return invoke('plugin:dialog|open', opts);
    }

    // ── State ──────────────────────────────────────────────────────
	let queueData = [];                // mirrors backend queue
    let videoEncoders = [];            // EncoderInfo[]
	let batchWasCancelled = false;     // check if batch was user-cancelled
    let themes = [];                   // Theme[]
    let selectedRows = new Set();      // indices of selected rows
    let customCommandRunning = false;
    let batchRunning = false;
    let startPending = false;          // from a start attempt until it ends or the batch starts
    let encoderDetectionDone = false;
    let saveDebounce = null;
    let queueRefreshDebounce = null;   // coalesces rapid queue fetch+render cycles
    let targetBitrateDebounce = null;  // coalesces rapid refreshTargetBitrates calls
    let batchCurrentFile = 0;          // current file index in batch (1-based)
    let batchTotalFiles = 0;           // total files in batch
    let currentEncodingIndex = -1;     // queue index of the currently-encoding row
	let currentEncodeProgress = '';    // store the file progress as a global value
    let fileEncodeStart = 0;           // wall-clock timestamp when current file started
    const defaultTitle = document.title;

    // ── DOM refs ───────────────────────────────────────────────────
    const $ = (s) => document.querySelector(s);

    const queueBody       = $('#queue-body');
    const dropOverlay     = $('#drop-overlay');
    const numBitrate      = $('#num-bitrate');
    const peakToggle      = $('#peak-toggle');
    const numQpI          = $('#num-qp-i');
    const numQpP          = $('#num-qp-p');
    const numCrf          = $('#num-crf');
    const rowQp           = $('#row-qp');
    const rowCrf          = $('#row-crf');
    const rowRcMode       = $('#row-rc-mode');
    const rcToggle        = $('#rc-toggle');
    const chkHdr          = $('#chk-hdr');
    const chkPrecision    = $('#chk-precision');
    const numThreads      = $('#num-threads');
    const chkLowPriority  = $('#chk-low-priority');
    const selTheme        = $('#sel-theme');
    const txtOutputFolder = $('#txt-output-folder');
    const radioOutputMode = document.querySelectorAll('input[name="output-mode"]');
    const chkOverwrite    = $('#chk-overwrite');
    const chkDeleteSource = $('#chk-delete-source');
    const chkSaveLog      = $('#chk-save-log');
    const chkToast        = $('#chk-toast');
    const chkAutoClear    = $('#chk-auto-clear');
    const chkForceLocal   = $('#chk-force-local');
    const selPostAction   = $('#sel-post-action');
    const txtCustomCmd    = $('#txt-custom-command');
    const numCountdown    = $('#num-countdown');
    const rowCustomCmd    = $('#row-custom-command');
    const jobStatus       = $('#job-status');
    const statusCmd       = $('#job-cmd');
    const progressBar     = $('#progress-bar');
    const batchProgressBar = $('#batch-progress-bar');
    const btnStart        = $('#btn-start');
    const startTooltip    = $('#start-tooltip');
    const queueSummary    = $('#queue-summary');
    const btnCancelCur    = $('#btn-cancel-current');
    const btnCancelAll    = $('#btn-cancel-all');
    const btnPause        = $('#btn-pause');
    const rowCountdown    = $('#row-countdown');
    const bottomPanelBody = $('#bottom-panel-body');
    const bottomPanelToggle = $('#bottom-panel-toggle');
    const bottomPanelArrow  = $('#bottom-panel-arrow');
    const logContent      = $('#log-content');
    const jobFile         = $('#job-file');
    const jobProgressText = $('#job-progress-text');
    const contextMenu     = $('#context-menu');
	const encoderSummary  = $('#encoder-summary');
    const chkPreserveAv1  = $('#chk-preserve-av1');
    const selFullColour   = $('#sel-full-colour');
    const selInterlaced   = $('#sel-interlaced');
    const selDataLoss     = $('#sel-data-loss');
    const chkCompat       = $('#chk-compat');
    const progressBarContainer = $('#progress-bar-container');
    const batchProgressBarContainer = $('#batch-progress-bar-container');
    const liveStatus      = $('#live-status');

    // Status icons - done/failed/cancelled colours are updated by applyTheme
    // A long file name is cut short; the "(n of total)" after it stays whole.
    function setStatus(text) {
      const counted = /^(.*)( \(\d+ of \d+\))$/.exec(text);
      jobStatus.classList.toggle('has-count', !!counted);
      jobStatus.title = text;
      if (!counted) {
        jobStatus.textContent = text;
        return;
      }
      jobStatus.replaceChildren(...counted.slice(1).map((part, n) => {
        const span = document.createElement('span');
        span.className = n ? 'status-count' : 'status-name';
        span.textContent = part;
        return span;
      }));
    }

    // Mirrors statusLabel in lib.js, which carries the unit tests.
    function statusLabel(status) {
      if (status === 'NotConverted') return 'Not converted';
      if (status === 'MetadataLost') return 'Metadata lost';
      if (status === 'OriginalKept') return 'Original kept';
      if (status === 'UnverifiedExists') return 'Not re-encoded';
      return status || 'Pending';
    }

    let STATUS_ICONS = {
      pending: '',
      probing: '<svg aria-hidden="true" class="spinner" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5"><circle cx="12" cy="12" r="10" stroke-dasharray="31.4 31.4" stroke-linecap="round"/></svg>',
      encoding: '<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="9"/><path d="M12 6v6l4 2"/></svg>',
      done: '<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="#4ade80" stroke-width="2.5"><path d="M5 13l4 4L19 7"/></svg>',
      failed: '<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="#f87171" stroke-width="2.5"><path d="M6 6l12 12M18 6L6 18"/></svg>',
      skipped: '<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M5 5l14 7-14 7V5z"/><line x1="19" y1="5" x2="19" y2="19"/></svg>',
      cancelled: '<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="#fb923c" stroke-width="2.5"><circle cx="12" cy="12" r="9"/><line x1="9" y1="9" x2="15" y2="15"/></svg>',
      notconverted: '<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="#f87171" stroke-width="2.5"><path d="M6 6l12 12M18 6L6 18"/></svg>',
      metadatalost: '<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="#fb923c" stroke-width="2.5"><path d="M12 4l9 16H3z"/><path d="M12 10v4M12 17v.5"/></svg>',
      originalkept: '<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="#fb923c" stroke-width="2.5"><path d="M12 4l9 16H3z"/><path d="M12 10v4M12 17v.5"/></svg>',
      unverifiedexists: '<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="#fb923c" stroke-width="2.5"><path d="M12 4l9 16H3z"/><path d="M12 10v4M12 17v.5"/></svg>'
	};
	
	// Flatpak mode restrictions removed — with --filesystem=host, all
	// features (drag-and-drop, clipboard paste, custom output folder)
	// work identically to the native build.

    // ═══════════════════════════════════════════════════════════════
    //  INITIALISATION
    // ═══════════════════════════════════════════════════════════════
    document.addEventListener('DOMContentLoaded', async () => {
      const savedConfig = await loadConfig();
      await loadThemes(savedConfig);
      setupSplitter();
      setupQueueButtons();
      setupSettingsListeners();
      setupProfiles(savedConfig?.firstRun);
      setupBottomPanel();
      setupLogFilters();
      setupContextMenu();
      setupDragAndDrop();
      setupClipboardPaste();
      setupKeyboardShortcuts();
      setupDragReorder();
      setupColumnResize();
      setupTooltips();
      setupModalButtons();
      setupBottomButtons();
      await listenTauriEvents();
      // Replays log lines emitted before the listener existed
      await invoke('attach_log_listener');

      // In case encoder detection completed before listeners were ready
      const alreadyDone = await invoke('get_encoder_detection_status');
      if (alreadyDone) {
        try {
          const [ve] = await invoke('get_detected_encoders');
          videoEncoders = ve;
          updateEncoderSummary();
          encoderDetectionDone = true;
          if (chkPrecision.checked) applyPrecisionMode();
          updateBatchButtons();
        } catch (e) {
          console.warn('Encoder fetch error:', e);
        }
      } else {
        // In case ffmpeg-missing fired before listeners were ready
        const ffmpegMissing = await invoke('get_ffmpeg_missing_status');
        if (ffmpegMissing) {
          encoderSummary.textContent = 'ffmpeg not found';
          const modal = document.querySelector('#modal-ffmpeg-missing');
          modal.classList.add('visible');
          trapFocusInModal(modal);

          document.querySelector('#ffmpeg-dl-yes').onclick = async () => {
            releaseFocusTrap(modal);
            modal.classList.remove('visible');
            encoderSummary.textContent = 'Downloading ffmpeg...';
            try {
              await invoke('download_ffmpeg');
            } catch (e) {
              encoderSummary.textContent = 'Download failed: ' + e;
              const body = document.querySelector('#ffmpeg-missing-body');
              body.textContent = 'Download failed: ' + e + '. You can install ffmpeg manually and restart the app.';
              modal.classList.add('visible');
            }
          };

          document.querySelector('#ffmpeg-dl-no').onclick = () => {
            releaseFocusTrap(modal);
            modal.classList.remove('visible');
            encoderSummary.textContent = 'ffmpeg not found - install ffmpeg and restart';
          };
        }
      }
    });

    // ── Load persisted config from backend ─────────────────────────
    async function loadConfig() {
      try {
        const cfg = await invoke('get_config');
        numBitrate.value = cfg.targetBitrate || 4;
        setPeakMultiplier(cfg.peakMultiplier || 1.5);
        numQpI.value = cfg.qpI ?? 20;
        numQpP.value = cfg.qpP ?? 22;
        numCrf.value = cfg.crf ?? 20;
        chkHdr.checked = cfg.hdr || false;
        chkPrecision.checked = cfg.precisionMode || false;
		chkPreserveAv1.checked = cfg.preserveAv1 || false;
        chkCompat.checked = cfg.compatibilityMode || false;
        selFullColour.value = cfg.fullColour || 'ask';
        selInterlaced.value = cfg.interlaced || 'ask';
        selDataLoss.value = cfg.dataLoss || 'ask';
        // Enforce mutual exclusion on load (compat wins if both are saved)
        if (chkCompat.checked) {
          chkPreserveAv1.checked = false;
          chkHdr.checked = false;
        }
        numThreads.value = cfg.threads ?? 0;
        chkLowPriority.checked = cfg.lowPriority || false;
        txtOutputFolder.value = cfg.outputFolder || 'output';
        setOutputMode(cfg.outputMode || 'folder');
        chkOverwrite.checked = cfg.overwrite || false;
        chkDeleteSource.checked = cfg.deleteSource || false;
        skipReplaceConfirm = cfg.skipReplaceConfirm === true;
        chkSaveLog.checked = cfg.saveLog || false;
        chkToast.checked = cfg.showToast || false;
        chkAutoClear.checked = cfg.autoClearCompleted || false;
        chkForceLocal.checked = cfg.forceLocal || false;
        selPostAction.value = cfg.postAction || 'None';
        toggleCustomCommand();
        txtCustomCmd.value = cfg.postCommand || '';
        numCountdown.value = cfg.postCountdown || 0;
        if (cfg.logDrawerOpen) {
          bottomPanelBody.classList.add('open');
          bottomPanelArrow.textContent = '\u25BC';
        }
        // Restore rate control mode
        const rcMode = cfg.rateControlMode || 'QP';
        setRateControlMode(rcMode);
        return cfg;
      } catch (e) {
        console.warn('Could not load config:', e);
        return null;
      }
    }

    // ── Persist config (debounced) ─────────────────────────────────
    function scheduleConfigSave() {
      if (saveDebounce) clearTimeout(saveDebounce);
      saveDebounce = setTimeout(async () => {
        try {
          await invoke('save_config', {
            config: {
              theme: selTheme.value || 'Default Dark',
              outputFolder: txtOutputFolder.value,
              outputMode: getOutputMode(),
              outputContainer: 'auto',
              overwrite: chkOverwrite.checked,
              deleteSource: chkDeleteSource.checked,
              skipReplaceConfirm,
              saveLog: chkSaveLog.checked,
              showToast: chkToast.checked,
              autoClearCompleted: chkAutoClear.checked,
              forceLocal: chkForceLocal.checked,
              postAction: selPostAction.value,
              postCountdown: parseInt(numCountdown.value, 10) || 0,
              postCommand: txtCustomCmd.value,
              targetBitrate: parseInt(numBitrate.value, 10) || 4,
              peakMultiplier: getCurrentPeakMultiplier(),
              qpI: parseInt(numQpI.value, 10) || 20,
              qpP: parseInt(numQpP.value, 10) || 22,
              crf: parseInt(numCrf.value, 10) || 20,
              rateControlMode: getCurrentRcMode(),
              hdr: chkHdr.checked,
              precisionMode: chkPrecision.checked,
			  compatibilityMode: chkCompat.checked,
              preserveAv1: chkPreserveAv1.checked,
              fullColour: selFullColour.value,
              interlaced: selInterlaced.value,
              dataLoss: selDataLoss.value,
              threads: parseInt(numThreads.value, 10) || 0,
              lowPriority: chkLowPriority.checked,
              logDrawerOpen: bottomPanelBody.classList.contains('open'),
            }
          });
        } catch (e) {
          console.warn('Config save failed:', e);
        }
      }, 600);
    }

    // ═══════════════════════════════════════════════════════════════
    //  THEMING (§3)
    // ═══════════════════════════════════════════════════════════════
    async function loadThemes(savedConfig) {
      try {
        themes = await invoke('get_themes');
        selTheme.innerHTML = '';
        for (const t of themes) {
          const opt = document.createElement('option');
          opt.value = t.name;
          opt.textContent = t.name;
          selTheme.appendChild(opt);
        }
        // Restore saved theme from the config already loaded
        if (savedConfig && savedConfig.theme && themes.find(t => t.name === savedConfig.theme)) {
          selTheme.value = savedConfig.theme;
        }
        applyTheme(selTheme.value);
      } catch (e) {
        console.warn('Could not load themes:', e);
      }
    }

// ── Theme colour derivation ─────────────────────────────────
    // New themes only need 6 keys: background, surface, text,
    // primary, success, error. Everything else is derived here.
    // Legacy themes with the old keys still work - any explicitly
    // provided key overrides the derived value.

    function applyTheme(name) {
      const theme = themes.find(t => t.name === name);
      if (!theme) return;
      const c = theme.colors;
      const root = document.documentElement;

      // ── Read the 6 core values (with legacy fallbacks) ──
      const bg      = c['background'] || c['base-100'] || '#1E1E1E';
      const surface = c['surface']    || c['base-300'] || '#373737';
      const text    = c['text']       || c['base-content'] || '#DCDCDC';
      const primary = c['primary']    || '#0078D7';
      const success = c['success']    || '#4ade80';
      const error   = c['error']      || '#f87171';

      const light = isLightColor(bg);

      // ── Derive all variables ──
      // Helpers produce values only if the theme didn't explicitly set them.
      // This lets power users override any derived value in their JSON.
      const derived = {};

      // Core
      derived['background']     = bg;
      derived['surface']        = surface;
      derived['text']           = text;
      derived['primary']        = primary;
      derived['success']        = success;
      derived['error']          = error;

      // Surface hierarchy
      derived['surface-dim']    = c['surface-dim']    || blendHex(surface, bg, 0.5);
      derived['surface-bright'] = c['surface-bright'] || shiftBrightness(surface, light ? -0.08 : 0.08);
      derived['text-muted']     = c['text-muted']     || c['secondary'] || hexToRgba(text, 0.65);
      derived['accent']         = c['accent']         || primary;

      // Row tints - muted overlays of semantic colours onto the background
      derived['row-info']       = c['row-info']       || c['info']    || blendHex(primary, bg, 0.15);
      derived['row-done']       = c['row-done']       || overlayOnBg(success, bg, light);
      derived['row-encoding']   = c['row-encoding']   || c['warning'] || shiftBrightness(surface, light ? -0.04 : 0.04);
      derived['row-failed']     = c['row-failed']     || overlayOnBg(error, bg, light);
      derived['row-cancelled']  = c['row-cancelled']  || blendHex(derived['row-failed'], derived['row-encoding'], 0.5);

      // Progress bar
      derived['progress-fill']  = c['progress-fill']  || derived['row-done'];
      derived['progress-bg']    = c['progress-bg']    || derived['row-encoding'];

      // Icon / log colours (bright, full saturation)
      derived['icon-done']      = c['icon-done']      || c['status-done']      || success;
      derived['icon-failed']    = c['icon-failed']    || c['status-failed']    || error;
      derived['icon-cancelled'] = c['icon-cancelled'] || c['status-cancelled'] || '#fb923c';
      derived['log-result']     = c['log-result']     || derived['icon-done'];
      derived['log-warn']       = c['log-warn']       || derived['icon-cancelled'];
      derived['log-error']      = c['log-error']      || derived['icon-failed'];
      derived['log-detect']     = c['log-detect']     || c['status-detect'] || '#a78bfa';
      derived['log-file']       = c['log-file']       || '#7dd3fc';
      derived['log-text']       = c['log-text']       || '#8BC88B';
      derived['log-cmd']        = c['log-cmd']        || (light ? '#6b7280' : '#7a8090');
      derived['text-on-primary'] = c['text-on-primary'] || bestTextOn(primary);

      // ── Apply all to :root (with colour validation) ──
      const isValidCssColor = (v) => {
        if (typeof v !== 'string') return false;
        if (/^#[0-9a-fA-F]{3,8}$/.test(v)) return true;
        if (/^rgba?\(\s*\d/.test(v)) return true;
        return false;
      };
      for (const [key, value] of Object.entries(derived)) {
        if (isValidCssColor(value)) {
          root.style.setProperty(`--${key}`, value);
        }
      }

      // Also apply any extra keys from the theme JSON that we didn't
      // derive (forward-compatibility for future variables).
      for (const [key, value] of Object.entries(c)) {
        if (!(key in derived) && isValidCssColor(value)) {
          root.style.setProperty(`--${key}`, value);
        }
      }

      // Colour-scheme for native form controls
      root.style.colorScheme = light ? 'light' : 'dark';

      // Glass tokens - adapt to theme lightness
      if (light) {
        root.style.setProperty('--glass-bg', 'rgba(255, 255, 255, 0.55)');
        root.style.setProperty('--glass-border', 'rgba(0, 0, 0, 0.08)');
        root.style.setProperty('--glass-input-bg', 'rgba(0, 0, 0, 0.04)');
        root.style.setProperty('--glass-th-bg', 'rgba(255, 255, 255, 0.8)');
        root.style.setProperty('--glass-hover', 'rgba(0, 0, 0, 0.04)');
        root.style.setProperty('--glass-toggle-bg', 'rgba(0, 0, 0, 0.04)');
        root.style.setProperty('--glass-log-bg', 'rgba(20, 20, 20, 0.95)');
        root.style.setProperty('--glass-strip-bg', 'rgba(255, 255, 255, 0.6)');
        root.style.setProperty('--glass-overlay-bg', 'rgba(255, 255, 255, 0.92)');
      } else {
        root.style.setProperty('--glass-bg', 'rgba(40, 40, 40, 0.65)');
        root.style.setProperty('--glass-border', 'rgba(255, 255, 255, 0.06)');
        root.style.setProperty('--glass-input-bg', 'rgba(55, 55, 55, 0.5)');
        root.style.setProperty('--glass-th-bg', 'rgba(55, 55, 55, 0.9)');
        root.style.setProperty('--glass-hover', 'rgba(255, 255, 255, 0.08)');
        root.style.setProperty('--glass-toggle-bg', 'rgba(55, 55, 55, 0.4)');
        root.style.setProperty('--glass-log-bg', 'rgba(8, 8, 8, 0.9)');
        root.style.setProperty('--glass-strip-bg', 'rgba(40, 40, 40, 0.7)');
        root.style.setProperty('--glass-overlay-bg', 'rgba(40, 40, 40, 0.92)');
      }

      // Update SVG status icons with themed colours.
      // Sanitise colour values to prevent attribute injection from malicious themes.
      const safeColour = (c) => String(c).replace(/[^a-zA-Z0-9#(),.\s%]/g, '');
      STATUS_ICONS.done = `<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="${safeColour(derived['icon-done'])}" stroke-width="2.5"><path d="M5 13l4 4L19 7"/></svg>`;
      STATUS_ICONS.failed = `<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="${safeColour(derived['icon-failed'])}" stroke-width="2.5"><path d="M6 6l12 12M18 6L6 18"/></svg>`;
      STATUS_ICONS.cancelled = `<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="${safeColour(derived['icon-cancelled'])}" stroke-width="2.5"><circle cx="12" cy="12" r="9"/><line x1="9" y1="9" x2="15" y2="15"/></svg>`;
    }

    // ── Colour helper functions ──────────────────────────────────

    // Quick luminance check: returns true if the hex colour is closer
    // to white than black.
    function isLightColor(hex) {
      const c = hex.replace('#', '');
      const r = parseInt(c.substring(0, 2), 16);
      const g = parseInt(c.substring(2, 4), 16);
      const b = parseInt(c.substring(4, 6), 16);
      return (r * 299 + g * 587 + b * 114) / 1000 > 128;
    }

    // Parse hex to [r, g, b]
    function hexToRgb(hex) {
      const c = hex.replace('#', '');
      return [
        parseInt(c.substring(0, 2), 16),
        parseInt(c.substring(2, 4), 16),
        parseInt(c.substring(4, 6), 16),
      ];
    }

    // [r, g, b] to hex
    function rgbToHex(r, g, b) {
      const clamp = v => Math.max(0, Math.min(255, Math.round(v)));
      return '#' + [clamp(r), clamp(g), clamp(b)]
        .map(v => v.toString(16).padStart(2, '0')).join('');
    }

    // Hex to rgba() string
    function hexToRgba(hex, alpha) {
      const [r, g, b] = hexToRgb(hex);
      return `rgba(${r}, ${g}, ${b}, ${alpha})`;
    }

    // Blend two hex colours: result = a * t + b * (1-t)
    function blendHex(a, b, t) {
      const [ar, ag, ab] = hexToRgb(a);
      const [br, bg, bb] = hexToRgb(b);
      return rgbToHex(
        ar * t + br * (1 - t),
        ag * t + bg * (1 - t),
        ab * t + bb * (1 - t),
      );
    }

    // Shift brightness by a factor (-1 to 1). Positive = lighter, negative = darker.
    function shiftBrightness(hex, amount) {
      const [r, g, b] = hexToRgb(hex);
      const shift = amount * 255;
      return rgbToHex(r + shift, g + shift, b + shift);
    }

    // Overlay a bright colour onto a background at low opacity to produce a muted tint.
    // For dark themes: 15% overlay. For light themes: 12% overlay.
    function overlayOnBg(colour, bg, isLight) {
      const alpha = isLight ? 0.12 : 0.15;
      return blendHex(colour, bg, alpha);
    }

    // WCAG relative luminance of a hex colour (sRGB).
    function relLuminance(hex) {
      const lin = v => {
        v /= 255;
        return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
      };
      const [r, g, b] = hexToRgb(hex);
      return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
    }

    // Pick black or white for the strongest contrast on a background colour,
    // so text on the primary/accent passes WCAG AA regardless of theme hue.
    function bestTextOn(hex) {
      const L = relLuminance(hex);
      const onWhite = 1.05 / (L + 0.05);
      const onBlack = (L + 0.05) / 0.05;
      return onWhite >= onBlack ? '#ffffff' : '#000000';
    }

    for (const el of [selFullColour, selInterlaced, selDataLoss]) {
      el.addEventListener('change', scheduleConfigSave);
    }

    selTheme.addEventListener('change', () => {
      applyTheme(selTheme.value);
      scheduleConfigSave();
    });

    // ═══════════════════════════════════════════════════════════════
    //  SPLITTER (§4.1)
    // ═══════════════════════════════════════════════════════════════
    let settingsPanelCollapsed = false;

    function setupSplitter() {
      const splitter = $('#splitter');
      const splitterToggle = $('#splitter-toggle');
      const leftPanel = $('#left-panel');
      const rightPanel = $('#right-panel');
      const mainArea = $('#main-area');
      let dragging = false;

      // Read the CSS min/max constraints on the right panel
      const rpStyle = getComputedStyle(rightPanel);
      const rightMinW = parseInt(rpStyle.minWidth, 10) || 280;
      const rightMaxW = parseInt(rpStyle.maxWidth, 10) || 520;

      // ── Splitter drag ──
      splitter.addEventListener('mousedown', (e) => {
        if (settingsPanelCollapsed) return;
        if (e.target === splitterToggle || splitterToggle.contains(e.target)) return;
        dragging = true;
        splitter.classList.add('dragging');
        e.preventDefault();
      });

      document.addEventListener('mousemove', (e) => {
        if (!dragging) return;
        const rect = mainArea.getBoundingClientRect();
        const offset = e.clientX - rect.left;
        const minLeft = 220;
        // Clamp so right panel stays between its min and max width
        const maxLeft = rect.width - rightMinW - 5;
        const minLeftFromMax = rect.width - rightMaxW - 5;
        const clamped = Math.max(Math.max(minLeft, minLeftFromMax), Math.min(maxLeft, offset));
        leftPanel.style.flex = 'none';
        leftPanel.style.width = clamped + 'px';
      });

      document.addEventListener('mouseup', () => {
        if (dragging) {
          dragging = false;
          splitter.classList.remove('dragging');
        }
      });

      // ── Toggle button ──
      splitterToggle.addEventListener('click', (e) => {
        e.stopPropagation();
        settingsPanelCollapsed = !settingsPanelCollapsed;

        if (settingsPanelCollapsed) {
          rightPanel.classList.add('collapsed');
          splitterToggle.innerHTML = '&#x25C0;';
          splitterToggle.title = 'Show settings panel';
          splitterToggle.setAttribute('aria-label', 'Show settings panel');
          leftPanel.style.flex = '1';
          leftPanel.style.width = '';
        } else {
          rightPanel.classList.remove('collapsed');
          splitterToggle.innerHTML = '&#x25B6;';
          splitterToggle.title = 'Hide settings panel';
          splitterToggle.setAttribute('aria-label', 'Hide settings panel');
          // Let flex layout restore the split naturally
          leftPanel.style.flex = 'none';
          const mainRect = mainArea.getBoundingClientRect();
          // Default to giving the right panel ~480px
          const desiredRight = Math.min(rightMaxW, Math.max(rightMinW, 480));
          leftPanel.style.width = (mainRect.width - desiredRight - 5) + 'px';
        }
      });

      // ── Window resize - clamp left panel so right panel stays within min/max ──
      let resizeDebounce;
      window.addEventListener('resize', () => {
        clearTimeout(resizeDebounce);
        resizeDebounce = setTimeout(() => {
          if (settingsPanelCollapsed) return;
          if (!leftPanel.style.width) return;
          const mainRect = mainArea.getBoundingClientRect();
          let currentLeft = parseInt(leftPanel.style.width, 10);
          const maxLeft = mainRect.width - rightMinW - 5;
          const minLeft = mainRect.width - rightMaxW - 5;
          const clamped = Math.max(220, Math.max(minLeft, Math.min(maxLeft, currentLeft)));
          if (clamped !== currentLeft) {
            leftPanel.style.width = clamped + 'px';
          }
        }, 100);
      });
    }

    // ═══════════════════════════════════════════════════════════════
    //  FILE QUEUE (§5)
    // ═══════════════════════════════════════════════════════════════

    // ── Render queue table ──
    // Differential update: only rebuilds rows whose data has changed,
    // and only updates cells within a row if the underlying values differ.
    // Falls back to a full rebuild when the row count changes.
    function renderQueue() {
      // What the queue holds decides which encoders the line names. Until they
      // are detected it shows the detection's own message.
      if (videoEncoders.length > 0) updateEncoderSummary();
      const existingRows = queueBody.children;

      // Full rebuild needed if row count changed
      if (existingRows.length !== queueData.length) {
        fullRenderQueue();
        return;
      }

      // Read settings once for target bitrate labels (#6)
      const settings = getTargetBitrateSettings();

      // Differential update - patch only what changed
      for (let i = 0; i < queueData.length; i++) {
        const item = queueData[i];
        const tr = existingRows[i];
        const statusLower = (item.status || 'pending').toLowerCase();

        // Update row class
        const wantClass = `status-${statusLower}` + (selectedRows.has(i) ? ' selected' : '');
        if (tr.className !== wantClass) {
          tr.className = wantClass;
          // Clear any leftover progress fill when status changes
          tr.style.removeProperty('--encode-progress');
        }

        // Cell 0: checkbox
        const cb = tr.children[0] && tr.children[0].firstChild;
        if (cb && cb.checked !== selectedRows.has(i)) {
          cb.checked = selectedRows.has(i);
        }

        // Cell 1: filename
        const c1 = tr.children[1];
        if (c1.textContent !== item.fileName) {
          c1.textContent = item.fileName;
          c1.title = item.fullPath || item.fileName;
        }

        // Cell 2: size
        const sizeText = formatBytes(item.sourceBytes);
        const c2 = tr.children[2];
        if (c2.textContent !== sizeText) c2.textContent = sizeText;

        // Cell 3: compressed (est.)
        const estText = formatEstimatedSize(item, settings);
        const c3 = tr.children[3];
        if (c3.textContent !== estText) c3.textContent = estText;

        // Cell 4: resolution
        const resText = (item.videoWidth && item.videoHeight)
          ? `${item.videoWidth}x${item.videoHeight}` : '';
        const c4 = tr.children[4];
        if (c4.textContent !== resText) c4.textContent = resText;

        // Cell 5: HDR type
        const hdrText = hdrTypeLabel(item);
        const c5 = tr.children[5];
        if (c5.textContent !== hdrText) c5.textContent = hdrText;

        // Cell 6: source bitrate
        const srcText = item.videoBitrateMbps > 0
          ? `${item.videoBitrateMbps.toFixed(2)} Mbps` : '';
        const c6 = tr.children[6];
        if (c6.textContent !== srcText) c6.textContent = srcText;

        // Cell 7: target bitrate
        const tgtText = computeTargetBitrateLabel(item, settings);
        const c7 = tr.children[7];
        if (c7.textContent !== tgtText) c7.textContent = tgtText;

        // Cell 8: status badge
        const c8 = tr.children[8];
        const badge = c8.firstChild;
        if (badge) {
          const currentStatus = tr.dataset.status || '';
          if (currentStatus !== statusLower) {
            const icon = STATUS_ICONS[statusLower] || '';
            badge.innerHTML = '';
            if (icon) {
              const iconSpan = document.createElement('span');
              iconSpan.className = 'status-icon';
              iconSpan.innerHTML = icon;
              badge.appendChild(iconSpan);
            }
            badge.appendChild(document.createTextNode(statusLabel(item.status)));
            tr.dataset.status = statusLower;
          }
        }

        // Keep the compact (narrow-width) summary in sync on the filename cell
        const compact = compactRowSummary(item);
        const nameCell = tr.children[1];
        if (nameCell && nameCell.dataset.compact !== compact) nameCell.dataset.compact = compact;
      }
      updateBatchButtons();
    }

    // Resolution / HDR / source-bitrate, joined for the compact secondary line
    // shown under the filename when those columns collapse at narrow widths.
    function compactRowSummary(item) {
      const parts = [];
      if (item.videoWidth && item.videoHeight) parts.push(`${item.videoWidth}x${item.videoHeight}`);
      const hdr = hdrTypeLabel(item);
      if (hdr) parts.push(hdr);
      if (item.videoBitrateMbps > 0) parts.push(`${item.videoBitrateMbps.toFixed(2)} Mbps`);
      return parts.join(' · ');
    }

    // ── Full queue rebuild (used when row count changes) ──
    function fullRenderQueue() {
	// Toggle empty-state placeholder
      const emptyState = $('#queue-empty-state');
      if (emptyState) {
        emptyState.classList.toggle('visible', queueData.length === 0);
      }
	  
      const fragment = document.createDocumentFragment();
      const settings = getTargetBitrateSettings(); // read DOM once (#6)
      for (let i = 0; i < queueData.length; i++) {
        const item = queueData[i];
        const tr = document.createElement('tr');
        const statusLower = (item.status || 'pending').toLowerCase();
        tr.className = `status-${statusLower}`;
        if (selectedRows.has(i)) tr.classList.add('selected');
        tr.dataset.index = i;
        tr.dataset.status = statusLower;
		if (statusLower === 'encoding' && i === currentEncodingIndex && currentEncodeProgress) {
          tr.style.setProperty('--encode-progress', currentEncodeProgress);
        }

        // Checkbox
        const tdCheck = document.createElement('td');
        tdCheck.className = 'col-check';
        const cb = document.createElement('input');
        cb.type = 'checkbox';
        cb.checked = selectedRows.has(i);
        cb.setAttribute('aria-label', 'Select ' + item.fileName);
        tdCheck.appendChild(cb);
        tr.appendChild(tdCheck);

        // Filename
        const tdName = document.createElement('td');
        tdName.title = item.fullPath || item.fileName;
        tdName.textContent = item.fileName;
        tdName.dataset.compact = compactRowSummary(item);
        tr.appendChild(tdName);
		
		// Size
        const tdSize = document.createElement('td');
        tdSize.textContent = formatBytes(item.sourceBytes);
        tr.appendChild(tdSize);

        // Compressed (est.)
        const tdEst = document.createElement('td');
        tdEst.textContent = formatEstimatedSize(item, settings);
        tr.appendChild(tdEst);

        // Resolution
        const tdRes = document.createElement('td');
        tdRes.textContent = (item.videoWidth && item.videoHeight)
          ? `${item.videoWidth}x${item.videoHeight}` : '';
        tr.appendChild(tdRes);

        // HDR type
        const tdHdr = document.createElement('td');
        tdHdr.textContent = hdrTypeLabel(item);
        tr.appendChild(tdHdr);

        // Source bitrate
        const tdSrc = document.createElement('td');
        tdSrc.textContent = item.videoBitrateMbps > 0
          ? `${item.videoBitrateMbps.toFixed(2)} Mbps` : '';
        tr.appendChild(tdSrc);

        // Target bitrate (§5.7)
        const tdTgt = document.createElement('td');
        tdTgt.textContent = computeTargetBitrateLabel(item, settings);
        tr.appendChild(tdTgt);

        // Status badge
        const tdStatus = document.createElement('td');
        const badge = document.createElement('span');
        badge.className = 'status-badge';
        const icon = STATUS_ICONS[statusLower] || '';
        if (icon) {
          const iconSpan = document.createElement('span');
          iconSpan.className = 'status-icon';
          iconSpan.innerHTML = icon;
          badge.appendChild(iconSpan);
        }
        badge.appendChild(document.createTextNode(statusLabel(item.status)));
        tdStatus.appendChild(badge);
        tr.appendChild(tdStatus);
        fragment.appendChild(tr);
      }
      queueBody.innerHTML = '';
      queueBody.appendChild(fragment);

      // Attach a single delegated click handler on the tbody
      // (re-attached on full rebuild since innerHTML clears it)
      queueBody.onclick = handleQueueRowClick;

      // Double-click to open source file in default player
      queueBody.ondblclick = (e) => {
        const tr = e.target.closest('tr');
        if (!tr) return;
        const i = parseInt(tr.dataset.index, 10);
        if (!isNaN(i) && i < queueData.length) {
          invoke('open_file', { path: queueData[i].fullPath }).catch(err => {
            console.error('Double-click open error:', err);
          });
        }
      };

	  updateBatchButtons();
    }

    // ── Delegated row click handler - toggles selection without full rebuild ──
    let reorderJustCompleted = false;

    function handleQueueRowClick(e) {
      // Skip selection change if a reorder drag just ended
      if (reorderJustCompleted) {
        reorderJustCompleted = false;
        return;
      }
      const tr = e.target.closest('tr');
      if (!tr) return;
      const i = parseInt(tr.dataset.index, 10);
      if (isNaN(i)) return;

      const isCheckbox = e.target.tagName === 'INPUT' && e.target.type === 'checkbox';

      const previousSelection = new Set(selectedRows);

      if (e.shiftKey && selectedRows.size > 0) {
        // Safe max without spread - avoids stack overflow at 50k+ items (#9)
        let last = -1;
        for (const r of selectedRows) { if (r > last) last = r; }
        const lo = Math.min(last, i);
        const hi = Math.max(last, i);
        for (let r = lo; r <= hi; r++) selectedRows.add(r);
      } else if (isCheckbox || e.ctrlKey || e.metaKey) {
        // Checkbox click or ctrl+click: toggle individual selection
        if (selectedRows.has(i)) selectedRows.delete(i);
        else selectedRows.add(i);
      } else {
        selectedRows.clear();
        selectedRows.add(i);
      }

      // Only toggle rows whose selection state actually changed (#8)
      const rows = queueBody.children;
      // Rows that were selected before but aren't now
      for (const r of previousSelection) {
        if (!selectedRows.has(r) && r < rows.length) {
          rows[r].classList.remove('selected');
          const cb = rows[r].children[0] && rows[r].children[0].firstChild;
          if (cb) cb.checked = false;
        }
      }
      // Rows that are selected now but weren't before
      for (const r of selectedRows) {
        if (!previousSelection.has(r) && r < rows.length) {
          rows[r].classList.add('selected');
          const cb = rows[r].children[0] && rows[r].children[0].firstChild;
          if (cb) cb.checked = true;
        }
      }

      // Sync select-all checkbox
      syncSelectAll();
    }

    const selectAllCheckbox = $('#select-all');

    function syncSelectAll() {
      if (queueData.length === 0) {
        selectAllCheckbox.checked = false;
        selectAllCheckbox.indeterminate = false;
      } else if (selectedRows.size === queueData.length) {
        selectAllCheckbox.checked = true;
        selectAllCheckbox.indeterminate = false;
      } else if (selectedRows.size > 0) {
        selectAllCheckbox.checked = false;
        selectAllCheckbox.indeterminate = true;
      } else {
        selectAllCheckbox.checked = false;
        selectAllCheckbox.indeterminate = false;
      }
    }

    selectAllCheckbox.addEventListener('change', () => {
      const rows = queueBody.children;
      if (selectAllCheckbox.checked) {
        for (let i = 0; i < queueData.length; i++) {
          selectedRows.add(i);
          if (rows[i]) {
            rows[i].classList.add('selected');
            const cb = rows[i].children[0] && rows[i].children[0].firstChild;
            if (cb) cb.checked = true;
          }
        }
      } else {
        selectedRows.clear();
        for (let i = 0; i < rows.length; i++) {
          rows[i].classList.remove('selected');
          const cb = rows[i].children[0] && rows[i].children[0].firstChild;
          if (cb) cb.checked = false;
        }
      }
      selectAllCheckbox.indeterminate = false;
    });

    // ── Cached settings for target bitrate computation (#6) ──
    function getTargetBitrateSettings() {
      return {
        target: parseFloat(numBitrate.value) || 4,
        peakMultiplier: getCurrentPeakMultiplier(),
        qpI: parseInt(numQpI.value, 10) || 20,
        qpP: parseInt(numQpP.value, 10) || 22,
        crf: parseInt(numCrf.value, 10) || 20,
        rcMode: getCurrentRcMode(),
        compat: chkCompat.checked,
        targetCodecFamily: chkCompat.checked ? 'h264' : 'hevc',
      };
    }
	
	// ── HDR type label from queue item ──
    function hdrTypeLabel(item) {
      if (item.doviProfile != null) {
        return 'DV' + item.doviProfile;
      }
      if (item.hasHdr10plus) return 'HDR10+';
      if (item.isHdr) {
        const ct = (item.colorTransfer || '').toLowerCase();
        if (ct === 'arib-std-b67') return 'HLG';
        return 'HDR10';
      }
      return 'SDR';
    }

	// ── Human-readable file size ──
    function formatBytes(n) {
      if (!n || n <= 0) return '-';
      if (n >= 1000000000) return (n / 1000000000).toFixed(2) + ' GB';
      return (n / 1000000).toFixed(1) + ' MB';
    }

    // Compatibility mode copies only what it would write: 8-bit 4:2:0 H.264 in SDR.
    function compatReencodes(item, settings) {
      if (!settings.compat) return false;
      const codec = (item.videoCodec || '').toLowerCase();
      return codec !== 'h264' || item.isHdr || !['yuv420p', 'yuvj420p'].includes(item.pixFmt);
    }

    // ── Target bitrate label (§5.7) ──
    function computeTargetBitrateLabel(item, settings) {
      const mbps = item.videoBitrateMbps;
      const sourceCodec = (item.videoCodec || '').toLowerCase();
      // Codecs that cannot be stream-copied into MKV/MP4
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

// ── Estimated output size (§2.4.0 Phase 1) ──
    // Returns { bytes: number, approx: boolean } or null if not estimable.
    // approx=true means CQP/CRF: prefix display with "~".
    function computeEstimatedSize(item, settings) {
      if (!item.sourceBytes || item.sourceBytes <= 0) return null;

      const mbps = item.videoBitrateMbps;
      const sourceCodec = (item.videoCodec || '').toLowerCase();
      const isNonCopyable = ['gif', 'apng', 'mjpeg', 'webp'].includes(sourceCodec);

      // Have file size but no probe data yet
      if (!mbps || mbps <= 0) {
        if (!item.videoCodec) return null;
        // Probed but zero bitrate (image sequence) - quality-based encode
        return { bytes: item.sourceBytes, approx: true };
      }

      const isSameCodec = sourceCodec === settings.targetCodecFamily;

      if (mbps > settings.target * 1.15 || (mbps > settings.target && !isSameCodec)) {
        // VBR decision
        const estimatedBytes = (settings.target * 1000000 * item.durationSecs) / 8;
        return { bytes: Math.round(estimatedBytes), approx: false };
      } else if (isNonCopyable || compatReencodes(item, settings)) {
        // CQP/CRF for what cannot be copied
        return { bytes: item.sourceBytes, approx: true };
      } else if (mbps > 0) {
        // Copy decision
        return { bytes: item.sourceBytes, approx: false };
      }

      return null;
    }

    // ── Format estimated size for display ──
    function formatEstimatedSize(item, settings) {
      const est = computeEstimatedSize(item, settings);
      if (!est) return '-';
      const formatted = formatBytes(est.bytes);
      return est.approx ? '~' + formatted : formatted;
    }

    // ── Update all target bitrate labels (#11: uses .children not querySelectorAll) ──
    function refreshTargetBitrates() {
      const rows = queueBody.children;
      const settings = getTargetBitrateSettings();
      for (let i = 0; i < rows.length && i < queueData.length; i++) {
        const td = rows[i].children[7];
        if (td) td.textContent = computeTargetBitrateLabel(queueData[i], settings);
      }
    }

// ── Update all estimated size labels (same trigger path as target bitrates) ──
    function refreshEstimatedSizes() {
      const rows = queueBody.children;
      const settings = getTargetBitrateSettings();
      for (let i = 0; i < rows.length && i < queueData.length; i++) {
        const td = rows[i].children[3];
        if (td) td.textContent = formatEstimatedSize(queueData[i], settings);
      }
    }

    // ── Debounced variant - coalesces rapid settings changes into one DOM walk ──
    function scheduleRefreshTargetBitrates() {
      if (targetBitrateDebounce) clearTimeout(targetBitrateDebounce);
      targetBitrateDebounce = setTimeout(() => {
        refreshTargetBitrates();
        refreshEstimatedSizes();
      }, 50);
    }

    // ── Debounced queue refresh - coalesces rapid fetch+render cycles ──
    // Multiple sources (probeFileAt completions, Tauri events) can all
    // request a queue refresh within milliseconds of each other. This
    // collapses them into a single IPC call + render.
    function scheduleQueueRefresh() {
      if (queueRefreshDebounce) clearTimeout(queueRefreshDebounce);
      queueRefreshDebounce = setTimeout(async () => {
        await fetchQueue();
        renderQueue();
        checkHdrAuto();
		checkAv1Auto();
      }, 80);
	}

    // ── Debounced render-only (no IPC) ──
    // Used by delta events (queue-item-probed) that already patch
    // queueData locally — we just need a single coalesced renderQueue()
    // call rather than one per event. Separate timer from
    // scheduleQueueRefresh so a pending delta-render doesn't cancel
    // an in-flight full refresh.
    let queueRenderDebounce = null;
    function scheduleQueueRender() {
      if (queueRenderDebounce) clearTimeout(queueRenderDebounce);
      queueRenderDebounce = setTimeout(() => {
        renderQueue();
        checkHdrAuto();
        checkAv1Auto();
      }, 80);
    }
	  
	  async function fetchQueue() {
      queueData = await invoke('get_queue');
      // The backend queue is a snapshot from before encoding started.
      // During a batch, the encoding item's status is only tracked on the
      // frontend via queue-item-updated events. Re-apply it after every
      // backend fetch so renders show the correct status.
      if (batchRunning && currentEncodingIndex >= 0 && currentEncodingIndex < queueData.length) {
        queueData[currentEncodingIndex].status = 'Encoding';
      }
    }

    // ── Add files via backend ──
    async function addFilesToQueue(paths) {
      if (!paths || paths.length === 0) return;
      try {
        const { startIndex, count } = await invoke('add_files_to_queue', { paths });
        // Re-fetch full queue to stay in sync
        await fetchQueue();
        renderQueue();
        // Probe newly-added items by index range - no path lookups (#2)
        for (let i = startIndex; i < startIndex + count; i++) {
          if (i < queueData.length && (queueData[i].status || '').toLowerCase() === 'pending') {
            probeFileAt(i);
          }
        }
      } catch (e) {
        console.error('addFilesToQueue error:', e);
      }
    }

    // ── Probe a single file (async, non-blocking) ──
    // The backend emits a queue-item-probed event on both success and
    // failure paths (#3c), carrying the post-probe row. That listener
    // patches queueData[index] and schedules the render, so we don't
    // need to refetch here. On invoke error (Rust command-level
    // failure, not probe failure), schedule a full refresh as a
    // belt-and-braces fallback in case the event never fired.
    async function probeFileAt(index) {
      try {
        await invoke('probe_file', { index });
      } catch (e) {
        console.warn(`Probe failed for index ${index}:`, e);
        scheduleQueueRefresh();
      }
    }

    // ── Auto-check HDR if any file is HDR (§6.1) ──
    function checkHdrAuto() {
      const anyHdr = queueData.some(item => item.isHdr);
      if (anyHdr && !chkHdr.checked) {
        chkHdr.checked = true;
        scheduleConfigSave();
      }
    }
	
	// ── Auto-check Preserve AV1 if any file is AV1 ──
    function checkAv1Auto() {
      const anyAv1 = queueData.some(item => (item.videoCodec || '').toLowerCase() === 'av1');
      if (anyAv1 && !chkPreserveAv1.checked && !chkCompat.checked) {
        chkPreserveAv1.checked = true;
        updateEncoderSummary();
        scheduleConfigSave();
      }
    }
	
    // ── Queue buttons ──
    function setupQueueButtons() {
      $('#btn-add-files').addEventListener('click', async () => {
        try {
          const selected = await dialogOpen({
            multiple: true,
            filters: [{
              name: 'Video / GIF Files',
              extensions: ['mkv','mp4','avi','ts','m2ts','wmv','mov','webm','m4v','gif']
            }]
          });
          if (selected) {
            const paths = Array.isArray(selected) ? selected : [selected];
            await addFilesToQueue(paths);
          }
        } catch (e) {
          console.error('File dialog error:', e);
        }
      });

      $('#btn-clear-all').addEventListener('click', async () => {
        if (batchRunning) return;
        try {
          await invoke('clear_all_queue');
          queueData = [];
          selectedRows.clear();
          renderQueue();
        } catch (e) {
          console.error('Clear all error:', e);
        }
      });
    }

    // ── Drag-and-drop (§5.1) ──
    function setupDragAndDrop() {
      const container = $('#queue-container');
      let dragCounter = 0;

      // Tauri v2 file drop events
      listen('tauri://drag-enter', () => {
        dragCounter++;
        dropOverlay.classList.add('visible');
      });

      listen('tauri://drag-leave', () => {
        dragCounter--;
        if (dragCounter <= 0) {
          dragCounter = 0;
          dropOverlay.classList.remove('visible');
        }
      });

      listen('tauri://drag-drop', async (event) => {
        dragCounter = 0;
        dropOverlay.classList.remove('visible');
        const paths = event.payload?.paths || event.payload;
        if (Array.isArray(paths) && paths.length > 0) {
          await addFilesToQueue(paths);
        }
      });

      // Browser-level fallback for platforms where Tauri native drag
      // events don't fire
      document.addEventListener('dragover', (e) => {
        e.preventDefault();
        e.dataTransfer.dropEffect = 'copy';
      });

      document.addEventListener('dragenter', () => {
        dragCounter++;
        dropOverlay.classList.add('visible');
      });

      document.addEventListener('dragleave', () => {
        dragCounter--;
        if (dragCounter <= 0) {
          dragCounter = 0;
          dropOverlay.classList.remove('visible');
        }
      });

      document.addEventListener('drop', (e) => {
        e.preventDefault();
        dragCounter = 0;
        dropOverlay.classList.remove('visible');
      });
    }

    // ── Clipboard paste (§5.1 / §15.4) ──
    // A file manager may put files on the clipboard as file:// URIs, and some
    // head the list with two lines of their own.
    function clipboardPaths(text) {
      let lines = text.split(/[\r\n]+/).map(s => s.trim()).filter(Boolean);
      if (lines[0] === 'x-special/nautilus-clipboard') lines = lines.slice(2);
      return lines.map(line => {
        const uri = /^file:\/\/(localhost)?(\/.*)$/.exec(line);
        if (!uri) return line;
        try {
          return decodeURIComponent(uri[2]);
        } catch {
          return uri[2];
        }
      });
    }

    function setupClipboardPaste() {
      document.addEventListener('keydown', async (e) => {
        if ((e.ctrlKey || e.metaKey) && e.key === 'v') {
          // Only paste into the queue area
          const active = document.activeElement;
          // A checkbox or radio button is an input with nothing to paste into.
          const typing = active && (active.tagName === 'TEXTAREA'
            || (active.tagName === 'INPUT' && active.type !== 'checkbox' && active.type !== 'radio'));
          if (typing) return;
          e.preventDefault();
          try {
            // WebKitGTK refuses navigator.clipboard here.
            const text = await invoke('plugin:clipboard-manager|read_text');
            if (text) {
              const paths = clipboardPaths(text);
              if (paths.length > 0) await addFilesToQueue(paths);
            }
          } catch (err) {
            console.warn('Clipboard paste failed:', err);
          }
        }
      });
    }

    // ── Keyboard shortcuts (§5.8) ──
    function setupKeyboardShortcuts() {
      document.addEventListener('keydown', async (e) => {
        // Ignore if focused on an input
        const active = document.activeElement;
        if (active && (active.tagName === 'INPUT' || active.tagName === 'TEXTAREA' || active.tagName === 'SELECT')) return;

        // Delete / Backspace - remove selected
        if ((e.key === 'Delete' || e.key === 'Backspace') && !batchRunning && selectedRows.size > 0) {
          e.preventDefault();
          try {
            await invoke('remove_queue_items', { indices: Array.from(selectedRows) });
            selectedRows.clear();
            await fetchQueue();
            renderQueue();
          } catch (err) {
            console.error('Delete key remove error:', err);
          }
          return;
        }

        // Ctrl+A - select all
        if ((e.ctrlKey || e.metaKey) && e.key === 'a') {
          e.preventDefault();
          selectedRows.clear();
          for (let i = 0; i < queueData.length; i++) selectedRows.add(i);
          // All rows need selected class - skip the has() check
          const rows = queueBody.children;
          for (let r = 0; r < rows.length; r++) {
            rows[r].classList.add('selected');
          }
          return;
        }

        // Ctrl+R - re-queue selected
        if ((e.ctrlKey || e.metaKey) && e.key === 'r' && !batchRunning && selectedRows.size > 0) {
          e.preventDefault();
          try {
            await invoke('requeue_items', { indices: Array.from(selectedRows) });
            await fetchQueue();
            renderQueue();
          } catch (err) {
            console.error('Requeue shortcut error:', err);
          }
          return;
        }
      });
    }

    // ── Drag reorder (§5.9) - mouse-event based ──
    // Tauri's native drag-drop handler intercepts HTML5 drag events, so
    // row reordering uses mousedown/mousemove/mouseup instead.
    let reorderActive = false;
    let reorderSourceIndex = null;
    let reorderStartY = 0;
    let reorderLastIndicator = null; // { index, position: 'above'|'below' }
    const REORDER_THRESHOLD = 5; // pixels before drag activates

    // ── Column resize handles (§5.9) ──
    function setupColumnResize() {
      const ths = document.querySelectorAll('#queue-table thead th');
      ths.forEach((th, i) => {
        // Skip checkbox column and filename column (flexible)
        if (i === 0 || i === 1) return;
        const handle = document.createElement('div');
        handle.className = 'col-resize-handle';
        th.appendChild(handle);

        let startX, startW;
        handle.addEventListener('mousedown', (e) => {
          e.preventDefault();
          e.stopPropagation();
          startX = e.clientX;
          startW = th.offsetWidth;
          handle.classList.add('active');
          // table-layout:fixed propagates th width to all td cells automatically
          const onMove = (ev) => {
            th.style.width = Math.max(30, startW + ev.clientX - startX) + 'px';
          };
          const onUp = () => {
            handle.classList.remove('active');
            document.removeEventListener('mousemove', onMove);
            document.removeEventListener('mouseup', onUp);
          };
          document.addEventListener('mousemove', onMove);
          document.addEventListener('mouseup', onUp);
        });
      });
    }

    function setupDragReorder() {
      queueBody.addEventListener('mousedown', (e) => {
        if (batchRunning || e.button !== 0) return;
        const tr = e.target.closest('tr');
        if (!tr) return;
        reorderSourceIndex = parseInt(tr.dataset.index, 10);
        if (isNaN(reorderSourceIndex)) { reorderSourceIndex = null; return; }
        reorderStartY = e.clientY;
        reorderActive = false;
        reorderLastIndicator = null;
      });

      document.addEventListener('mousemove', (e) => {
        if (reorderSourceIndex === null) return;
        const rows = queueBody.children;

        // Activate after passing the drag threshold
        if (!reorderActive) {
          if (Math.abs(e.clientY - reorderStartY) < REORDER_THRESHOLD) return;
          reorderActive = true;
          if (rows[reorderSourceIndex]) {
            rows[reorderSourceIndex].classList.add('drag-source');
          }
        }

        // Clear only the previous indicator (#7)
        if (reorderLastIndicator) {
          const prevRow = rows[reorderLastIndicator.index];
          if (prevRow) prevRow.classList.remove('drag-over-above', 'drag-over-below');
        }

        // Find which gap the cursor is closest to.
        // We calculate the insertion point as: above row N means "insert before N",
        // below row N means "insert after N". We skip showing anything on the
        // source row's own position since moving it there is a no-op.
        let closestRow = null;
        let position = null;

        for (let i = 0; i < rows.length; i++) {
          const rect = rows[i].getBoundingClientRect();
          if (e.clientY < rect.top || e.clientY > rect.bottom) continue;

          const midY = rect.top + rect.height / 2;
          if (e.clientY < midY) {
            // Cursor is in the top half - insertion line goes above this row
            // That means "insert before row i"
            // Skip if this would be a no-op (inserting before the source or after the row above it)
            if (i === reorderSourceIndex || i === reorderSourceIndex + 1) break;
            closestRow = i;
            position = 'above';
          } else {
            // Cursor is in the bottom half - insertion line goes below this row
            // That means "insert after row i"
            // Skip if no-op (inserting after the source or before the row below it)
            if (i === reorderSourceIndex || i === reorderSourceIndex - 1) break;
            closestRow = i;
            position = 'below';
          }
          break;
        }

        // Handle cursor above/below the entire table
        if (closestRow === null && rows.length > 0) {
          const firstRect = rows[0].getBoundingClientRect();
          const lastRect = rows[rows.length - 1].getBoundingClientRect();
          if (e.clientY < firstRect.top && reorderSourceIndex !== 0) {
            closestRow = 0;
            position = 'above';
          } else if (e.clientY > lastRect.bottom && reorderSourceIndex !== rows.length - 1) {
            closestRow = rows.length - 1;
            position = 'below';
          }
        }

        if (closestRow !== null && position) {
          rows[closestRow].classList.add(position === 'above' ? 'drag-over-above' : 'drag-over-below');
          reorderLastIndicator = { index: closestRow, position };
        } else {
          reorderLastIndicator = null;
        }
      });

      document.addEventListener('mouseup', async (e) => {
        if (reorderSourceIndex === null) return;

        const wasActive = reorderActive;
        const fromIndex = reorderSourceIndex;
        const indicator = reorderLastIndicator;

        // Clean up visual state - only the affected rows (#7)
        const rows = queueBody.children;
        if (rows[fromIndex]) {
          rows[fromIndex].classList.remove('drag-source');
        }
        if (indicator && rows[indicator.index]) {
          rows[indicator.index].classList.remove('drag-over-above', 'drag-over-below');
        }
        reorderSourceIndex = null;
        reorderActive = false;
        reorderLastIndicator = null;

        if (!wasActive || !indicator) return;

        // Prevent the click handler from firing after a reorder drag
        reorderJustCompleted = true;

        // Calculate the target index from the indicator position.
        // "above row N" = insert at index N (pushing N down)
        // "below row N" = insert at index N+1
        let toIndex = indicator.position === 'above' ? indicator.index : indicator.index + 1;

        // Adjust for the removal of the source - when the source is before
        // the target, removing it shifts everything above the target down by one.
        if (fromIndex < toIndex) toIndex--;

        // Clamp
        toIndex = Math.max(0, Math.min(toIndex, queueData.length - 1));

        if (fromIndex !== toIndex) {
          try {
            await invoke('move_queue_item', { from: fromIndex, to: toIndex });
            selectedRows.clear();
            await fetchQueue();
            renderQueue();
          } catch (err) {
            console.error('Move item error:', err);
          }
        }
      });
    }

    // ═══════════════════════════════════════════════════════════════
    //  SETTINGS LISTENERS
    // ═══════════════════════════════════════════════════════════════
    function setupSettingsListeners() {
      // Codec/mode change → refresh encoder summary, target bitrates, RC visibility
	  
      // Mutual exclusion: toggle off conflicting options (never gray out)
      chkPreserveAv1.addEventListener('change', () => {
        if (chkPreserveAv1.checked) {
          chkCompat.checked = false;
        }
        updateEncoderSummary();
        updateRcModeVisibility();
        scheduleRefreshTargetBitrates();
        scheduleConfigSave();
      });

      chkCompat.addEventListener('change', () => {
        if (chkCompat.checked) {
          chkPreserveAv1.checked = false;
          chkHdr.checked = false;
        }
        updateEncoderSummary();
        updateRcModeVisibility();
        scheduleRefreshTargetBitrates();
        scheduleConfigSave();
      });
	  
      numBitrate.addEventListener('change', () => {
        scheduleRefreshTargetBitrates();
        scheduleConfigSave();
      });

      for (const btn of peakToggle.querySelectorAll('button')) {
        btn.addEventListener('click', () => {
          setPeakMultiplier(btn.dataset.peak);
          scheduleRefreshTargetBitrates();
          scheduleConfigSave();
        });
      }

      numQpI.addEventListener('change', () => {
        scheduleRefreshTargetBitrates();
        scheduleConfigSave();
      });

      numQpP.addEventListener('change', () => {
        scheduleRefreshTargetBitrates();
        scheduleConfigSave();
      });

      numCrf.addEventListener('change', () => {
        scheduleRefreshTargetBitrates();
        scheduleConfigSave();
      });

      chkHdr.addEventListener('change', () => {
        scheduleConfigSave();
      });

      chkPrecision.addEventListener('change', applyPrecisionMode);

      // RC mode toggle (QP / CRF)
      for (const btn of rcToggle.querySelectorAll('button')) {
        btn.addEventListener('click', () => {
          setRateControlMode(btn.dataset.mode);
          scheduleRefreshTargetBitrates();
          scheduleConfigSave();
        });
      }

      // Output mode radio group
      for (const radio of radioOutputMode) {
        radio.addEventListener('change', () => {
          updateOutputModeUI();
          scheduleConfigSave();
        });
      }

      // Simple save-on-change for remaining controls
      const simpleSaveControls = [
        txtOutputFolder,
        chkOverwrite, chkDeleteSource, chkSaveLog, chkToast, chkAutoClear,
        chkPrecision, numThreads, chkLowPriority, selPostAction, txtCustomCmd, numCountdown
      ];
      for (const el of simpleSaveControls) {
        el.addEventListener('change', scheduleConfigSave);
      }

      // Post-action: show/hide custom command row
      selPostAction.addEventListener('change', toggleCustomCommand);
    }

    function toggleCustomCommand() {
      const isNone = selPostAction.value === 'None';
      // .hidden wins over an inline display, so the class is what changes.
      rowCustomCmd.classList.toggle('hidden', selPostAction.value !== 'Custom Command');
      rowCountdown.classList.toggle('hidden', isNone);
    }

    function getOutputMode() {
      const checked = document.querySelector('input[name="output-mode"]:checked');
      return checked ? checked.value : 'folder';
    }

    function setOutputMode(mode) {
      for (const radio of radioOutputMode) {
        radio.checked = radio.value === mode;
      }
      updateOutputModeUI();
    }

    function updateOutputModeUI() {
      const mode = getOutputMode();
      const disableFolder = mode !== 'folder';
      txtOutputFolder.disabled = disableFolder;
      txtOutputFolder.style.opacity = disableFolder ? '0.4' : '1';
      $('#btn-browse-output').disabled = disableFolder;
      $('#btn-browse-output').style.opacity = disableFolder ? '0.4' : '1';
    }

    // ── Rate control mode helpers ──
    function getCurrentRcMode() {
      const activeBtn = rcToggle.querySelector('button.active');
      return activeBtn ? activeBtn.dataset.mode : 'QP';
    }

    function setRateControlMode(mode) {
      for (const btn of rcToggle.querySelectorAll('button')) {
        const isActive = btn.dataset.mode === mode;
        btn.classList.toggle('active', isActive);
        btn.setAttribute('aria-pressed', isActive);
      }
      rowQp.classList.toggle('hidden', mode === 'CRF');
      rowCrf.classList.toggle('hidden', mode !== 'CRF');
    }

    function isSoftwareEncoder(name) {
      return name === 'libx265' || name === 'libx264' || name === 'libsvtav1';
    }

    // ── Peak multiplier toggle helpers ──
    function getCurrentPeakMultiplier() {
      const activeBtn = peakToggle.querySelector('button.active');
      return activeBtn ? parseFloat(activeBtn.dataset.peak) : 1.5;
    }

    function setPeakMultiplier(value) {
      const str = String(value);
      for (const btn of peakToggle.querySelectorAll('button')) {
        const isActive = btn.dataset.peak === str;
        btn.classList.toggle('active', isActive);
        btn.setAttribute('aria-pressed', isActive);
      }
    }

    // ── Quality profiles ──────────────────────────────────────
    // The average user picks a named profile instead of touching raw
    // bitrate/QP/CRF. Each profile just sets the existing controls, so the
    // start_batch payload and config persistence are unchanged. Editing any
    // advanced control switches the active profile to "Custom".
    function setupProfiles(firstRun) {
      const profileList = $('#profile-list');
      const advancedToggle = $('#advanced-toggle');
      const advancedArrow = $('#advanced-arrow');
      const settingsPanel = $('#settings-panel');
      if (!profileList || !settingsPanel || !advancedToggle) return;
      const cards = Array.from(profileList.querySelectorAll('.profile-card'));

      // Profiles map to engine settings. QP is used (works on hardware and
      // software); CRF stays an Advanced/Custom choice. targetBitrate is the
      // shrink threshold: files above it are shrunk to it, files below are
      // re-encoded for quality at the QP values.
      const PROFILES = {
        'archive-high':     { bitrate: 12, rc: 'QP', qpI: 18, qpP: 20, peak: '2.5', compat: false, av1: true,  hdr: true },
        'archive-balanced': { bitrate: 6,  rc: 'QP', qpI: 20, qpP: 22, peak: '2',   compat: false, av1: true,  hdr: true },
        'space-saver':      { bitrate: 3,  rc: 'QP', qpI: 24, qpP: 26, peak: '1.5', compat: false, av1: true,  hdr: true },
        'max-compat':       { bitrate: 6,  rc: 'QP', qpI: 22, qpP: 24, peak: '1.5', compat: true,  av1: false, hdr: false },
      };

      let applying = false;
      let advancedOpen = false;

      function setActiveCard(name) {
        for (const c of cards) {
          const on = c.dataset.profile === name;
          c.classList.toggle('active', on);
          c.setAttribute('aria-pressed', on ? 'true' : 'false');
        }
      }

      function showAdvanced(open) {
        advancedOpen = open;
        settingsPanel.hidden = !open;
        advancedToggle.setAttribute('aria-expanded', open ? 'true' : 'false');
        if (advancedArrow) advancedArrow.innerHTML = open ? '&#x25BC;' : '&#x25B6;';
      }

      function applyProfile(name) {
        if (name === 'custom') {
          setActiveCard('custom');
          showAdvanced(true);
          try { localStorage.setItem('histv-profile', 'custom'); } catch (e) {}
          return;
        }
        const p = PROFILES[name];
        if (!p) return;
        applying = true;
        numBitrate.value = p.bitrate;
        setRateControlMode(p.rc);
        numQpI.value = p.qpI;
        numQpP.value = p.qpP;
        setPeakMultiplier(p.peak);
        chkCompat.checked = p.compat;
        chkPreserveAv1.checked = p.av1;
        chkHdr.checked = p.hdr;
        chkPrecision.checked = false;
        applying = false;
        updateRcModeVisibility();
        updateEncoderSummary();
        scheduleRefreshTargetBitrates(); // refresh queue est./target columns for the new profile
        scheduleConfigSave();
        setActiveCard(name);
        try { localStorage.setItem('histv-profile', name); } catch (e) {}
      }

      function markCustom() {
        if (applying) return;
        setActiveCard('custom');
        try { localStorage.setItem('histv-profile', 'custom'); } catch (e) {}
      }

      for (const c of cards) {
        c.addEventListener('click', () => applyProfile(c.dataset.profile));
      }
      advancedToggle.addEventListener('click', () => showAdvanced(!advancedOpen));

      // Editing any advanced control -> Custom (guarded against profile apply).
      for (const el of [numBitrate, numQpI, numQpP, numCrf, numThreads]) {
        if (el) el.addEventListener('input', markCustom);
      }
      for (const el of [chkHdr, chkPreserveAv1, chkCompat, chkPrecision]) {
        if (el) el.addEventListener('change', markCustom);
      }
      for (const btn of rcToggle.querySelectorAll('button')) btn.addEventListener('click', markCustom);
      for (const btn of peakToggle.querySelectorAll('button')) btn.addEventListener('click', markCustom);

      // Init: respect last choice; smart-default to Balanced on first launch.
      // Settings already saved without a choice of profile stay as they are.
      let saved = null;
      try { saved = localStorage.getItem('histv-profile'); } catch (e) {}
      if (saved && PROFILES[saved]) {
        applyProfile(saved);
      } else if (!saved && firstRun) {
        applyProfile('archive-balanced');  // smart default for new users
      } else {
        setActiveCard('custom');           // keep loadConfig-restored values
      }
    }

    // Resolve the active encoder for the current settings. Used by both
    // the encoder summary display and the RC mode visibility logic.
    function resolveActiveEncoder() {
      let family = 'hevc';
      if (chkCompat.checked) family = 'h264';
      else if (chkPreserveAv1.checked) family = 'av1';

      const swFallback = family === 'h264' ? 'libx264' : family === 'av1' ? 'libsvtav1' : 'libx265';
      let encoder;
      if (chkPrecision.checked) {
        encoder = swFallback;
      } else {
        const candidates = videoEncoders.filter(e => e.codecFamily === family);
        const match = candidates.find(e => e.isHardware) || candidates[0];
        encoder = match ? match.name : swFallback;
      }
      return { family, encoder };
    }

    function updateRcModeVisibility() {
      const { encoder } = resolveActiveEncoder();
      if (isSoftwareEncoder(encoder)) {
        rowRcMode.style.display = 'flex';
      } else {
        if (!chkPrecision.checked) {
          rowRcMode.style.display = 'none';
          setRateControlMode('QP');
        }
      }
    }

    /// When precision mode is toggled, force software encoder + CRF, or
    /// restore the previous selection when untoggled.
    let prePrecisionRcMode = '';
    function applyPrecisionMode() {
      if (chkPrecision.checked) {
        prePrecisionRcMode = getCurrentRcMode();
        // Force CRF mode
        rowRcMode.style.display = 'flex';
        setRateControlMode('CRF');
        for (const btn of rcToggle.querySelectorAll('button')) {
          btn.disabled = true;
          btn.style.opacity = '0.4';
        }
      } else {
        for (const btn of rcToggle.querySelectorAll('button')) {
          btn.disabled = false;
          btn.style.opacity = '1';
        }
        if (prePrecisionRcMode) {
          setRateControlMode(prePrecisionRcMode);
        }
        updateRcModeVisibility();
      }
      updateEncoderSummary();
      scheduleRefreshTargetBitrates();
      scheduleConfigSave();
    }

    // ═══════════════════════════════════════════════════════════════
    //  ENCODER DETECTION (§8)
    // ═══════════════════════════════════════════════════════════════
    // ── Encoder summary line (§2.4.0) ──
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

    function updateEncoderSummary() {
      const options = {
        compat: chkCompat.checked,
        preserveAv1: chkPreserveAv1.checked,
        precision: chkPrecision.checked,
      };
      encoderSummary.textContent = encoderSummaryText(queueData, options, videoEncoders);
    }

    // ═══════════════════════════════════════════════════════════════
    //  BOTTOM PANEL TOGGLE & RESIZE (§11)
    // ═══════════════════════════════════════════════════════════════
    function setupBottomPanel() {
      // Toggle open/close on click
      bottomPanelToggle.addEventListener('click', () => {
        const isOpen = bottomPanelBody.classList.toggle('open');
        bottomPanelArrow.textContent = isOpen ? '\u25BC' : '\u25B2';
        bottomPanelToggle.setAttribute('aria-expanded', isOpen ? 'true' : 'false');
        scheduleConfigSave();
      });
    }

    let lastLogMessage = '';
    let lastLogElement = null;
    let lastLogCount = 0;
    let logScrollPending = false;
    const MAX_LOG_LINES = 5000;

    // ── Log line classification ──
    function classifyLog(msg) {
      const trimmed = msg.trimStart();
      if (trimmed.startsWith('CMD:') || trimmed.startsWith('CMD (fallback):'))
        return { cls: 'log-line-cmd', filter: 'cmd' };
      if (trimmed.startsWith('[detect]'))
        return { cls: 'log-line-detect', filter: 'detect' };
      if (trimmed.includes('ERROR'))
        return { cls: 'log-line-error', filter: 'error' };
      if (trimmed.includes('WARNING'))
        return { cls: 'log-line-warn', filter: 'warn' };
      if (trimmed.startsWith('Done →') || trimmed.startsWith('Remuxed') || trimmed.startsWith('Batch done') || trimmed.startsWith('Batch cancelled'))
        return { cls: 'log-line-result', filter: 'result' };
      if (/^\[\d+\/\d+\]/.test(trimmed))
        return { cls: 'log-line-file', filter: '' };
      return { cls: '', filter: '' };
    }

    // Active log filters - categories that are currently hidden
    let logHiddenFilters = new Set();

    function appendLog(msg) {
      // Deduplicate consecutive identical messages
      if (msg === lastLogMessage && lastLogElement) {
        lastLogCount++;
        let counter = lastLogElement.querySelector('.log-repeat-count');
        if (!counter) {
          counter = document.createElement('span');
          counter.className = 'log-repeat-count';
          lastLogElement.appendChild(counter);
        }
        counter.textContent = `(x${lastLogCount})`;
        scheduleLogScroll();
        return;
      }

      lastLogMessage = msg;
      lastLogCount = 1;

      const { cls, filter } = classifyLog(msg);
      const line = document.createElement('div');
      line.textContent = msg;
      if (cls) line.classList.add(cls);
      if (filter) {
        line.dataset.logFilter = filter;
        if (logHiddenFilters.has(filter)) line.classList.add('log-hidden');
      }
      logContent.appendChild(line);
      lastLogElement = line;

      // Cap log at MAX_LOG_LINES (#4)
      while (logContent.childElementCount > MAX_LOG_LINES) {
        logContent.removeChild(logContent.firstChild);
      }

      scheduleLogScroll();
    }

    // ── Log filter button handling ──
    function setupLogFilters() {
      const filterBtns = document.querySelectorAll('.log-filter-btn');
      filterBtns.forEach(btn => {
        btn.addEventListener('click', () => {
          const filter = btn.dataset.filter;

          if (filter === 'all') {
            const allActive = btn.classList.contains('active');
            filterBtns.forEach(b => {
              if (allActive) {
                b.classList.remove('active');
                if (b.dataset.filter !== 'all') logHiddenFilters.add(b.dataset.filter);
              } else {
                b.classList.add('active');
                logHiddenFilters.delete(b.dataset.filter);
              }
            });
          } else {
            btn.classList.toggle('active');
            if (btn.classList.contains('active')) {
              logHiddenFilters.delete(filter);
            } else {
              logHiddenFilters.add(filter);
            }
            const allBtn = document.querySelector('.log-filter-btn[data-filter="all"]');
            const categoryBtns = [...filterBtns].filter(b => b.dataset.filter !== 'all');
            const allOn = categoryBtns.every(b => b.classList.contains('active'));
            allBtn.classList.toggle('active', allOn);
          }

          // Sync aria-pressed on all filter buttons
          filterBtns.forEach(b => b.setAttribute('aria-pressed', b.classList.contains('active')));

          const lines = logContent.children;
          for (let i = 0; i < lines.length; i++) {
            const f = lines[i].dataset.logFilter;
            if (f) {
              lines[i].classList.toggle('log-hidden', logHiddenFilters.has(f));
            }
          }
        });
      });
    }

    // Batch scroll updates via requestAnimationFrame (#4)
    function scheduleLogScroll() {
      if (logScrollPending) return;
      logScrollPending = true;
      requestAnimationFrame(() => {
        logContent.scrollTop = logContent.scrollHeight;
        logScrollPending = false;
      });
    }

    // ═══════════════════════════════════════════════════════════════
    //  TOOLTIPS (JS-positioned, not clipped by overflow)
    // ═══════════════════════════════════════════════════════════════
    function setupTooltips() {
      const popup = $('#tooltip-popup');
      let hideTimeout = null;

      function showFor(icon) {
        const container = icon.closest('.has-tooltip');
        if (!container) return;
        const textEl = container.querySelector('.tooltip-text');
        if (!textEl) return;

        if (hideTimeout) { clearTimeout(hideTimeout); hideTimeout = null; }

        popup.textContent = textEl.textContent;
        popup.classList.add('visible');

        const iconRect = icon.getBoundingClientRect();
        const popupRect = popup.getBoundingClientRect();

        let top = iconRect.top - popupRect.height - 6;
        if (top < 4) top = iconRect.bottom + 6;

        let left = iconRect.left;
        const maxLeft = window.innerWidth - popupRect.width - 8;
        if (left > maxLeft) left = maxLeft;
        if (left < 4) left = 4;

        const rightPanel = $('#right-panel');
        if (rightPanel) {
          const rpRect = rightPanel.getBoundingClientRect();
          popup.style.maxWidth = Math.max(150, rpRect.width - 16) + 'px';
        }

        popup.style.top = top + 'px';
        popup.style.left = left + 'px';
      }
      function scheduleHide() {
        hideTimeout = setTimeout(() => popup.classList.remove('visible'), 100);
      }

      // Make help icons keyboard-focusable so the tooltip text is reachable
      // without a mouse (a11y). Idempotent over the static .tooltip-icon set.
      for (const icon of document.querySelectorAll('.tooltip-icon')) {
        icon.setAttribute('tabindex', '0');
        icon.setAttribute('role', 'button');
        if (!icon.getAttribute('aria-label')) icon.setAttribute('aria-label', 'Help');
      }

      // Pointer + keyboard, via event delegation.
      document.addEventListener('mouseover', (e) => {
        const icon = e.target.closest('.tooltip-icon');
        if (icon) showFor(icon);
      });
      document.addEventListener('mouseout', (e) => {
        if (e.target.closest('.tooltip-icon')) scheduleHide();
      });
      document.addEventListener('focusin', (e) => {
        const icon = e.target.closest('.tooltip-icon');
        if (icon) showFor(icon);
      });
      document.addEventListener('focusout', (e) => {
        if (e.target.closest('.tooltip-icon')) scheduleHide();
      });
      document.addEventListener('keydown', (e) => {
        if (e.key === 'Escape') popup.classList.remove('visible');
      });
    }

    // ═══════════════════════════════════════════════════════════════
    //  CONTEXT MENU (§5.5)
    // ═══════════════════════════════════════════════════════════════
    function setupContextMenu() {
      const container = $('#queue-container');

      // Shared logic for showing the context menu at a given position
      function showContextMenu(x, y) {
        const hasSelection = selectedRows.size > 0;
        const hasTerminal = queueData.some(i => {
          const s = (i.status || '').toLowerCase();
          return ['done', 'failed', 'skipped', 'cancelled', 'notconverted', 'metadatalost', 'originalkept', 'unverifiedexists'].includes(s);
        });
        const selectedHasTerminal = hasSelection && Array.from(selectedRows).some(idx => {
          if (idx >= queueData.length) return false;
          const s = (queueData[idx].status || '').toLowerCase();
          return ['done', 'failed', 'skipped', 'cancelled', 'notconverted', 'metadatalost', 'originalkept', 'unverifiedexists'].includes(s);
        });

        const setCtxState = (id, disabled) => {
          const el = $(id);
          el.classList.toggle('disabled', disabled);
          el.setAttribute('aria-disabled', String(disabled));
          el.setAttribute('tabindex', disabled ? '-1' : '0');
        };
        setCtxState('#ctx-requeue-selected', batchRunning || !selectedHasTerminal);
        setCtxState('#ctx-requeue-all', batchRunning || !hasTerminal);
        setCtxState('#ctx-remove-selected', batchRunning || !hasSelection);
        setCtxState('#ctx-clear-completed', batchRunning);
        setCtxState('#ctx-clear-all', batchRunning);
        setCtxState('#ctx-open-source', !hasSelection);
        setCtxState('#ctx-reveal-source', !hasSelection);
        setCtxState('#ctx-repair-tags', batchRunning || !hasSelection);
        setCtxState('#ctx-deep-repair', batchRunning || !hasSelection);

        contextMenu.style.left = x + 'px';
        contextMenu.style.top = y + 'px';
        contextMenu.classList.add('visible');

        // Focus the first enabled item
        const first = contextMenu.querySelector('.ctx-item:not(.disabled)');
        if (first) first.focus();
      }

      function hideContextMenu() {
        contextMenu.classList.remove('visible');
      }

      container.addEventListener('contextmenu', (e) => {
        e.preventDefault();
        showContextMenu(e.clientX, e.clientY);
      });

      // Keyboard activation: Shift+F10 or ContextMenu key
      container.addEventListener('keydown', (e) => {
        if (e.key === 'ContextMenu' || (e.key === 'F10' && e.shiftKey)) {
          e.preventDefault();
          const rect = container.getBoundingClientRect();
          showContextMenu(rect.left + rect.width / 2, rect.top + rect.height / 2);
        }
      });

      // Arrow navigation within the open menu
      contextMenu.addEventListener('keydown', (e) => {
        const items = [...contextMenu.querySelectorAll('.ctx-item:not(.disabled)')];
        if (!items.length) return;
        const current = document.activeElement;
        const idx = items.indexOf(current);

        if (e.key === 'ArrowDown') {
          e.preventDefault();
          items[idx < items.length - 1 ? idx + 1 : 0].focus();
        } else if (e.key === 'ArrowUp') {
          e.preventDefault();
          items[idx > 0 ? idx - 1 : items.length - 1].focus();
        } else if (e.key === 'Escape') {
          e.preventDefault();
          hideContextMenu();
          container.focus();
        } else if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          if (current && current.classList.contains('ctx-item')) current.click();
        }
      });

      document.addEventListener('click', (e) => {
        if (!contextMenu.contains(e.target)) hideContextMenu();
      });

      // Re-queue selected
      $('#ctx-requeue-selected').addEventListener('click', async () => {
        if (batchRunning || selectedRows.size === 0) return;
        try {
          await invoke('requeue_items', { indices: Array.from(selectedRows) });
          await fetchQueue();
          renderQueue();
        } catch (e) {
          console.error('Requeue selected error:', e);
        }
      });

      // Re-queue all
      $('#ctx-requeue-all').addEventListener('click', async () => {
        if (batchRunning) return;
        try {
          await invoke('requeue_all');
          await fetchQueue();
          renderQueue();
        } catch (e) {
          console.error('Requeue all error:', e);
        }
      });

      // Remove selected
      $('#ctx-remove-selected').addEventListener('click', async () => {
        if (batchRunning || selectedRows.size === 0) return;
        try {
          await invoke('remove_queue_items', { indices: Array.from(selectedRows) });
          selectedRows.clear();
          await fetchQueue();
          renderQueue();
        } catch (e) {
          console.error('Remove selected error:', e);
        }
      });

      // Clear completed (Done only)
      $('#ctx-clear-completed').addEventListener('click', async () => {
        if (batchRunning) return;
        try {
          await invoke('clear_completed');
          selectedRows.clear();
          await fetchQueue();
          renderQueue();
        } catch (e) {
          console.error('Clear completed error:', e);
        }
      });

      // Clear all
      $('#ctx-clear-all').addEventListener('click', async () => {
        if (batchRunning) return;
        try {
          await invoke('clear_all_queue');
          queueData = [];
          selectedRows.clear();
          renderQueue();
        } catch (e) {
          console.error('Clear all error:', e);
        }
      });

      // Open source file (first selected)
      $('#ctx-open-source').addEventListener('click', async () => {
        if (selectedRows.size === 0) return;
        const idx = Math.min(...selectedRows);
        if (idx < queueData.length) {
          try {
            await invoke('open_file', { path: queueData[idx].fullPath });
          } catch (e) {
            console.error('Open file error:', e);
          }
        }
      });

      // Reveal source in file manager (first selected)
      $('#ctx-reveal-source').addEventListener('click', async () => {
        if (selectedRows.size === 0) return;
        const idx = Math.min(...selectedRows);
        if (idx < queueData.length) {
          try {
            await invoke('reveal_file', { path: queueData[idx].fullPath });
          } catch (e) {
            console.error('Reveal file error:', e);
          }
        }
      });

      // Repair MKV tags on selected files
      $('#ctx-repair-tags').addEventListener('click', async () => {
        if (batchRunning || selectedRows.size === 0) return;
        const indices = [...selectedRows];
        try {
          const count = await invoke('repair_tags', { indices });
          if (count > 0) {
            await fetchQueue();
            renderQueue();
          }
        } catch (e) {
          console.error('Repair tags error:', e);
        }
      });

      // Deep repair MKV tags on selected files (packet scan)
      $('#ctx-deep-repair').addEventListener('click', async () => {
        if (batchRunning || selectedRows.size === 0) return;
        const indices = [...selectedRows];
        try {
          const count = await invoke('deep_repair_tags', { indices });
          if (count > 0) {
            await fetchQueue();
            renderQueue();
          }
        } catch (e) {
          console.error('Deep repair tags error:', e);
        }
      });
    }

    // ═══════════════════════════════════════════════════════════════
    //  BOTTOM BAR BUTTONS (§12)
    // ═══════════════════════════════════════════════════════════════
    function setupBottomButtons() {
      // Not `startBatch` itself: the click event would arrive as `skipDeleteConfirm`.
      btnStart.addEventListener('click', () => startBatch());
      btnCancelCur.addEventListener('click', () => invoke('cancel_current'));
      btnCancelAll.addEventListener('click', () => {
        if (customCommandRunning) invoke('cancel_custom_command');
        if (batchRunning) { batchWasCancelled = true; invoke('cancel_all'); }
        if (readingFiles) invoke('cancel_questions');
      });
      btnPause.addEventListener('click', togglePause);

      // Unticking must also reach a batch that is already running.
      chkDeleteSource.addEventListener('change', () => {
        invoke('set_delete_source', { enabled: chkDeleteSource.checked })
          .catch(e => console.error('Delete source update error:', e));
      });

      // Browse output folder
      $('#btn-browse-output').addEventListener('click', async () => {
        try {
          const folder = await dialogOpen({ directory: true });
          if (folder) {
            txtOutputFolder.value = folder;
            scheduleConfigSave();
          }
        } catch (e) {
          console.error('Browse output error:', e);
        }
      });
    }

    function updateBatchButtons() {
      // Single pass over queueData for both button state and summary (#10)
      let hasPending = false;
      const counts = { pending: 0, done: 0, failed: 0, skipped: 0, cancelled: 0, encoding: 0, probing: 0, originalkept: 0, unverifiedexists: 0 };
      for (let i = 0; i < queueData.length; i++) {
        const s = (queueData[i].status || 'pending').toLowerCase();
        if (s === 'pending') hasPending = true;
        if (counts.hasOwnProperty(s)) counts[s]++;
      }

      btnStart.disabled = !encoderDetectionDone || batchRunning || startPending || !hasPending;
      btnCancelCur.disabled = !batchRunning;
      btnCancelAll.disabled = !batchRunning && !customCommandRunning && !readingFiles;
      btnPause.disabled = !batchRunning;

      // Start button tooltip - explain why it's disabled
      if (btnStart.disabled) {
        if (!encoderDetectionDone) {
          startTooltip.textContent = 'Waiting for encoder detection…';
        } else if (batchRunning) {
          startTooltip.textContent = 'Batch already running';
        } else if (startPending) {
          startTooltip.textContent = 'Batch is starting';
        } else if (!hasPending) {
          startTooltip.textContent = 'No pending items in the queue';
        } else {
          startTooltip.textContent = '';
        }
      } else {
        startTooltip.textContent = '';
      }

      // Queue summary (same pass data)
      const total = queueData.length;
      if (total === 0) {
        queueSummary.textContent = '';
        return;
      }
      const parts = [];
      if (counts.pending > 0)   parts.push(`${counts.pending} pending`);
      if (counts.encoding > 0)  parts.push(`${counts.encoding} encoding`);
      if (counts.probing > 0)   parts.push(`${counts.probing} probing`);
      if (counts.done > 0)      parts.push(`${counts.done} done`);
      if (counts.failed > 0)    parts.push(`${counts.failed} failed`);
      if (counts.skipped > 0)   parts.push(`${counts.skipped} skipped`);
      if (counts.cancelled > 0) parts.push(`${counts.cancelled} cancelled`);
      if (counts.originalkept > 0) parts.push(`${counts.originalkept} original kept`);
      if (counts.unverifiedexists > 0) parts.push(`${counts.unverifiedexists} not re-encoded`);
      queueSummary.textContent = `(${total} - ${parts.join(', ')})`;
    }

    // Mirrors choiceDialogs in lib.js, which carries the unit tests.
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

    // What was chosen for this batch only.
    let batchChoices = {};

    function showChoiceDialog(dialog) {
      return new Promise((resolve) => {
        const modal = $('#modal-choice');
        const remember = $('#choice-remember');
        const close = (value) => {
          releaseFocusTrap(modal);
          modal.classList.remove('visible');
          resolve(value && { value, remember: remember.checked });
        };
        $('#modal-choice-title').textContent = dialog.title;
        const body = $('#choice-body');
        if (dialog.files) {
          body.replaceChildren(...dialog.files.map((file) => {
            const item = document.createElement('div');
            item.className = 'choice-file';
            const name = document.createElement('strong');
            name.textContent = file.name;
            const lost = document.createElement('div');
            lost.textContent = file.losses;
            item.append(name, lost);
            return item;
          }));
        } else {
          body.textContent = dialog.body;
        }
        // A long list scrolls, so the keyboard has to reach it.
        body.tabIndex = dialog.files ? 0 : -1;
        remember.checked = false;
        $('#choice-options').replaceChildren(...dialog.options.map((option, n) => {
          const row = document.createElement('div');
          row.className = 'choice-option';
          const button = document.createElement('button');
          button.className = n === 0 ? 'btn btn-primary' : 'btn';
          button.textContent = option.label;
          button.onclick = () => close(option.value);
          row.append(button);
          if (option.why) {
            const why = document.createElement('p');
            why.id = `choice-why-${n}`;
            why.textContent = option.why;
            button.setAttribute('aria-describedby', why.id);
            row.append(why);
          }
          return row;
        }));
        $('#choice-cancel').onclick = () => close(null);
        modal.classList.add('visible');
        trapFocusInModal(modal);
        // A repeated Enter from the Start button must not accept a loss.
        if (dialog.key === 'dataLoss') $('#choice-cancel').focus();
      });
    }

    // Set while the backend reads the files, which Cancel All can stop.
    let readingFiles = false;

    // What there is to ask about. The reading shows its progress in the bar.
    async function encodeQuestions() {
      const before = [jobStatus.textContent, progressBar.style.width, jobProgressText.textContent, document.title];
      readingFiles = true;
      // Not every part of the reading can report how far it has got.
      setStatus('Reading files');
      updateBatchButtons();
      try {
        return await invoke('encode_questions', { settings: batchSettings() }) || {};
      } finally {
        readingFiles = false;
        const [status, width, percent, title] = before;
        setStatus(status);
        [progressBar.style.width, jobProgressText.textContent, document.title] = [width, percent, title];
        updateBatchButtons();
      }
    }

    // False when the user backs out of the batch.
    async function askChoices() {
      let found;
      try {
        found = await encodeQuestions();
      } catch (e) {
        // The backend keeps everything it can when nothing is chosen.
        console.error('Encode questions error:', e);
        return true;
      }
      if (found.cancelled) return false;
      const selects = { fullColour: selFullColour, interlaced: selInterlaced, dataLoss: selDataLoss };
      const saved = {
        fullColour: selFullColour.value,
        interlaced: selInterlaced.value,
        dataLoss: selDataLoss.value,
      };
      const replacing = getOutputMode() === 'replace';
      // What a file would lose depends on the other answers, so it comes last.
      const dialogs = choiceDialogs(found, saved, replacing).filter(d => d.key !== 'dataLoss');
      dialogs.push(null);
      for (let n = 0; n < dialogs.length; n++) {
        let dialog = dialogs[n];
        if (!dialog) {
          if (n > 0 && saved.dataLoss === 'ask') {
            try {
              found = await encodeQuestions();
            } catch (e) {
              console.error('Encode questions error:', e);
              return true;
            }
            if (found.cancelled) return false;
          }
          dialog = choiceDialogs(found, saved, replacing).find(d => d.key === 'dataLoss');
          if (!dialog) break;
        }
        const answer = await showChoiceDialog(dialog);
        if (!answer) return false;
        batchChoices[dialog.key] = answer.value;
        // Unless remembered, "convert" covers the files listed here alone.
        if (dialog.key === 'dataLoss' && !answer.remember) {
          batchChoices.listedLosses =
            Object.fromEntries(found.losses.map(f => [f.path, f.losses]));
        }
        if (answer.remember) {
          selects[dialog.key].value = answer.value;
          scheduleConfigSave();
        }
      }
      return true;
    }

    // The settings sent with `start_batch` and `preflight_check`.
    function batchSettings() {
      return {
        outputFolder: txtOutputFolder.value,
        outputMode: getOutputMode(),
        outputContainer: 'auto',
        targetBitrate: parseFloat(numBitrate.value) || 4,
        peakMultiplier: getCurrentPeakMultiplier(),
        qpI: parseInt(numQpI.value, 10) || 20,
        qpP: parseInt(numQpP.value, 10) || 22,
        crf: parseInt(numCrf.value, 10) || 20,
        rateControlMode: getCurrentRcMode(),
        pixFmt: chkHdr.checked ? 'p010le' : 'yuv420p',
        precisionMode: chkPrecision.checked,
        compatibilityMode: chkCompat.checked,
        preserveAv1: chkPreserveAv1.checked,
        threads: parseInt(numThreads.value, 10) || 0,
        lowPriority: chkLowPriority.checked,
        overwrite: chkOverwrite.checked,
        deleteSource: chkDeleteSource.checked,
        saveLog: chkSaveLog.checked,
        showToast: chkToast.checked,
        postAction: selPostAction.value,
        postCountdown: parseInt(numCountdown.value, 10) || 0,
        forceLocal: chkForceLocal.checked,
        fullColour: batchChoices.fullColour || selFullColour.value,
        interlaced: batchChoices.interlaced || selInterlaced.value,
        dataLoss: batchChoices.dataLoss || selDataLoss.value,
        listedLosses: batchChoices.listedLosses || null,
      };
    }

    // Whether the user has agreed to delete sources for the batch being started.
    let deleteSourceConfirmed = false;

    // The same for replacing sources, and the saved "Don't ask again".
    let replaceConfirmed = false;
    let skipReplaceConfirm = false;

    // Replace mode never starts without one of the two.
    function replaceRefused() {
      if (getOutputMode() !== 'replace' || replaceConfirmed || skipReplaceConfirm) return false;
      const message = 'Not started: Replace source needs confirming (press Start)';
      appendLog(message);
      setStatus(message);
      return true;
    }

    // Whether Start had focus when the attempt began, so it can be given back.
    let startHadFocus = false;

    function setStartPending(pending) {
      if (pending) startHadFocus = document.activeElement === btnStart;
      startPending = pending;
      updateBatchButtons();
      if (!pending) returnFocus(btnStart);
    }

    // Disabling Start and closing a dialog both strand keyboard focus. Focus
    // that the user has since moved elsewhere is left alone.
    function returnFocus(button) {
      if (!startHadFocus) return;
      startHadFocus = false;
      const active = document.activeElement;
      const stranded = !active || active === document.body || active === btnStart
        || active.closest('.modal-overlay:not(.visible)');
      if (stranded) button.focus();
    }

    // ── Start batch (§10.1) ──
    // Only one start attempt runs at a time.
    // `continuing` carries on a batch with files added while it ran: no
    // pre-flight, and Replace mode relies on what was agreed, as nobody may be
    // at the screen to ask.
    async function startBatch(skipDeleteConfirm = false, continuing = false) {
      if (startPending || batchRunning) return;
      setStartPending(true);
      let handedOn = false;
      try {
        handedOn = await prepareBatch(skipDeleteConfirm, continuing);
      } finally {
        if (!handedOn) setStartPending(false);
      }
    }

    // True once the start belongs to `doStartBatch` or the unknown-codec dialog,
    // which then has to end it.
    async function prepareBatch(skipDeleteConfirm, continuing) {
      if (!continuing) {
        replaceConfirmed = false;
        if (getOutputMode() === 'replace' && !skipReplaceConfirm) {
          if (!await showReplaceConfirm()) return false;
          replaceConfirmed = true;
        }
      } else if (replaceRefused()) {
        return false;
      }
      if (chkDeleteSource.checked && !skipDeleteConfirm) {
        const confirmed = await showDeleteConfirm();
        if (!confirmed) return false;
      }
      deleteSourceConfirmed = chkDeleteSource.checked;

      // Pre-flight DV/HDR10+ check
      if (!continuing) {
        try {
          const warnings = await invoke('preflight_check', { settings: batchSettings() });
          if (warnings && warnings.length > 0) {
            const action = await showPreflightModal(warnings);
            if (action === 'cancel') return false;
            if (action === 'download') {
              try {
                appendLog('[preflight] Downloading MP4Box...');
                await invoke('download_mp4box');
                appendLog('[preflight] MP4Box installed - starting encode');
                // Re-run preflight; if clear, fall through to start
                const recheck = await invoke('preflight_check', { settings: batchSettings() });
                if (recheck && recheck.some(w => w.missingTool)) {
                  appendLog('[preflight] Warning: some files still affected after download');
                }
              } catch (e) {
                appendLog('[preflight] MP4Box download failed: ' + e);
                return false;
              }
            }
            // action === 'continue': fall through
          }
        } catch (e) {
          console.error('Preflight check error:', e);
        }
      }

      // A batch carried on keeps the answers it started with: nobody may be
      // at the screen to ask.
      if (!continuing) {
        batchChoices = {};
        if (!await askChoices()) return false;
      }

      // Check for unknown/empty codecs in pending items
      const knownCodecs = ['h264', 'hevc', 'h265', 'av1', 'mpeg2video', 'mpeg4', 'vc1',
        'vp8', 'vp9', 'prores', 'theora', 'gif', 'apng', 'mjpeg', 'webp',
        'msmpeg4v3', 'msmpeg4v2', 'wmv3', 'wmv2', 'wmv1', 'flv1', 'rv40', 'rv30'];
      const unknownFiles = queueData.filter(item => {
        if ((item.status || '').toLowerCase() !== 'pending') return false;
        const codec = (item.videoCodec || '').toLowerCase();
        return !codec || !knownCodecs.includes(codec);
      });

      if (unknownFiles.length > 0) {
        const names = unknownFiles.slice(0, 10).map(f => f.fileName);
        let body = names.join('\n');
        if (unknownFiles.length > 10) body += `\n...and ${unknownFiles.length - 10} more`;
        const target = chkCompat.checked ? 'H.264/MP4' : 'HEVC/MKV';
        body += `\n\nThese files will be converted to ${target}.`;
        $('#unknown-codec-body').textContent = body;
        $('#unknown-codec-body').style.whiteSpace = 'pre-line';
        const ucModal = $('#modal-unknown-codec');
        ucModal.classList.add('visible');
        trapFocusInModal(ucModal);
        return true;
      }

      doStartBatch();
      return true;
    }

    async function doStartBatch() {
      try {
        const settings = batchSettings();
        // The box can be ticked while the pre-flight check is still running.
        settings.deleteSource = settings.deleteSource && deleteSourceConfirmed;
        // Replace source can be picked while the pre-flight check is running.
        if (replaceRefused()) {
          setStartPending(false);
          return;
        }
        await invoke('start_batch', { settings });
      } catch (e) {
        const errMsg = typeof e === 'string' ? e : (e.message || JSON.stringify(e));
        appendLog('ERROR: ' + errMsg);
        setStatus('Error: ' + errMsg);
        setStartPending(false);
      }
    }

    // ── Pause / Resume (§10.5) ──
    async function togglePause() {
      try {
        const paused = await invoke('toggle_pause');
        btnPause.textContent = paused ? 'Resume' : 'Pause';
      } catch (e) {
        console.error('Toggle pause error:', e);
      }
    }

    // ═══════════════════════════════════════════════════════════════
    //  ACCESSIBILITY HELPERS
    // ═══════════════════════════════════════════════════════════════

    function announceStatus(text) {
      if (liveStatus) liveStatus.textContent = text;
    }

    let previouslyFocusedElement = null;

    function trapFocusInModal(modalEl) {
      // Avoid stacking a second keydown handler if this modal is re-opened
      // while already trapped (e.g. the ffmpeg-missing retry path).
      if (modalEl._trapHandler) modalEl.removeEventListener('keydown', modalEl._trapHandler);
      previouslyFocusedElement = document.activeElement;
      const focusables = modalEl.querySelectorAll(
        'button:not([disabled]), input:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])'
      );
      if (focusables.length > 0) focusables[0].focus();

      modalEl._trapHandler = (e) => {
        if (e.key !== 'Tab') return;
        const first = focusables[0];
        const last = focusables[focusables.length - 1];
        if (e.shiftKey) {
          if (document.activeElement === first) { e.preventDefault(); last.focus(); }
        } else {
          if (document.activeElement === last) { e.preventDefault(); first.focus(); }
        }
      };
      modalEl.addEventListener('keydown', modalEl._trapHandler);
    }

    function releaseFocusTrap(modalEl) {
      if (modalEl._trapHandler) {
        modalEl.removeEventListener('keydown', modalEl._trapHandler);
        delete modalEl._trapHandler;
      }
      if (previouslyFocusedElement && previouslyFocusedElement.focus) {
        previouslyFocusedElement.focus();
        previouslyFocusedElement = null;
      }
    }

    // ═══════════════════════════════════════════════════════════════
    //  MODAL DIALOGS
    // ═══════════════════════════════════════════════════════════════
    function setupModalButtons() {
      // Overwrite prompt (§7.3)
      $('#ow-yes').addEventListener('click', () => {
        invoke('respond_overwrite', { response: 'yes' });
        releaseFocusTrap($('#modal-overwrite'));
        $('#modal-overwrite').classList.remove('visible');
      });
      $('#ow-no').addEventListener('click', () => {
        invoke('respond_overwrite', { response: 'no' });
        releaseFocusTrap($('#modal-overwrite'));
        $('#modal-overwrite').classList.remove('visible');
      });
      $('#ow-always').addEventListener('click', () => {
        invoke('respond_overwrite', { response: 'always' });
        releaseFocusTrap($('#modal-overwrite'));
        $('#modal-overwrite').classList.remove('visible');
      });

	  // Unknown codec modal
      $('#uc-continue').addEventListener('click', () => {
        releaseFocusTrap($('#modal-unknown-codec'));
        $('#modal-unknown-codec').classList.remove('visible');
        doStartBatch();
      });
      $('#uc-cancel').addEventListener('click', () => {
        releaseFocusTrap($('#modal-unknown-codec'));
        $('#modal-unknown-codec').classList.remove('visible');
        setStartPending(false);
      });

      // Fallback prompt (§10.6)
      $('#fb-yes').addEventListener('click', () => {
        invoke('respond_fallback', { response: 'yes' });
        releaseFocusTrap($('#modal-fallback'));
        $('#modal-fallback').classList.remove('visible');
      });
      $('#fb-no').addEventListener('click', () => {
        invoke('respond_fallback', { response: 'no' });
        releaseFocusTrap($('#modal-fallback'));
        $('#modal-fallback').classList.remove('visible');
      });

      // Delete-source confirmation
      // Handled via promise below

      // Countdown cancel
      $('#cd-cancel').addEventListener('click', () => {
        clearCountdownTimer();
        releaseFocusTrap($('#modal-countdown'));
        $('#modal-countdown').classList.remove('visible');
      });

      // Global Escape key handler for modals and context menu
      document.addEventListener('keydown', (e) => {
        if (e.key !== 'Escape') return;

        // Close context menu first
        if (contextMenu.classList.contains('visible')) {
          contextMenu.classList.remove('visible');
          e.preventDefault();
          return;
        }

        // Find the topmost visible modal
        const modals = document.querySelectorAll('.modal-overlay.visible');
        if (modals.length === 0) return;
        const modal = modals[modals.length - 1];
        e.preventDefault();

        switch (modal.id) {
          case 'modal-overwrite':
            invoke('respond_overwrite', { response: 'no' });
            releaseFocusTrap(modal);
            modal.classList.remove('visible');
            break;
          case 'modal-fallback':
            invoke('respond_fallback', { response: 'no' });
            releaseFocusTrap(modal);
            modal.classList.remove('visible');
            break;
          case 'modal-replace-confirm':
            $('#rc-no').click();
            break;
          case 'modal-delete-confirm':
            $('#dc-no').click();
            break;
          case 'modal-preflight':
            $('#pf-cancel').click();
            break;
          case 'modal-countdown':
            $('#cd-cancel').click();
            break;
          case 'modal-ffmpeg-missing':
            $('#ffmpeg-dl-no').click();
            break;
          case 'modal-choice':
            $('#choice-cancel').click();
            break;
          case 'modal-unknown-codec':
            $('#uc-cancel').click();
            break;
          default:
            releaseFocusTrap(modal);
            modal.classList.remove('visible');
        }
      });
    }

    // ── Replace-source confirmation (returns promise) ──
    function showReplaceConfirm() {
      return new Promise((resolve) => {
        const modal = $('#modal-replace-confirm');
        const names = queueData
          .filter(item => ['pending', 'probing'].includes((item.status || '').toLowerCase()))
          .map(item => item.fileName);
        const shown = names.slice(0, 10);
        if (names.length > shown.length) shown.push(`+${names.length - shown.length} more`);
        $('#modal-replace-title').textContent =
          `Replace ${names.length} source ${names.length === 1 ? 'file' : 'files'}?`;
        $('#replace-confirm-files').textContent = shown.join('\n');
        const dontAsk = $('#rc-dont-ask');
        dontAsk.checked = false;
        modal.classList.add('visible');
        trapFocusInModal(modal);
        const yesBtn = $('#rc-yes');
        const noBtn = $('#rc-no');
        // A repeated Enter from the Start button must not confirm a removal.
        noBtn.focus();
        function cleanup() {
          releaseFocusTrap(modal);
          modal.classList.remove('visible');
          yesBtn.removeEventListener('click', onYes);
          noBtn.removeEventListener('click', onNo);
        }
        function onYes() {
          if (dontAsk.checked) {
            skipReplaceConfirm = true;
            scheduleConfigSave();
          }
          cleanup();
          resolve(true);
        }
        function onNo() { cleanup(); resolve(false); }
        yesBtn.addEventListener('click', onYes);
        noBtn.addEventListener('click', onNo);
      });
    }

    // ── Delete-source confirmation (returns promise) ──
    function showDeleteConfirm() {
      return new Promise((resolve) => {
        const modal = $('#modal-delete-confirm');
        modal.classList.add('visible');
        trapFocusInModal(modal);
        const yesBtn = $('#dc-yes');
        const noBtn = $('#dc-no');
        // A repeated Enter from the Start button must not confirm a deletion.
        noBtn.focus();
        function cleanup() {
          releaseFocusTrap(modal);
          modal.classList.remove('visible');
          yesBtn.removeEventListener('click', onYes);
          noBtn.removeEventListener('click', onNo);
        }
        function onYes() { cleanup(); resolve(true); }
        function onNo()  { cleanup(); resolve(false); }
        yesBtn.addEventListener('click', onYes);
        noBtn.addEventListener('click', onNo);
      });
    }

    function showPreflightModal(warnings) {
      return new Promise((resolve) => {
        const modal = $('#modal-preflight');
        const tbody = $('#preflight-table-body');
        tbody.innerHTML = '';
        const hasMissing = warnings.some(w => w.missingTool);
        $('#modal-preflight-title').textContent = hasMissing
          ? 'Some files need additional tools for best results'
          : 'Some files will not be converted in full';

        for (const w of warnings) {
          const tr = document.createElement('tr');
          for (const text of [w.fileName, w.sourceType, w.actualOutcome, w.missingTool || '-']) {
            const td = document.createElement('td');
            td.textContent = text;
            tr.appendChild(td);
          }
          tbody.appendChild(tr);
        }

        const dlBtn = $('#pf-download');
        dlBtn.style.display = hasMissing ? '' : 'none';

        modal.classList.add('visible');
        trapFocusInModal(modal);
        function cleanup() {
          releaseFocusTrap(modal);
          modal.classList.remove('visible');
          dlBtn.removeEventListener('click', onDl);
          $('#pf-continue').removeEventListener('click', onCont);
          $('#pf-cancel').removeEventListener('click', onCancel);
        }
        function onDl()     { cleanup(); resolve('download'); }
        function onCont()   { cleanup(); resolve('continue'); }
        function onCancel() { cleanup(); resolve('cancel'); }
        dlBtn.addEventListener('click', onDl);
        $('#pf-continue').addEventListener('click', onCont);
        $('#pf-cancel').addEventListener('click', onCancel);
      });
    }

    // ── Post-batch countdown (§7.6) ──
    let countdownInterval = null;

    function startCountdown(action, seconds) {
      if (seconds <= 0) {
        executePostAction(action);
        return;
      }
      let remaining = seconds;
      const modal = $('#modal-countdown');
      const body = $('#countdown-body');
      const valueEl = $('#countdown-value');
      body.textContent = '';
      const s1 = document.createElement('strong');
      s1.textContent = action;
      const s2 = document.createElement('strong');
      s2.id = 'countdown-value';
      s2.textContent = remaining;
      body.append(s1, ' in ', s2, ' seconds...');
      modal.classList.add('visible');
      trapFocusInModal(modal);

      countdownInterval = setInterval(() => {
        remaining--;
        const v = modal.querySelector('#countdown-value');
        if (v) v.textContent = remaining;
        if (remaining <= 0) {
          clearCountdownTimer();
          modal.classList.remove('visible');
          executePostAction(action);
        }
      }, 1000);
    }

    function clearCountdownTimer() {
      if (countdownInterval) {
        clearInterval(countdownInterval);
        countdownInterval = null;
      }
    }

    async function executePostAction(action) {
      try {
        if (action === 'Custom Command') {
          customCommandRunning = true;
          updateBatchButtons();
          try {
            await invoke('run_custom_command', { command: txtCustomCmd.value });
          } finally {
            customCommandRunning = false;
            updateBatchButtons();
          }
        } else {
          await invoke('execute_post_batch_action', { action });
        }
      } catch (e) {
        appendLog(`[post-batch] Error: ${e}`);
      }
    }

    // ── Format seconds as HH:MM:SS ──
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

    // ═══════════════════════════════════════════════════════════════
    //  TAURI EVENT LISTENERS
    // ═══════════════════════════════════════════════════════════════

    // Window close protection during batch (§16.4)
    window.addEventListener('beforeunload', (e) => {
      if (batchRunning) {
        e.preventDefault();
        e.returnValue = '';
      }
    });

    function listenTauriEvents() {
      // Encoder detection complete
      listen('encoder-detection-done', async () => {
        encoderDetectionDone = true;
        try {
          const [ve] = await invoke('get_detected_encoders');
          videoEncoders = ve;
          updateEncoderSummary();
        } catch (e) {
          encoderSummary.textContent = 'Encoder detection failed';
        }
        if (chkPrecision.checked) applyPrecisionMode();
        updateRcModeVisibility();
        updateBatchButtons();
      });

      // ffmpeg not found - prompt to download
      listen('ffmpeg-missing', () => {
        encoderSummary.textContent = 'ffmpeg not found';
        const modal = document.querySelector('#modal-ffmpeg-missing');
        const body = document.querySelector('#ffmpeg-missing-body');
        modal.classList.add('visible');
        trapFocusInModal(modal);

        document.querySelector('#ffmpeg-dl-yes').onclick = async () => {
          releaseFocusTrap(modal);
          modal.classList.remove('visible');
          encoderSummary.textContent = 'Downloading ffmpeg...';
          try {
            await invoke('download_ffmpeg');
          } catch (e) {
            encoderSummary.textContent = 'Download failed: ' + e;
            body.textContent = 'Download failed: ' + e + '. You can install ffmpeg manually and restart the app.';
            modal.classList.add('visible');
            trapFocusInModal(modal);
          }
        };

        document.querySelector('#ffmpeg-dl-no').onclick = () => {
          releaseFocusTrap(modal);
          modal.classList.remove('visible');
          encoderSummary.textContent = 'ffmpeg not found - install ffmpeg and restart';
        };
      });

      // Download progress updates
      listen('ffmpeg-download-progress', (event) => {
        encoderSummary.textContent = event.payload;
      });

      // Log messages
      const logHeard = listen('log', (event) => {
        appendLog(event.payload);
      });

      // ffmpeg stderr lines
      listen('ffmpeg-stderr', (event) => {
        appendLog(event.payload);
      });

      // Per-file progress (duration-based)
      listen('file-progress', (event) => {
        const { percent, timeSecs, totalSecs, pass } = event.payload;
        progressBar.style.width = percent.toFixed(1) + '%';
        if (progressBarContainer) progressBarContainer.setAttribute('aria-valuenow', Math.round(percent));
        const elapsed = formatDuration(timeSecs);
        const total = formatDuration(totalSecs);
        const passLabel = pass ? ` - Pass ${pass.current}/${pass.total}` : '';

        // ETA: wall-clock elapsed vs media time progress
        let etaLabel = '';
        if (fileEncodeStart > 0 && timeSecs > 1) {
          const wallElapsed = (performance.now() - fileEncodeStart) / 1000;
          const speed = timeSecs / wallElapsed;
          if (speed > 0) {
            const remaining = (totalSecs - timeSecs) / speed;
            const formatted = formatEta(remaining);
            if (formatted) etaLabel = ` - ETA ${formatted}`;
          }
        }

        jobProgressText.textContent = `${elapsed} / ${total} (${percent.toFixed(0)}%)${passLabel}${etaLabel}`;

        // Title bar: show percentage, file count, and ETA
        if (batchTotalFiles > 0) {
          const overallPct = Math.round(((batchCurrentFile - 1) / batchTotalFiles) * 100 + (1 / batchTotalFiles) * percent);
          const etaShort = etaLabel ? etaLabel.replace(' - ', ' ') : '';
          document.title = `[${overallPct}%] ${batchCurrentFile}/${batchTotalFiles}${etaShort} - ${defaultTitle}`;
        }
        // Interpolate into overall batch bar
        if (batchTotalFiles > 0) {
          const completedPct = ((batchCurrentFile - 1) / batchTotalFiles) * 100;
          const filePortion = (1 / batchTotalFiles) * percent;
          batchProgressBar.style.width = (completedPct + filePortion).toFixed(1) + '%';
          if (batchProgressBarContainer) batchProgressBarContainer.setAttribute('aria-valuenow', Math.round(completedPct + filePortion));
        }
        // Advance green fill on the currently-encoding queue row (by cached index)
        if (currentEncodingIndex >= 0) {
          const encodingRow = queueBody.children[currentEncodingIndex];
          if (encodingRow) {
            currentEncodeProgress = percent.toFixed(1) + '%';
            encodingRow.style.setProperty('--encode-progress', currentEncodeProgress);
          }
        }
      });

      // The check of an output against its original, one step at a time. It
      // reads the whole file, so it takes minutes on a long film.
      listen('check-progress', (event) => {
        const [step, percent] = event.payload;
        if (jobStatus.textContent !== step) {
          setStatus(step);
          announceStatus(step);
        }
        progressBar.style.width = percent + '%';
        if (progressBarContainer) progressBarContainer.setAttribute('aria-valuenow', Math.round(percent));
        jobProgressText.textContent = `${Math.round(percent)}%`;
        document.title = `[${step} ${Math.round(percent)}%] - ${defaultTitle}`;
      });

      // Queue item updated (status change) - patch only the affected row
      // instead of walking the entire queue table. Also tracks the currently-
      // encoding row index so the file-progress listener can skip querySelector.
      listen('queue-item-updated', (event) => {
        const [index, status] = event.payload;
        if (index >= 0 && index < queueData.length) {
          queueData[index].status = status;
        }
        const statusLower = (status || 'pending').toLowerCase();
        // Track the currently-encoding row for file-progress
        if (statusLower === 'encoding') {
          currentEncodingIndex = index;
        } else if (currentEncodingIndex === index) {
          currentEncodingIndex = -1;
        }
        // Patch the single row if it exists; fall back to full render if row count mismatches
        const tr = queueBody.children[index];
        if (tr && queueBody.children.length === queueData.length) {
          const wantClass = `status-${statusLower}` + (selectedRows.has(index) ? ' selected' : '');
          if (tr.className !== wantClass) {
            tr.className = wantClass;
            tr.style.removeProperty('--encode-progress');
          }
          const c8 = tr.children[8];
          const badge = c8 && c8.firstChild;
          if (badge) {
            const icon = STATUS_ICONS[statusLower] || '';
            badge.innerHTML = '';
            if (icon) {
              const iconSpan = document.createElement('span');
              iconSpan.className = 'status-icon';
              iconSpan.innerHTML = icon;
              badge.appendChild(iconSpan);
            }
            badge.appendChild(document.createTextNode(statusLabel(status)));
            tr.dataset.status = statusLower;
          }
        } else {
          renderQueue();
        }
        updateBatchButtons();
      });

      // Queue item probed - the backend emits the full post-probe row as
      // payload (#3c), so we patch queueData[index] in place and schedule
      // a debounced render instead of refetching the whole queue. This
      // keeps the probe storm on large queues (~15k files) off the IPC
      // critical path: no get_queue clone, no ~6.5 MB JSON round trip per
      // probe event. renderQueue() is already a differential update, so
      // the DOM cost is bounded to cells that actually changed.
      listen('queue-item-probed', (event) => {
        const [index, item] = event.payload;
        if (index >= queueData.length) {
          // Index out of sync with frontend state — fall back to a full
          // refresh so we don't silently desync.
          scheduleQueueRefresh();
          return;
        }
        queueData[index] = item;
        scheduleQueueRender();
      });

      // Batch started
      listen('batch-started', () => {
        batchRunning = true;
        startPending = false;
        btnPause.textContent = 'Pause';
        setStatus('Encoding...');
        announceStatus('Encoding started');
        document.querySelector('#bottom-panel')?.classList.add('is-encoding');
        updateBatchButtons();
        returnFocus(btnPause);
      });

      // Batch progress (file count)
      listen('batch-progress', (event) => {
        const { current, total } = event.payload;
        batchCurrentFile = current;
        batchTotalFiles = total;
        fileEncodeStart = performance.now();
        setStatus(`Encoding file ${current} of ${total}`);
        announceStatus(`Encoding file ${current} of ${total}`);
        // Reset per-file progress bar when a new file starts
        progressBar.style.width = '0%';
        if (progressBarContainer) progressBarContainer.setAttribute('aria-valuenow', 0);
        jobProgressText.textContent = '0%';
        // Update overall batch progress bar (completed files only)
        const batchPct = total > 0 ? ((current - 1) / total) * 100 : 0;
        batchProgressBar.style.width = batchPct + '%';
        if (batchProgressBarContainer) batchProgressBarContainer.setAttribute('aria-valuenow', Math.round(batchPct));
      });

      // Batch status label (current file name)
      listen('batch-status', (event) => {
        setStatus('Encoding...');
        jobFile.textContent = event.payload;
        jobFile.title = event.payload;
        announceStatus('Encoding ' + event.payload);
      });

      // Batch command label
      listen('batch-command', (event) => {
        statusCmd.textContent = event.payload;
        statusCmd.title = event.payload;
      });

      // Wave progress (Phase 3)
      listen('wave-progress', (event) => {
        const { wave, totalWaves, fileInWave, waveSize } = event.payload;
        if (totalWaves > 0) {
          setStatus(`Wave ${wave}/${totalWaves} [${fileInWave}/${waveSize} files] - Encoding file ${batchCurrentFile} of ${batchTotalFiles}`);
        }
      });

      // Wave status (Phase 3)
      listen('wave-status', (event) => {
        setStatus(event.payload);
      });

      // Batch finished
      listen('batch-finished', async (event) => {
        batchRunning = false;
        document.querySelector('#bottom-panel')?.classList.remove('is-encoding');
        currentEncodingIndex = -1;
        fileEncodeStart = 0;
        document.title = defaultTitle;
        btnPause.textContent = 'Pause';
        setStatus('No job running');
        statusCmd.textContent = '';
        jobFile.textContent = '';
        jobProgressText.textContent = '';
		currentEncodeProgress = '';
        progressBar.style.width = '0%';
        batchProgressBar.style.width = '0%';
        if (progressBarContainer) progressBarContainer.setAttribute('aria-valuenow', 0);
        if (batchProgressBarContainer) batchProgressBarContainer.setAttribute('aria-valuenow', 0);
        announceStatus('Batch finished');
        updateBatchButtons();

        // Auto-clear completed items if enabled
        if (chkAutoClear.checked) {
          try {
            await invoke('clear_completed');
          } catch (e) {
            console.warn('Auto-clear failed:', e);
          }
        }

        // Re-fetch queue (statuses may not be synced yet - queue-sync-complete
        // fires after the backend writes final statuses to the shared queue).
        selectedRows.clear();
        await fetchQueue();
        renderQueue();
      });

      // Queue sync complete — the backend syncs queue statuses after
      // batch-finished fires. Re-fetch to pick up the authoritative state,
      // then auto-continue if new files were added during the batch.
      listen('queue-sync-complete', async () => {
        await fetchQueue();
        renderQueue();

        // Auto-continue: if new files were added during the batch, start another.
        // Check batchWasCancelled BEFORE clearing it so a user cancel actually
        // prevents auto-continue.
        if (!batchRunning && !batchWasCancelled) {
          const hasPending = queueData.some(i => (i.status || '').toLowerCase() === 'pending');
          if (hasPending) {
            startBatch(deleteSourceConfirmed, true);
          }
        }
        batchWasCancelled = false;
      });

      // Overwrite prompt from backend
      listen('overwrite-prompt', (event) => {
        const filename = event.payload;
        $('#overwrite-body').textContent = `Output file already exists:\n${filename}\n\nOverwrite?`;
        const owModal = $('#modal-overwrite');
        owModal.classList.add('visible');
        trapFocusInModal(owModal);
        // Enter must not write over a file.
        $('#ow-no').focus();
      });

      // Fallback prompt from backend
      listen('fallback-prompt', (event) => {
        const filename = event.payload;
        $('#fallback-body').textContent =
          `Hardware encoder failed for "${filename}".\nFall back to software encoding for this file and continue?`;
        const fbModal = $('#modal-fallback');
        fbModal.classList.add('visible');
        trapFocusInModal(fbModal);
      });

      // Toast notification (§7.7)
      listen('toast', async (event) => {
        try {
          // Tauri v2 notification plugin
          const permitted = await invoke('plugin:notification|is_permission_granted');
          if (!permitted) {
            await invoke('plugin:notification|request_permission');
          }
          await invoke('plugin:notification|notify', {
            title: 'Honey, I Shrunk The Vids',
            body: event.payload,
          });
        } catch (e) {
          console.warn('Notification error:', e);
        }
      });

      // Post-batch action (§7.6)
      listen('post-batch', (event) => {
        const { action, countdown } = event.payload;
        startCountdown(action, countdown);
      });

      // Log lines sent before this listener is in place are lost.
      return logHeard;
    }

