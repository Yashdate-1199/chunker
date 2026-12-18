(function (root, factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) {
    module.exports = api;
  }
  if (typeof window !== 'undefined' && typeof document !== 'undefined') {
    root.ChunkerApp = api;
    document.addEventListener('DOMContentLoaded', () => {
      api.mountUi();
    });
  }
})(typeof globalThis !== 'undefined' ? globalThis : this, function () {
  'use strict';

  const TAB_CONFIG = {
    split: {
      id: 'split',
      label: 'Split',
      command: 'run_split',
      actionLabel: 'Split File',
      operation: 'Split',
    },
    verify: {
      id: 'verify',
      label: 'Verify',
      command: 'run_verify',
      actionLabel: 'Verify Bundle',
      operation: 'Verify',
    },
    merge: {
      id: 'merge',
      label: 'Merge',
      command: 'run_merge',
      actionLabel: 'Merge File',
      operation: 'Merge',
    },
  };

  function parsePositiveSafeIntegerMib(raw) {
    if (typeof raw !== 'string') {
      return { ok: false, error: 'Invalid input: chunk size must be at least 1 MiB' };
    }
    const trimmed = raw.trim();
    if (!/^[0-9]+$/.test(trimmed)) {
      return {
        ok: false,
        error: 'Invalid input: chunk size must be a positive whole number of MiB',
      };
    }
    if (/^0+$/.test(trimmed)) {
      return { ok: false, error: 'Invalid input: chunk size must be at least 1 MiB' };
    }
    const value = Number(trimmed);
    const normalized = trimmed.replace(/^0+/, '');
    if (!Number.isSafeInteger(value) || value < 1 || String(value) !== normalized) {
      return { ok: false, error: 'Invalid input: chunk size is too large' };
    }
    return { ok: true, value };
  }

  function formatByteCount(bytes) {
    if (typeof bytes !== 'number' || !Number.isFinite(bytes) || bytes <= 0) {
      return '0 bytes';
    }
    if (bytes < 1024) {
      return `${bytes} bytes`;
    }
    const mib = bytes / (1024 * 1024);
    if (mib >= 1) {
      return `${bytes.toLocaleString('en-US')} bytes (${mib.toFixed(2)} MiB)`;
    }
    const kib = bytes / 1024;
    return `${bytes.toLocaleString('en-US')} bytes (${kib.toFixed(1)} KiB)`;
  }

  function formatMetricsFromProgress(progress) {
    if (!progress) {
      return {
        chunkText: '0 / 0 chunks',
        bytesText: '0 bytes',
        percent: 0,
        isFinalizing: false,
      };
    }

    const totalChunks = progress.total_chunks || 0;
    const chunkNumber =
      totalChunks === 0 ? 0 : Math.min((progress.current_chunk || 0) + 1, totalChunks);
    const totalBytes = progress.total_bytes || 0;
    const processedBytes = progress.bytes_processed || 0;

    if (totalBytes === 0) {
      return {
        chunkText: `${chunkNumber} / ${totalChunks} chunks`,
        bytesText: '0 bytes',
        percent: 0,
        isFinalizing: processedBytes === 0,
      };
    }

    const clamped = Math.min(processedBytes, totalBytes);
    const percent = Math.min(100, Math.floor((clamped / totalBytes) * 100));
    return {
      chunkText: `${chunkNumber} / ${totalChunks} chunks`,
      bytesText: `${formatByteCount(clamped)} / ${formatByteCount(totalBytes)}`,
      percent,
      isFinalizing: clamped >= totalBytes,
    };
  }

  const APPEARANCE_STORAGE_KEY = 'chunker.appearance';
  const VALID_APPEARANCES = new Set(['system', 'light', 'dark']);

  function normalizeAppearance(raw) {
    return VALID_APPEARANCES.has(raw) ? raw : 'system';
  }

  function deriveStatusView(state) {
    const metrics = formatMetricsFromProgress(state.progress);

    if (state.shutdownPending) {
      if (state.phase === 'running') {
        return {
          badge: 'Cancelling on Close',
          badgeClass: 'badge-cancelling',
          stateKey: 'finalizing',
          phaseLabel: 'Stopping',
          resultTitle: 'Cancelling on close',
          chunkText: metrics.chunkText,
          bytesText: metrics.bytesText,
          percent: metrics.percent,
          message: 'Waiting for active operation cleanup before closing...',
          reuseText: '',
          locked: true,
          canCancel: true,
        };
      }
      return {
        badge: 'Closing',
        badgeClass: 'badge-cancelling',
        stateKey: 'cancelled',
        phaseLabel: 'Stopped',
        resultTitle: 'Closing',
        chunkText: metrics.chunkText,
        bytesText: metrics.bytesText,
        percent: metrics.percent,
        message: state.detail || 'Shutdown in progress; new operations cannot be started.',
        reuseText: '',
        locked: true,
        canCancel: false,
      };
    }

    switch (state.phase) {
      case 'idle':
        return {
          badge: 'Idle',
          badgeClass: 'badge-idle',
          stateKey: 'idle',
          phaseLabel: 'Progress',
          resultTitle: 'Ready',
          chunkText: '0 / 0 chunks',
          bytesText: '0 bytes',
          percent: 0,
          message: state.detail || 'Select an operation to begin.',
          reuseText: '',
          locked: false,
          canCancel: false,
        };
      case 'running':
        return {
          badge: metrics.isFinalizing ? 'Finalizing' : state.operation || 'Running',
          badgeClass: metrics.isFinalizing ? 'badge-finalizing' : 'badge-running',
          stateKey: metrics.isFinalizing ? 'finalizing' : 'running',
          phaseLabel: metrics.isFinalizing ? 'Finalizing' : state.operation || 'Running',
          resultTitle: metrics.isFinalizing
            ? 'Finishing operation'
            : `${state.operation || 'Operation'} running`,
          chunkText: metrics.chunkText,
          bytesText: metrics.bytesText,
          percent: metrics.percent,
          message: metrics.isFinalizing
            ? 'Finalizing verification and file output...'
            : `${state.operation || 'Operation'} in progress...`,
          reuseText: '',
          locked: true,
          canCancel: true,
        };
      case 'success':
        return {
          badge: 'Completed',
          badgeClass: 'badge-success',
          stateKey: 'success',
          phaseLabel: 'Progress',
          resultTitle: 'Complete',
          chunkText: metrics.chunkText,
          bytesText: metrics.bytesText,
          percent: metrics.percent,
          message: state.detail,
          reuseText:
            typeof state.reusedChunks === 'number' && state.reusedChunks > 0
              ? `Reused chunks: ${state.reusedChunks}`
              : '',
          locked: false,
          canCancel: false,
        };
      case 'cancelled':
        return {
          badge: 'Cancelled',
          badgeClass: 'badge-error',
          stateKey: 'cancelled',
          phaseLabel: 'Stopped',
          resultTitle: 'Operation cancelled',
          chunkText: metrics.chunkText,
          bytesText: metrics.bytesText,
          percent: metrics.percent,
          message: state.detail || 'Operation cancelled.',
          reuseText: '',
          locked: false,
          canCancel: false,
        };
      case 'warning':
        return {
          badge: 'Warning',
          badgeClass: 'badge-warning',
          stateKey: 'warning',
          phaseLabel: 'Warning',
          resultTitle: "Merged, but couldn't confirm it's safely on disk",
          chunkText: metrics.chunkText,
          bytesText: metrics.bytesText,
          percent: metrics.percent,
          message:
            state.detail ||
            "Merged, but couldn't confirm it's safely on disk.",
          reuseText: '',
          locked: false,
          canCancel: false,
        };
      case 'error':
      default:
        return {
          badge: 'Error',
          badgeClass: 'badge-error',
          stateKey: 'error',
          phaseLabel: 'Progress',
          resultTitle: 'Operation failed',
          chunkText: metrics.chunkText,
          bytesText: metrics.bytesText,
          percent: metrics.percent,
          message: state.detail || 'Operation failed.',
          reuseText: '',
          locked: false,
          canCancel: false,
        };
    }
  }

  function successMessage(result, key, label, completed) {
    const exact = result?.[key];
    if (typeof exact === 'string' && exact.length > 0) {
      return `${label}: ${exact}`;
    }
    const message = `${completed}. Some characters couldn't be displayed.`;
    const hint = result?.display_path;
    if (exact === null && typeof hint === 'string' && hint.length > 0) {
      return `${message} Approximate path: ${hint}`;
    }
    return message;
  }

  async function executeMergeWithConsent({
    bundlePath,
    outputPath,
    createProgressChannel,
    invoke,
    ask,
    isShuttingDown,
    onLockChange,
  }) {
    const initialBundle = bundlePath;
    const initialOutput = outputPath && outputPath.length > 0 ? outputPath : null;
    const setLocked = typeof onLockChange === 'function' ? onLockChange : () => {};
    const shuttingDown = typeof isShuttingDown === 'function' ? isShuttingDown : () => false;

    setLocked(true);
    try {
      try {
        const result = await invoke(TAB_CONFIG.merge.command, {
          bundlePath: initialBundle,
          outputPath: initialOutput,
          force: false,
          onProgress: createProgressChannel(),
        });
        return { status: 'ok', result };
      } catch (firstErr) {
        const actionable =
          firstErr &&
          firstErr.code === 'DestinationAlreadyExists' &&
          typeof firstErr.path === 'string' &&
          firstErr.path.length > 0;
        if (!actionable) {
          return { status: 'error', error: firstErr };
        }

        const returnedPath = firstErr.path;
        let confirmed;
        try {
          confirmed = await ask(
            `Destination already exists:\n${returnedPath}\n\nOverwrite existing file?`,
            {
              title: 'Confirm Overwrite',
              kind: 'warning',
            },
          );
        } catch (askErr) {
          if (shuttingDown()) {
            return {
              status: 'shutdown',
              error: { code: 'Cancelled', message: 'Operation cancelled.', path: null },
            };
          }
          return { status: 'error', error: askErr };
        }

        if (shuttingDown()) {
          return {
            status: 'shutdown',
            error: { code: 'Cancelled', message: 'Operation cancelled.', path: null },
          };
        }
        if (!confirmed) {
          return { status: 'declined', error: firstErr };
        }

        try {
          const retryResult = await invoke(TAB_CONFIG.merge.command, {
            bundlePath: initialBundle,
            outputPath: returnedPath,
            force: true,
            onProgress: createProgressChannel(),
          });
          return { status: 'ok', result: retryResult };
        } catch (retryErr) {
          return { status: 'error', error: retryErr };
        }
      }
    } finally {
      if (!shuttingDown()) {
        setLocked(false);
      }
    }
  }

  function normalizeGuiError(err) {
    if (err && typeof err.message === 'string') {
      return err;
    }
    if (typeof err === 'string') {
      return { code: 'Unknown', message: err, path: null };
    }
    return { code: 'Unknown', message: 'Unexpected application error.', path: null };
  }

  function mountUi(options = {}) {
    const win = options.window !== undefined ? options.window : window;
    const doc = options.document !== undefined ? options.document : document;
    const tauri =
      options.tauri !== undefined ? options.tauri : win && win.__TAURI__;
    if (!tauri || !tauri.core || !tauri.dialog || !tauri.event) {
      return;
    }

    const { invoke, Channel } = tauri.core;
    const { open, save, ask } = tauri.dialog;
    const { listen } = tauri.event;

    const el = {
      appearanceSelect: doc.getElementById('appearance-select'),
      panes: Array.from(doc.querySelectorAll('.cp-pane')),
      tabs: Array.from(doc.querySelectorAll('.tab-button')),
      panels: Array.from(doc.querySelectorAll('.tab-panel')),
      splitInput: doc.getElementById('split-input-path'),
      splitSourceTitle: doc.getElementById('split-source-title'),
      splitSourceMeta: doc.getElementById('split-source-meta'),
      splitPickInput: doc.getElementById('split-pick-input'),
      splitPickInputLabel: doc.getElementById('split-pick-input-label'),
      splitClearInput: doc.getElementById('split-clear-input'),
      splitOutput: doc.getElementById('split-output-dir'),
      splitPickOutput: doc.getElementById('split-pick-output'),
      splitClearOutput: doc.getElementById('split-clear-output'),
      splitChunkSize: doc.getElementById('split-chunk-size'),
      splitSubmit: doc.getElementById('split-submit'),
      verifyBundle: doc.getElementById('verify-bundle-path'),
      verifyBundleTitle: doc.getElementById('verify-bundle-title'),
      verifyBundleMeta: doc.getElementById('verify-bundle-meta'),
      verifyPickBundle: doc.getElementById('verify-pick-bundle'),
      verifyPickBundleLabel: doc.getElementById('verify-pick-bundle-label'),
      verifyClearBundle: doc.getElementById('verify-clear-bundle'),
      verifySubmit: doc.getElementById('verify-submit'),
      mergeBundle: doc.getElementById('merge-bundle-path'),
      mergeBundleTitle: doc.getElementById('merge-bundle-title'),
      mergeBundleMeta: doc.getElementById('merge-bundle-meta'),
      mergePickBundle: doc.getElementById('merge-pick-bundle'),
      mergePickBundleLabel: doc.getElementById('merge-pick-bundle-label'),
      mergeClearBundle: doc.getElementById('merge-clear-bundle'),
      mergeOutput: doc.getElementById('merge-output-path'),
      mergePickOutput: doc.getElementById('merge-pick-output'),
      mergeClearOutput: doc.getElementById('merge-clear-output'),
      mergeSubmit: doc.getElementById('merge-submit'),
      statusPanel: doc.getElementById('status-panel'),
      statusBadge: doc.getElementById('status-badge'),
      statusBlocks: Array.from(doc.querySelectorAll('.studio-block')),
      statusResult:
        doc.getElementById('status-result') ||
        Array.from(doc.querySelectorAll('.studio-result'))[0] ||
        null,
      statusActions:
        doc.getElementById('status-actions') ||
        Array.from(doc.querySelectorAll('.studio-status-actions'))[0] ||
        null,
      cancelButton: doc.getElementById('cancel-button'),
      statusChunks: doc.getElementById('status-chunks'),
      statusBytes: doc.getElementById('status-bytes'),
      statusProgress: doc.getElementById('status-progress'),
      statusProgressFill: doc.getElementById('status-progress-fill'),
      statusPercent: doc.getElementById('status-percent'),
      statusPhaseLabel: doc.getElementById('status-phase-label'),
      statusResultTitle: doc.getElementById('status-result-title'),
      statusMessage: doc.getElementById('status-message'),
      statusReuse: doc.getElementById('status-reuse'),
    };

    const formInputs = [
      el.splitInput,
      el.splitPickInput,
      el.splitClearInput,
      el.splitOutput,
      el.splitPickOutput,
      el.splitClearOutput,
      el.splitChunkSize,
      el.splitSubmit,
      el.verifyBundle,
      el.verifyPickBundle,
      el.verifyClearBundle,
      el.verifySubmit,
      el.mergeBundle,
      el.mergePickBundle,
      el.mergeClearBundle,
      el.mergeOutput,
      el.mergePickOutput,
      el.mergeClearOutput,
      el.mergeSubmit,
      ...el.tabs,
    ].filter(Boolean);

    const statusState = {
      phase: 'idle',
      operation: 'Split',
      progress: null,
      shutdownPending: false,
      detail: '',
      reusedChunks: 0,
    };
    let operationGeneration = 0;
    let announcementGeneration = 0;
    let pendingAnnouncementHandle = null;
    let lastErrorMessage = '';
    let activeTabId =
      (el.tabs.find((tab) => tab.getAttribute('aria-selected') === 'true') || el.tabs[0])?.dataset
        ?.tab || 'split';
    let panelAnimation = null;

    function syncTabFocusability() {
      for (const tab of el.tabs) {
        const selected = tab.dataset.tab === activeTabId;
        tab.setAttribute('aria-selected', selected ? 'true' : 'false');
        tab.setAttribute('tabindex', selected ? '0' : '-1');
      }
    }
    syncTabFocusability();

    const themeRoot = doc.documentElement || null;
    const matchMedia = win && typeof win.matchMedia === 'function' ? win.matchMedia.bind(win) : null;
    const darkMql = matchMedia ? matchMedia('(prefers-color-scheme: dark)') : null;
    const reducedMotionMql = matchMedia ? matchMedia('(prefers-reduced-motion: reduce)') : null;
    const pointerHoverMql = matchMedia
      ? matchMedia('(hover: hover) and (prefers-reduced-motion: no-preference)')
      : null;

    function readStoredAppearance() {
      try {
        if (!win || !win.localStorage || typeof win.localStorage.getItem !== 'function') {
          return 'system';
        }
        return normalizeAppearance(win.localStorage.getItem(APPEARANCE_STORAGE_KEY));
      } catch (_ignored) {
        return 'system';
      }
    }

    function writeStoredAppearance(value) {
      try {
        if (win && win.localStorage && typeof win.localStorage.setItem === 'function') {
          win.localStorage.setItem(APPEARANCE_STORAGE_KEY, value);
        }
      } catch (_ignored) {
        // Keep selected theme active for this session even if storage writes fail.
      }
    }

    let currentAppearance = readStoredAppearance();

    function applyAppearance(nextValue, { persist = true } = {}) {
      currentAppearance = normalizeAppearance(nextValue);
      const osDark = Boolean(darkMql && darkMql.matches);
      const resolved = currentAppearance === 'system' ? (osDark ? 'dark' : 'light') : currentAppearance;

      if (el.appearanceSelect) {
        el.appearanceSelect.value = currentAppearance;
      }
      if (themeRoot) {
        if (themeRoot.dataset) {
          themeRoot.dataset.appearance = currentAppearance;
          themeRoot.dataset.resolvedAppearance = resolved;
        }
        if (themeRoot.style) {
          themeRoot.style.colorScheme = currentAppearance === 'system' ? 'light dark' : currentAppearance;
        }
      }
      if (persist) {
        writeStoredAppearance(currentAppearance);
      }
    }

    function onColorSchemeChange() {
      if (currentAppearance === 'system') {
        applyAppearance('system', { persist: false });
      }
    }

    function addMediaChangeListener(mql, handler) {
      if (!mql) {
        return;
      }
      if (typeof mql.addEventListener === 'function') {
        mql.addEventListener('change', handler);
      } else if (typeof mql.addListener === 'function') {
        mql.addListener(handler);
      }
    }

    function removeMediaChangeListener(mql, handler) {
      if (!mql) {
        return;
      }
      if (typeof mql.removeEventListener === 'function') {
        mql.removeEventListener('change', handler);
      } else if (typeof mql.removeListener === 'function') {
        mql.removeListener(handler);
      }
    }

    function setTextIfChanged(element, nextText) {
      if (element && element.textContent !== nextText) {
        element.textContent = nextText;
      }
    }

    function setHiddenIfChanged(element, nextHidden) {
      if (element && element.hidden !== nextHidden) {
        element.hidden = nextHidden;
      }
    }

    addMediaChangeListener(darkMql, onColorSchemeChange);

    if (el.appearanceSelect) {
      el.appearanceSelect.addEventListener('change', () => {
        applyAppearance(el.appearanceSelect.value, { persist: true });
      });
    }
    applyAppearance(currentAppearance, { persist: false });

    function scheduleAnnouncementTurn(cb) {
      if (requestFrame) {
        return { kind: 'raf', id: requestFrame(cb) };
      }
      if (win && typeof win.setTimeout === 'function') {
        return { kind: 'timeout', id: win.setTimeout(cb, 0) };
      }
      return { kind: 'none', id: null };
    }

    function cancelPendingAnnouncement() {
      announcementGeneration += 1;
      if (!pendingAnnouncementHandle) {
        return;
      }
      if (pendingAnnouncementHandle.kind === 'raf') {
        cancelFrame(pendingAnnouncementHandle.id);
      } else if (
        pendingAnnouncementHandle.kind === 'timeout' &&
        win &&
        typeof win.clearTimeout === 'function'
      ) {
        win.clearTimeout(pendingAnnouncementHandle.id);
      }
      pendingAnnouncementHandle = null;
    }

    function revealStatusTarget(target) {
      if (!target || typeof target.scrollIntoView !== 'function') {
        return;
      }
      const reduced = Boolean(reducedMotionMql && reducedMotionMql.matches);
      target.scrollIntoView({
        block: 'nearest',
        inline: 'nearest',
        behavior: reduced ? 'auto' : 'smooth',
      });
    }

    function replayErrorAnnouncement(expectedText) {
      cancelPendingAnnouncement();
      const expectedToken = announcementGeneration;
      const isStillActiveError = () =>
        mounted &&
        expectedToken === announcementGeneration &&
        statusState.phase === 'error' &&
        !statusState.shutdownPending;

      pendingAnnouncementHandle = scheduleAnnouncementTurn(() => {
        pendingAnnouncementHandle = null;
        if (!isStillActiveError()) {
          return;
        }
        if (el.statusMessage) {
          el.statusMessage.textContent = '';
        }
        pendingAnnouncementHandle = scheduleAnnouncementTurn(() => {
          pendingAnnouncementHandle = null;
          if (!isStillActiveError()) {
            return;
          }
          if (el.statusMessage) {
            el.statusMessage.textContent = expectedText;
          }
        });
      });
    }

    function renderStatus() {
      cancelPendingAnnouncement();
      if (statusState.phase !== 'error' || statusState.shutdownPending) {
        lastErrorMessage = '';
      }
      const view = deriveStatusView(statusState);
      el.statusBadge.textContent = view.badge;
      el.statusBadge.className = `badge ${view.badgeClass}`;
      if (el.statusPanel && el.statusPanel.dataset) {
        el.statusPanel.dataset.state = view.stateKey;
      }
      el.statusChunks.textContent = view.chunkText;
      el.statusBytes.textContent = view.bytesText;
      el.statusProgress.value = view.percent;
      if (el.statusProgressFill && el.statusProgressFill.style) {
        el.statusProgressFill.style.width = `${view.percent}%`;
      }
      if (el.statusBlocks.length > 0) {
        const litCount =
          view.percent >= 100
            ? el.statusBlocks.length
            : Math.floor((view.percent / 100) * el.statusBlocks.length);
        el.statusBlocks.forEach((block, idx) => {
          if (block && block.classList && typeof block.classList.toggle === 'function') {
            block.classList.toggle('is-done', idx < litCount);
          }
        });
      }
      if (el.statusPercent) {
        el.statusPercent.textContent = `${view.percent}%`;
      }
      if (el.statusPhaseLabel) {
        el.statusPhaseLabel.textContent = view.phaseLabel;
      }
      setTextIfChanged(el.statusResultTitle, view.resultTitle);
      setTextIfChanged(el.statusMessage, view.message);

      const nextReuseText = view.reuseText || '';
      setTextIfChanged(el.statusReuse, nextReuseText);
      setHiddenIfChanged(el.statusReuse, !nextReuseText);

      for (const control of formInputs) {
        control.disabled = view.locked;
      }
      el.cancelButton.disabled = !view.canCancel;
    }

    function setActiveTab(tabId) {
      if (statusState.phase === 'running' || statusState.shutdownPending || tabId === activeTabId) {
        return;
      }
      activeTabId = tabId;
      for (const tab of el.tabs) {
        const selected = tab.dataset.tab === tabId;
        tab.classList.toggle('is-active', selected);
        tab.setAttribute('aria-selected', selected ? 'true' : 'false');
        tab.setAttribute('tabindex', selected ? '0' : '-1');
      }
      let activePanel = null;
      for (const panel of el.panels) {
        const inactive = panel.dataset.panel !== tabId;
        panel.hidden = inactive;
        panel.inert = inactive;
        if (!inactive) {
          activePanel = panel;
        }
      }
      if (panelAnimation && typeof panelAnimation.cancel === 'function') {
        panelAnimation.cancel();
        panelAnimation = null;
      }
      const reduced = Boolean(reducedMotionMql && reducedMotionMql.matches);
      if (!reduced && activePanel && typeof activePanel.animate === 'function') {
        panelAnimation = activePanel.animate(
          [
            { opacity: 0.78, transform: 'translateY(4px)' },
            { opacity: 1, transform: 'translateY(0)' },
          ],
          { duration: 150, easing: 'cubic-bezier(0.2, 0.7, 0.2, 1)' },
        );
      }
    }

    const activePaneGlows = [];
    const requestFrame =
      win && typeof win.requestAnimationFrame === 'function'
        ? win.requestAnimationFrame.bind(win)
        : null;
    const cancelFrame =
      win && typeof win.cancelAnimationFrame === 'function'
        ? win.cancelAnimationFrame.bind(win)
        : () => {};

    function isPointerGlowEnabled() {
      return Boolean(requestFrame && pointerHoverMql && pointerHoverMql.matches);
    }

    function resetPaneGlow(pane) {
      if (!pane || !pane.style || typeof pane.style.setProperty !== 'function') {
        return;
      }
      pane.style.setProperty('--mx', '50%');
      pane.style.setProperty('--my', '50%');
      pane.style.setProperty('--dx', '0px');
      pane.style.setProperty('--dy', '0px');
    }

    function cancelPaneGlow(entry, { resetStyles = false } = {}) {
      entry.state.inside = false;
      entry.state.point = null;
      if (entry.state.rafId !== null) {
        cancelFrame(entry.state.rafId);
        entry.state.rafId = null;
      }
      if (resetStyles) {
        resetPaneGlow(entry.pane);
      }
    }

    function onPointerPreferenceChange() {
      if (!isPointerGlowEnabled()) {
        for (const entry of activePaneGlows) {
          cancelPaneGlow(entry, { resetStyles: true });
        }
      }
    }

    if (pointerHoverMql && requestFrame) {
      addMediaChangeListener(pointerHoverMql, onPointerPreferenceChange);
      for (const pane of el.panes) {
        const entry = {
          pane,
          state: {
            rafId: null,
            inside: false,
            point: null,
          },
        };
        activePaneGlows.push(entry);

        pane.addEventListener('pointermove', (event) => {
          if (!isPointerGlowEnabled()) {
            return;
          }
          entry.state.inside = true;
          entry.state.point = { clientX: event.clientX, clientY: event.clientY };
          if (entry.state.rafId !== null) {
            return;
          }
          entry.state.rafId = requestFrame(() => {
            entry.state.rafId = null;
            if (
              !isPointerGlowEnabled() ||
              !entry.state.inside ||
              !entry.state.point ||
              typeof pane.getBoundingClientRect !== 'function'
            ) {
              return;
            }
            const bounds = pane.getBoundingClientRect();
            if (!bounds || bounds.width <= 0 || bounds.height <= 0) {
              return;
            }
            const x = Math.min(1, Math.max(0, (entry.state.point.clientX - bounds.left) / bounds.width));
            const y = Math.min(1, Math.max(0, (entry.state.point.clientY - bounds.top) / bounds.height));
            pane.style.setProperty('--mx', `${x * 100}%`);
            pane.style.setProperty('--my', `${y * 100}%`);
            pane.style.setProperty('--dx', `${(0.5 - x) * 8}px`);
            pane.style.setProperty('--dy', `${(0.5 - y) * 8}px`);
          });
        });

        pane.addEventListener('pointerleave', () => {
          cancelPaneGlow(entry, { resetStyles: true });
        });
      }
    }

    function makeProgressChannel() {
      const channel = new Channel();
      channel.onmessage = (payload) => {
        statusState.progress = payload;
        renderStatus();
      };
      return channel;
    }

    function showErrorState(detailText) {
      const sameErrorAlreadyDisplayed =
        statusState.phase === 'error' &&
        lastErrorMessage.length > 0 &&
        lastErrorMessage === detailText;
      statusState.phase = 'error';
      statusState.detail = detailText;
      renderStatus();
      lastErrorMessage = detailText;
      if (sameErrorAlreadyDisplayed) {
        replayErrorAnnouncement(detailText);
      }
      revealStatusTarget(el.statusResult);
    }

    function applyCommandError(rawErr) {
      const err = normalizeGuiError(rawErr);
      statusState.reusedChunks = 0;
      if (statusState.shutdownPending && err.code === 'Cancelled') {
        statusState.phase = 'cancelled';
        statusState.detail = 'Shutdown in progress; operation cancelled.';
        renderStatus();
        revealStatusTarget(el.statusResult);
      } else if (err.code === 'Cancelled') {
        statusState.phase = 'cancelled';
        statusState.detail = err.message;
        renderStatus();
        revealStatusTarget(el.statusResult);
      } else if (err.code === 'MergeDurabilityUnconfirmed') {
        statusState.phase = 'warning';
        statusState.detail = err.message;
        renderStatus();
        revealStatusTarget(el.statusResult);
      } else {
        showErrorState(err.message);
      }
    }

    async function handlePicker(invokePicker, applyValue) {
      if (statusState.phase === 'running' || statusState.shutdownPending) {
        return;
      }
      const capturedGeneration = operationGeneration;
      try {
        const selected = await invokePicker();
        if (
          capturedGeneration !== operationGeneration ||
          statusState.phase === 'running' ||
          statusState.shutdownPending
        ) {
          return;
        }
        if (typeof selected === 'string') {
          applyValue(selected);
        }
      } catch (err) {
        if (
          capturedGeneration !== operationGeneration ||
          statusState.phase === 'running' ||
          statusState.shutdownPending
        ) {
          return;
        }
        statusState.progress = null;
        applyCommandError(err);
      }
    }

    el.tabs.forEach((tab, index) => {
      tab.addEventListener('click', () => setActiveTab(tab.dataset.tab));
      tab.addEventListener('keydown', (event) => {
        if (event.key !== 'ArrowUp' && event.key !== 'ArrowDown') {
          return;
        }
        if (statusState.phase === 'running' || statusState.shutdownPending) {
          return;
        }
        const delta = event.key === 'ArrowUp' ? -1 : 1;
        const next = el.tabs[(index + el.tabs.length + delta) % el.tabs.length];
        if (!next) {
          return;
        }
        if (typeof event.preventDefault === 'function') {
          event.preventDefault();
        }
        setActiveTab(next.dataset.tab);
        if (typeof next.focus === 'function') {
          next.focus();
        }
      });
    });

    function extractDisplayBasename(rawPath) {
      if (typeof rawPath !== 'string' || rawPath.length === 0) {
        return '';
      }
      const isWindowsPath = /^[A-Za-z]:|^\\\\/.test(rawPath);
      const isSep = (ch) => ch === '/' || (isWindowsPath && ch === '\\');

      let minEnd = 0;
      if (isWindowsPath) {
        minEnd = /^[A-Za-z]:[\\/]/.test(rawPath) ? 3 : 2;
      } else if (rawPath[0] === '/') {
        minEnd = 1;
      }

      let end = rawPath.length;
      while (end > minEnd && isSep(rawPath[end - 1])) {
        end -= 1;
      }
      const trimmed = rawPath.slice(0, end);
      let sep = -1;
      for (let i = trimmed.length - 1; i >= 0; i -= 1) {
        if (isSep(trimmed[i])) {
          sep = i;
          break;
        }
      }
      if (sep < 0 || sep === trimmed.length - 1) {
        return trimmed;
      }
      return trimmed.slice(sep + 1);
    }

    function syncSourceCard({
      input,
      titleEl,
      metaEl,
      pickLabelEl,
      clearBtn,
      emptyTitle,
      emptyMeta,
      emptyButton,
      selectedMeta,
      selectedButton,
    }) {
      const value = input ? input.value : '';
      const hasValue = typeof value === 'string' && value.length > 0;
      setTextIfChanged(titleEl, hasValue ? extractDisplayBasename(value) : emptyTitle);
      setTextIfChanged(metaEl, hasValue ? selectedMeta : emptyMeta);
      setTextIfChanged(pickLabelEl, hasValue ? selectedButton : emptyButton);
      setHiddenIfChanged(clearBtn, !hasValue);
    }

    const sourceCardConfigs = {
      split: {
        input: el.splitInput,
        titleEl: el.splitSourceTitle,
        metaEl: el.splitSourceMeta,
        pickLabelEl: el.splitPickInputLabel,
        clearBtn: el.splitClearInput,
        emptyTitle: 'Choose your file.',
        emptyMeta: 'Choose a file of any type to split into smaller parts.',
        emptyButton: 'Browse files',
        selectedMeta: 'Ready to split · exact path preserved below',
        selectedButton: 'Change file',
      },
      verify: {
        input: el.verifyBundle,
        titleEl: el.verifyBundleTitle,
        metaEl: el.verifyBundleMeta,
        pickLabelEl: el.verifyPickBundleLabel,
        clearBtn: el.verifyClearBundle,
        emptyTitle: 'Choose a bundle folder.',
        emptyMeta: 'Select the folder containing manifest.json and part chunk files.',
        emptyButton: 'Browse folder',
        selectedMeta: 'Ready to verify · exact path preserved below',
        selectedButton: 'Change folder',
      },
      merge: {
        input: el.mergeBundle,
        titleEl: el.mergeBundleTitle,
        metaEl: el.mergeBundleMeta,
        pickLabelEl: el.mergePickBundleLabel,
        clearBtn: el.mergeClearBundle,
        emptyTitle: 'Choose a bundle folder.',
        emptyMeta: 'Select a .chunks bundle folder to restore its original file.',
        emptyButton: 'Browse folder',
        selectedMeta: 'Ready to merge · exact path preserved below',
        selectedButton: 'Change folder',
      },
    };

    function syncAllSourceCards() {
      syncSourceCard(sourceCardConfigs.split);
      syncSourceCard(sourceCardConfigs.verify);
      syncSourceCard(sourceCardConfigs.merge);
    }

    el.splitInput.addEventListener('input', () => syncSourceCard(sourceCardConfigs.split));
    el.verifyBundle.addEventListener('input', () => syncSourceCard(sourceCardConfigs.verify));
    el.mergeBundle.addEventListener('input', () => syncSourceCard(sourceCardConfigs.merge));

    if (el.splitClearInput) {
      el.splitClearInput.addEventListener('click', () => {
        if (statusState.phase === 'running' || statusState.shutdownPending) {
          return;
        }
        el.splitInput.value = '';
        syncSourceCard(sourceCardConfigs.split);
        if (el.splitPickInput && typeof el.splitPickInput.focus === 'function') {
          el.splitPickInput.focus();
        }
      });
    }

    if (el.verifyClearBundle) {
      el.verifyClearBundle.addEventListener('click', () => {
        if (statusState.phase === 'running' || statusState.shutdownPending) {
          return;
        }
        el.verifyBundle.value = '';
        syncSourceCard(sourceCardConfigs.verify);
        if (el.verifyPickBundle && typeof el.verifyPickBundle.focus === 'function') {
          el.verifyPickBundle.focus();
        }
      });
    }

    if (el.mergeClearBundle) {
      el.mergeClearBundle.addEventListener('click', () => {
        if (statusState.phase === 'running' || statusState.shutdownPending) {
          return;
        }
        el.mergeBundle.value = '';
        syncSourceCard(sourceCardConfigs.merge);
        if (el.mergePickBundle && typeof el.mergePickBundle.focus === 'function') {
          el.mergePickBundle.focus();
        }
      });
    }

    el.splitPickInput.addEventListener('click', () =>
      handlePicker(
        () => open({ directory: false, multiple: false, title: 'Select File to Split' }),
        (selected) => {
          el.splitInput.value = selected;
          syncSourceCard(sourceCardConfigs.split);
        },
      ),
    );

    el.splitPickOutput.addEventListener('click', () =>
      handlePicker(
        () =>
          open({
            directory: true,
            multiple: false,
            title: 'Select Output Folder',
          }),
        (selected) => {
          el.splitOutput.value = selected;
        },
      ),
    );

    el.splitClearOutput.addEventListener('click', () => {
      if (statusState.phase === 'running' || statusState.shutdownPending) {
        return;
      }
      el.splitOutput.value = '';
    });

    el.verifyPickBundle.addEventListener('click', () =>
      handlePicker(
        () =>
          open({
            directory: true,
            multiple: false,
            title: 'Select Bundle Folder',
          }),
        (selected) => {
          el.verifyBundle.value = selected;
          syncSourceCard(sourceCardConfigs.verify);
        },
      ),
    );

    el.mergePickBundle.addEventListener('click', () =>
      handlePicker(
        () =>
          open({
            directory: true,
            multiple: false,
            title: 'Select Bundle Folder',
          }),
        (selected) => {
          el.mergeBundle.value = selected;
          syncSourceCard(sourceCardConfigs.merge);
        },
      ),
    );

    el.mergePickOutput.addEventListener('click', () =>
      handlePicker(
        () => save({ title: 'Select Output File' }),
        (selected) => {
          el.mergeOutput.value = selected;
        },
      ),
    );

    el.mergeClearOutput.addEventListener('click', () => {
      if (statusState.phase === 'running' || statusState.shutdownPending) {
        return;
      }
      el.mergeOutput.value = '';
    });

    el.cancelButton.addEventListener('click', async () => {
      try {
        await invoke('cancel_operation');
      } catch (_ignored) {
        // cancel_operation returns Ok even when idle; ignore transport errors if closing.
      }
    });

    el.splitSubmit.addEventListener('click', async () => {
      if (statusState.shutdownPending || statusState.phase === 'running') {
        return;
      }
      const inputPath = el.splitInput.value;
      if (!inputPath) {
        statusState.progress = null;
        statusState.reusedChunks = 0;
        showErrorState('Invalid input: please choose an input file to split.');
        return;
      }
      const parsedMib = parsePositiveSafeIntegerMib(el.splitChunkSize.value);
      if (!parsedMib.ok) {
        statusState.progress = null;
        statusState.reusedChunks = 0;
        showErrorState(parsedMib.error);
        return;
      }

      const rawOutputDir = el.splitOutput.value;
      const outputDir = rawOutputDir.length > 0 ? rawOutputDir : null;

      operationGeneration += 1;
      statusState.phase = 'running';
      statusState.operation = TAB_CONFIG.split.operation;
      statusState.progress = null;
      statusState.detail = '';
      statusState.reusedChunks = 0;
      renderStatus();
      revealStatusTarget(el.statusActions);

      try {
        const res = await invoke(TAB_CONFIG.split.command, {
          inputPath,
          outputDir,
          chunkSizeMib: parsedMib.value,
          onProgress: makeProgressChannel(),
        });
        statusState.phase = 'success';
        statusState.detail = successMessage(res, 'bundle_path', 'Created bundle', 'Bundle created');
        statusState.reusedChunks = res?.reused_chunks || 0;
        renderStatus();
        revealStatusTarget(el.statusResult);
      } catch (err) {
        applyCommandError(err);
      }
    });

    el.verifySubmit.addEventListener('click', async () => {
      if (statusState.shutdownPending || statusState.phase === 'running') {
        return;
      }
      const bundlePath = el.verifyBundle.value;
      if (!bundlePath) {
        statusState.progress = null;
        statusState.reusedChunks = 0;
        showErrorState('Invalid input: please choose a bundle folder to verify.');
        return;
      }

      operationGeneration += 1;
      statusState.phase = 'running';
      statusState.operation = TAB_CONFIG.verify.operation;
      statusState.progress = null;
      statusState.detail = '';
      statusState.reusedChunks = 0;
      renderStatus();
      revealStatusTarget(el.statusActions);

      try {
        const res = await invoke(TAB_CONFIG.verify.command, {
          bundlePath,
          onProgress: makeProgressChannel(),
        });
        statusState.phase = 'success';
        statusState.detail = successMessage(res, 'bundle_path', 'Verified bundle', 'Bundle verified');
        renderStatus();
        revealStatusTarget(el.statusResult);
      } catch (err) {
        applyCommandError(err);
      }
    });

    el.mergeSubmit.addEventListener('click', async () => {
      if (statusState.shutdownPending || statusState.phase === 'running') {
        return;
      }
      const bundlePath = el.mergeBundle.value;
      if (!bundlePath) {
        statusState.progress = null;
        statusState.reusedChunks = 0;
        showErrorState('Invalid input: please choose a bundle folder to merge.');
        return;
      }

      const rawOutputPath = el.mergeOutput.value;
      const outputPath = rawOutputPath.length > 0 ? rawOutputPath : null;

      operationGeneration += 1;
      statusState.phase = 'running';
      statusState.operation = TAB_CONFIG.merge.operation;
      statusState.progress = null;
      statusState.detail = '';
      statusState.reusedChunks = 0;
      renderStatus();
      revealStatusTarget(el.statusActions);

      const outcome = await executeMergeWithConsent({
        bundlePath,
        outputPath,
        createProgressChannel: makeProgressChannel,
        invoke,
        ask,
        isShuttingDown: () => statusState.shutdownPending,
        onLockChange: () => renderStatus(),
      });

      if (outcome.status === 'ok') {
        statusState.phase = 'success';
        statusState.detail = successMessage(
          outcome.result, 'destination_path', 'Merged file', 'File restored',
        );
        renderStatus();
        revealStatusTarget(el.statusResult);
      } else if (outcome.status === 'shutdown') {
        statusState.phase = 'cancelled';
        statusState.detail = 'Shutdown in progress; operation cancelled.';
        renderStatus();
        revealStatusTarget(el.statusResult);
      } else {
        applyCommandError(outcome.error);
      }
    });

    let mounted = true;
    let unlistenShutdown = null;
    listen('cancelling-on-close', () => {
      statusState.shutdownPending = true;
      renderStatus();
    }).then((unlisten) => {
      if (!mounted) {
        unlisten();
      } else {
        unlistenShutdown = unlisten;
      }
    });

    if (win && typeof win.addEventListener === 'function') {
      win.addEventListener('pagehide', () => {
        mounted = false;
        cancelPendingAnnouncement();
        if (typeof unlistenShutdown === 'function') {
          unlistenShutdown();
          unlistenShutdown = null;
        }
        removeMediaChangeListener(darkMql, onColorSchemeChange);
        removeMediaChangeListener(pointerHoverMql, onPointerPreferenceChange);
        if (panelAnimation && typeof panelAnimation.cancel === 'function') {
          panelAnimation.cancel();
          panelAnimation = null;
        }
        for (const entry of activePaneGlows) {
          cancelPaneGlow(entry, { resetStyles: false });
        }
      });
    }

    syncAllSourceCards();
    renderStatus();
  }

  return {
    TAB_CONFIG,
    parsePositiveSafeIntegerMib,
    normalizeAppearance,
    executeMergeWithConsent,
    deriveStatusView,
    mountUi,
  };
});
