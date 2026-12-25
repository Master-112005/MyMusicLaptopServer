/* MyMusicServer desktop interface logic.
 *
 * Polls the loopback-only control API and renders its snapshot into the
 * embedded HTML. Every state-changing button posts a small action and then
 * refreshes immediately, so the UI stays in step with the Rust backend.
 */
(() => {
  'use strict';

  const TOKEN = new URLSearchParams(location.search).get('token') || '';
  const TOKEN_HEADER = 'x-mymusicserver-token';
  const POLL_MS = 350;
  const HIDDEN_POLL_MS = 2000;
  const MAX_PAIRED_DEVICES = 2;
  const DEFAULT_PAIR_DESC =
    'Scan the QR code with the MyMusicServer phone app, or type this 6-digit code.';
  const DEFAULT_QR_UNAVAILABLE =
    'Turn on Tailscale and sign in, then press Refresh network.';
  const USAGE_POINTS = 96;
  const USAGE_COLORS = (() => {
    const styles = getComputedStyle(document.documentElement);
    const read = (name, fallback) => styles.getPropertyValue(name).trim() || fallback;
    return {
      cpu: read('--usage-cpu', '#4ade80'),
      memory: read('--usage-memory', '#60a5fa'),
      streams: read('--usage-streams', '#fbbf24'),
      server: read('--usage-server', '#a78bfa'),
    };
  })();

  const TONE_CLASSES = ['tone-muted', 'tone-amber', 'tone-red', 'tone-green', 'tone-blue', 'tone-violet'];
  const numberFormat = new Intl.NumberFormat();

  const $ = (id) => document.getElementById(id);
  const qsa = (selector, root = document) => Array.from(root.querySelectorAll(selector));

  let state = null;
  let connectionError = null;
  let settingsOpen = false;
  let folderPickerOpen = false;
  let portDirty = false;
  let portError = '';
  let qrKey = '';
  let polling = false;
  let loadedOnce = false;
  let lastView = '';
  let lastHomePhonesKey = '';
  let addPhoneOpen = false;
  let removeTarget = null;
  let updatePromptKey = '';
  let updatePromptMode = '';
  let updatePromptDismissed = '';
  const pending = new Set();
  const lockout = { active: false, until: 0, total: 0 };
  const usage = { samples: [], lastMetrics: null };

  // ---------------------------------------------------------------------
  // Small DOM helpers
  // ---------------------------------------------------------------------

  function setText(target, value) {
    const el = typeof target === 'string' ? $(target) : target;
    const text = value == null ? '' : String(value);
    if (el && el.textContent !== text) el.textContent = text;
  }

  function setAllText(selector, value) {
    qsa(selector).forEach((el) => setText(el, value));
  }

  function setHidden(target, hidden) {
    const el = typeof target === 'string' ? $(target) : target;
    if (el) el.hidden = Boolean(hidden);
  }

  function setTone(el, tone) {
    if (!el) return;
    const cls = `tone-${tone || 'muted'}`;
    if (!el.classList.contains(cls)) {
      el.classList.remove(...TONE_CLASSES);
      el.classList.add(cls);
    }
  }

  function iconMarkup(name, className = 'icon') {
    return `<svg class="${className}" aria-hidden="true"><use href="#i-${name}"></use></svg>`;
  }

  // ---------------------------------------------------------------------
  // Toasts & clipboard
  // ---------------------------------------------------------------------

  function toast(message, kind = 'info') {
    const host = $('toasts');
    if (!host) return;
    const el = document.createElement('div');
    el.className = `toast toast-${kind}`;
    const iconName = kind === 'success' ? 'check' : kind === 'error' ? 'warning' : 'info';
    el.innerHTML = iconMarkup(iconName);
    const text = document.createElement('span');
    text.textContent = message;
    el.appendChild(text);
    host.appendChild(el);
    while (host.children.length > 4) host.firstElementChild.remove();
    setTimeout(() => {
      el.classList.add('leaving');
      setTimeout(() => el.remove(), 220);
    }, 3400);
  }

  function fallbackCopy(text) {
    const area = document.createElement('textarea');
    area.value = text;
    area.setAttribute('readonly', '');
    area.style.position = 'fixed';
    area.style.opacity = '0';
    area.style.pointerEvents = 'none';
    document.body.appendChild(area);
    area.select();
    let ok = false;
    try {
      ok = document.execCommand('copy');
    } catch {
      ok = false;
    }
    area.remove();
    if (!ok) throw new Error('copy failed');
  }

  async function copyText(text, okMessage) {
    if (!text || text === '—') {
      toast('Nothing to copy yet.', 'info');
      return;
    }
    try {
      if (navigator.clipboard && window.isSecureContext) {
        await navigator.clipboard.writeText(text);
      } else {
        fallbackCopy(text);
      }
      toast(okMessage, 'success');
    } catch {
      try {
        fallbackCopy(text);
        toast(okMessage, 'success');
      } catch {
        toast('Could not copy to the clipboard.', 'error');
      }
    }
  }

  // ---------------------------------------------------------------------
  // Control API
  // ---------------------------------------------------------------------

  async function apiAction(action, payload = {}) {
    const response = await fetch('/api/action', {
      method: 'POST',
      cache: 'no-store',
      headers: {
        'Content-Type': 'application/json',
        [TOKEN_HEADER]: TOKEN,
      },
      body: JSON.stringify({ action, ...payload }),
    });
    let data = null;
    try {
      data = await response.json();
    } catch {
      data = null;
    }
    if (!response.ok || !data || !data.ok) {
      throw new Error((data && data.error) || `Request failed (${response.status}).`);
    }
    return data;
  }

  async function runAction(button, action, payload = {}) {
    if (pending.has(action)) return null;
    pending.add(action);
    if (button) {
      button.classList.add('is-busy');
      button.disabled = true;
    }
    try {
      return await apiAction(action, payload);
    } catch (error) {
      toast(error && error.message ? error.message : String(error), 'error');
      return null;
    } finally {
      pending.delete(action);
      if (button) button.classList.remove('is-busy');
      if (state) applyState(state);
      else if (button) button.disabled = false;
    }
  }

  // ---------------------------------------------------------------------
  // Polling
  // ---------------------------------------------------------------------

  async function poll() {
    if (polling) return;
    polling = true;
    try {
      const response = await fetch('/api/state', {
        cache: 'no-store',
        headers: { [TOKEN_HEADER]: TOKEN },
      });
      if (!response.ok) throw new Error(`State request failed (${response.status}).`);
      const next = await response.json();
      connectionError = null;
      applyState(next);
      recordUsage(next);
    } catch {
      connectionError =
        'Lost contact with the MyMusicServer background process. Keep this window open; retrying…';
      renderErrorBanner();
    } finally {
      polling = false;
    }
  }

  // ---------------------------------------------------------------------
  // Error banner
  // ---------------------------------------------------------------------

  function renderErrorBanner() {
    const backendError = state && state.error ? state.error : null;
    const message = connectionError || backendError;
    setHidden('errorBanner', !message);
    if (message) setText('errorMessage', message);
  }

  async function dismissError() {
    if (state && state.error) {
      const ok = await runAction($('errorDismissBtn'), 'clear_error');
      if (ok) await poll();
    } else {
      await poll();
    }
  }

  // ---------------------------------------------------------------------
  // Lockout countdown
  // ---------------------------------------------------------------------

  function syncLockout(ms) {
    const remaining = Number(ms);
    if (ms != null && Number.isFinite(remaining) && remaining > 0) {
      if (!lockout.active) {
        lockout.active = true;
        lockout.total = remaining;
      } else {
        lockout.total = Math.max(lockout.total, remaining);
      }
      lockout.until = Date.now() + remaining;
    } else {
      lockout.active = false;
      lockout.until = 0;
      lockout.total = 0;
    }
  }

  function tickLockout() {
    if (!state) return;
    const ms = lockout.active ? Math.max(0, lockout.until - Date.now()) : 0;
    const locked =
      Boolean(state.running) &&
      homeDevices(state).length < MAX_PAIRED_DEVICES &&
      lockout.active &&
      ms > 0;
    const seconds = locked ? Math.ceil(ms / 1000) : 0;
    const percent =
      locked && lockout.total > 0
        ? Math.max(0, Math.min(100, (ms / lockout.total) * 100))
        : 0;

    qsa('[data-pair="code"]').forEach((node) => node.classList.toggle('locked', locked));
    qsa('[data-pair="lockoutBox"]').forEach((node) => setHidden(node, !locked));
    setAllText('[data-pair="lockoutSeconds"]', `${seconds} s`);
    qsa('[data-pair="lockoutBar"]').forEach((bar) => {
      bar.style.width = `${percent}%`;
    });

    setAllText(
      '[data-pair="desc"]',
      locked
        ? `Too many wrong codes. Pairing is paused for ${seconds} second${seconds === 1 ? '' : 's'}; a fresh code is ready when the pause ends.`
        : DEFAULT_PAIR_DESC
    );

    if (lockout.active && ms <= 0) {
      lockout.active = false;
      lockout.until = 0;
      lockout.total = 0;
    }
  }

  // ---------------------------------------------------------------------
  // QR code
  // ---------------------------------------------------------------------

  function updateQr(s) {
    const hasAddress = Boolean(s.connection.advertisedIp);
    const devices = homeDevices(s);
    const ready =
      Boolean(s.running) &&
      hasAddress &&
      (devices.length === 0 ||
        (addPhoneOpen && devices.length < MAX_PAIRED_DEVICES));
    const key = ready
      ? s.pairing.uri || `${s.pairing.code}@${s.connection.advertisedIp}:${s.port}`
      : '';

    qsa('[data-pair="qrWrap"]').forEach((node) => setHidden(node, !hasAddress));
    qsa('[data-pair="qrUnavailable"]').forEach((node) => setHidden(node, hasAddress));
    if (!hasAddress) {
      setAllText(
        '[data-pair="qrUnavailableText"]',
        s.connection.networkHint || s.connection.addressHint || DEFAULT_QR_UNAVAILABLE
      );
    }

    if (key === qrKey) return;
    qrKey = key;
    qsa('img[data-qr]').forEach((img) => {
      if (!key) {
        img.hidden = true;
        img.removeAttribute('src');
        return;
      }
      img.hidden = false;
      img.src = `/api/pairing.svg?token=${encodeURIComponent(TOKEN)}&k=${encodeURIComponent(key)}`;
    });
  }

  // ---------------------------------------------------------------------
  // Port editor
  // ---------------------------------------------------------------------

  function readPortInput() {
    const raw = $('portInput').value.trim();
    if (!/^\d+$/.test(raw)) return null;
    const port = Number(raw);
    return Number.isInteger(port) && port >= 1 && port <= 65535 ? port : null;
  }

  function paintPort() {
    if (!state) return;
    const running = Boolean(state.running);
    const input = $('portInput');
    setText('portMini', state.port);
    if (!portDirty && document.activeElement !== input) {
      const value = String(state.port);
      if (input.value !== value) input.value = value;
    }
    input.disabled = running || pending.has('set_port');
    const raw = input.value.trim();
    const changed = raw !== String(state.port);
    setHidden('portRunningHint', !running);
    const errorEl = $('portError');
    errorEl.hidden = !portError;
    if (portError) setText(errorEl, portError);
    $('savePortBtn').disabled =
      running || pending.has('set_port') || !portDirty || !changed;
  }

  async function savePort() {
    if (!state || state.running) return;
    const port = readPortInput();
    if (port === null) {
      portError = 'Port must be between 1 and 65535.';
      paintPort();
      $('portInput').focus();
      return;
    }
    portError = '';
    if (port === state.port) {
      portDirty = false;
      paintPort();
      toast(`Port is already ${port}.`, 'info');
      return;
    }
    const ok = await runAction($('savePortBtn'), 'set_port', { port });
    if (ok) {
      portDirty = false;
      portError = '';
      await poll();
      toast(`Port updated to ${port}.`, 'success');
    }
  }

  // ---------------------------------------------------------------------
  // Application update
  // ---------------------------------------------------------------------

  function versionLabel(value) {
    if (!value) return '';
    const text = String(value);
    return text.startsWith('v') || text.startsWith('V') ? `v${text.slice(1)}` : `v${text}`;
  }

  function paintUpdate(s) {
    const u =
      (s && s.update) ||
      {
        state: 'idle',
        currentVersion: s ? s.version : '',
        version: null,
        percent: 0,
        message: null,
      };
    const updateState = u.state || 'idle';
    const current = versionLabel(u.currentVersion || (s && s.version) || '');
    const latest = u.version ? versionLabel(u.version) : '';
    setText('updateCurrentVersion', current || '—');
    setText('updateLatestVersion', latest || '—');

    let badgeText = 'Not checked';
    let message = 'Check for the newest MyMusicServer release.';
    let progressKind = 'hidden';
    let percent = 0;
    let showCheck = true;
    let checkLabel = 'Check for updates';
    let checkDisabled = false;
    let showDownload = false;
    let downloadLabel = 'Download update';
    let downloadDisabled = false;
    let showInstall = false;
    let installLabel = 'Restart & install';
    let installDisabled = false;

    switch (updateState) {
      case 'checking':
        badgeText = 'Checking…';
        message = 'Checking for updates…';
        progressKind = 'indeterminate';
        checkLabel = 'Checking…';
        checkDisabled = true;
        break;
      case 'available':
        badgeText = 'Update available';
        message = u.message || `${latest || 'A new version'} is available.`;
        showCheck = false;
        showDownload = true;
        break;
      case 'downloading':
        badgeText = 'Downloading…';
        percent = Number.isFinite(Number(u.percent))
          ? Math.max(0, Math.min(100, Number(u.percent)))
          : 0;
        progressKind = 'percent';
        message = `${latest || 'Update'} — ${Math.round(percent)}% downloaded.`;
        showCheck = false;
        showDownload = true;
        downloadLabel = `Downloading ${Math.round(percent)}%`;
        downloadDisabled = true;
        break;
      case 'ready':
        badgeText = 'Ready to install';
        message =
          u.message || `${latest || 'Update'} is ready. Restart MyMusicServer to finish installing.`;
        progressKind = 'percent';
        percent = 100;
        showCheck = false;
        showInstall = true;
        break;
      case 'installing':
        badgeText = 'Installing…';
        message = 'Restarting MyMusicServer to install the update…';
        progressKind = 'percent';
        percent = 100;
        showCheck = false;
        showInstall = true;
        installLabel = 'Restarting…';
        installDisabled = true;
        break;
      case 'current':
        badgeText = 'Up to date';
        message = u.message || `You're up to date (${current || latest}).`;
        showCheck = true;
        break;
      case 'error':
        badgeText = 'Update check failed';
        message = u.message || "Couldn't check for updates. Check your connection and try again.";
        showCheck = true;
        checkLabel = 'Try again';
        break;
      case 'dev':
        badgeText = 'Release builds only';
        message = u.message || 'Updates are only available in the release build.';
        showCheck = true;
        break;
      default:
        break;
    }

    setText('updateStateBadge', badgeText);
    setText('updateStatus', message);
    setText('checkUpdateLabel', checkLabel);
    setText('downloadUpdateLabel', downloadLabel);
    setText('installUpdateLabel', installLabel);

    const checkBtn = $('checkUpdateBtn');
    const downloadBtn = $('downloadUpdateBtn');
    const installBtn = $('installUpdateBtn');
    checkBtn.hidden = !showCheck;
    downloadBtn.hidden = !showDownload;
    installBtn.hidden = !showInstall;
    checkBtn.disabled = checkDisabled || pending.has('check_update');
    downloadBtn.disabled = downloadDisabled || pending.has('download_update');
    installBtn.disabled = installDisabled || pending.has('install_update');

    const progress = $('updateProgress');
    const fill = $('updateProgressFill');
    progress.hidden = progressKind === 'hidden';
    progress.classList.toggle('indeterminate', progressKind === 'indeterminate');
    if (progressKind === 'percent') {
      fill.style.width = `${Math.round(percent)}%`;
      progress.setAttribute('aria-valuenow', String(Math.round(percent)));
    } else {
      fill.style.width = progressKind === 'indeterminate' ? '' : '0%';
      progress.removeAttribute('aria-valuenow');
    }
  }

  function hideUpdatePrompt(markDismissed) {
    if (markDismissed && updatePromptKey) updatePromptDismissed = updatePromptKey;
    $('updatePrompt').hidden = true;
    updatePromptKey = '';
    updatePromptMode = '';
  }

  function showUpdatePrompt(mode, version, currentVersion, key) {
    const ready = mode === 'install';
    updatePromptKey = key;
    updatePromptMode = mode;
    setText('updatePromptKicker', ready ? 'Update ready' : 'Update available');
    setText('updatePromptTitle', ready ? 'Restart to finish updating' : 'A new MyMusicServer is ready');
    setText('updatePromptVersion', versionLabel(version));
    setText(
      'updatePromptDetail',
      ready
        ? 'The download is finished. Restart MyMusicServer now to install the update — it only takes a few seconds.'
        : 'Download it now and keep using MyMusicServer while it downloads. You can also get it later from Settings.'
    );
    setText('updatePromptCurrent', currentVersion ? `Installed ${versionLabel(currentVersion)}` : '');
    setText('updateNowBtn', ready ? 'Restart & install' : 'Download now');
    $('updatePrompt').hidden = false;
    $('updateNowBtn').focus();
  }

  function maybePromptUpdate(s) {
    const u = s && s.update;
    if (!u) return;
    const updateState = u.state || 'idle';
    if (updateState !== 'available' && updateState !== 'ready') return;
    const mode = updateState === 'ready' ? 'install' : 'download';
    const key = `${mode}:${u.version || ''}`;
    if (updatePromptDismissed === key) return;
    if (!$('updatePrompt').hidden) return;
    showUpdatePrompt(mode, u.version || '', u.currentVersion || (s && s.version) || '', key);
  }

  async function acceptUpdatePrompt(button) {
    const mode = updatePromptMode;
    hideUpdatePrompt(true);
    if (mode === 'install') {
      const ok = await runAction(button, 'install_update');
      if (ok) window.ipc?.postMessage('update_install');
      return;
    }
    const ok = await runAction(button, 'download_update');
    if (ok) await poll();
  }

  async function checkForUpdates(button) {
    const ok = await runAction(button, 'check_update');
    if (!ok) {
      await poll();
      return;
    }
    await poll();
    const u = state && state.update;
    if (!u) return;
    if (u.state === 'current') {
      toast(`You're up to date (${versionLabel(u.version || u.currentVersion)}).`, 'success');
    } else if (u.state === 'available') {
      toast(`MyMusicServer ${versionLabel(u.version)} is available.`, 'info');
    }
  }

  async function downloadUpdate(button) {
    const ok = await runAction(button, 'download_update');
    if (ok) await poll();
  }

  async function installUpdate(button) {
    const ok = await runAction(button, 'install_update');
    if (ok) window.ipc?.postMessage('update_install');
  }

  // ---------------------------------------------------------------------
  // Actions
  // ---------------------------------------------------------------------

  async function toggleServer(button) {
    if (!state || state.scanning) return;
    const wasRunning = Boolean(state.running);
    if (!wasRunning) {
      if (!state.folder) {
        toast('Choose a music folder first.', 'info');
        return;
      }
      if (!state.modes.anywhere.available) {
        toast('Turn on Tailscale and sign in, then press Refresh network.', 'info');
        return;
      }
    }
    const ok = await runAction(button, wasRunning ? 'stop' : 'start');
    if (!ok) return;
    await poll();
    if (wasRunning) toast('Server stopped.', 'info');
  }

  async function chooseFolder() {
    if (folderPickerOpen) return;
    if (state && state.running) {
      toast('Stop the server before choosing a different folder.', 'info');
      return;
    }
    folderPickerOpen = true;
    pending.add('choose_folder');
    if (state) applyState(state);
    try {
      const result = await apiAction('choose_folder');
      await poll();
      if (result && result.changed) toast('Music folder updated.', 'success');
    } catch (error) {
      toast(error && error.message ? error.message : String(error), 'error');
    } finally {
      folderPickerOpen = false;
      pending.delete('choose_folder');
      if (state) applyState(state);
    }
  }

  async function rescan(button) {
    if (!state || !state.running || state.scanning) return;
    const ok = await runAction(button, 'rescan');
    if (ok) await poll();
  }

  async function refreshNetwork(button) {
    if (!state) return;
    if (state.running) {
      toast('Stop the server before refreshing the network.', 'info');
      return;
    }
    const ok = await runAction(button, 'refresh_network');
    if (ok) {
      await poll();
      toast('Network refreshed.', 'success');
    }
  }

  async function selectAnywhere(button) {
    if (!state || !state.modes.anywhere.available || state.modes.selected === 'anywhere') return;
    const ok = await runAction(button, 'set_mode', { mode: 'anywhere' });
    if (ok) await poll();
  }

  async function toggleTailscale(button) {
    if (!state) return;
    const enabled = !state.tailscale.enabled;
    const ok = await runAction(button, 'tailscale_toggle', { enabled });
    if (ok) {
      await poll();
      toast(enabled ? 'Built-in Tailscale turned on.' : 'Built-in Tailscale turned off.', 'info');
    }
  }

  async function tailscaleSignIn(button) {
    if (!state) return;
    const ok = await runAction(button, 'tailscale_sign_in');
    if (ok) {
      await poll();
      toast('Tailscale sign-in requested. Finish signing in through your browser.', 'info');
    }
  }

  async function tailscaleSignOut(button) {
    if (!state) return;
    const ok = await runAction(button, 'tailscale_sign_out');
    if (ok) {
      await poll();
      toast('Signed out of built-in Tailscale.', 'info');
    }
  }

  async function openTailscaleUrl(button) {
    if (!state || !state.tailscale.authUrl) {
      toast('No Tailscale sign-in link is available yet.', 'info');
      return;
    }
    const ok = await runAction(button, 'open_tailscale_url');
    if (ok) toast('Opened the sign-in link in your browser.', 'success');
  }

  const TRASH_ICON =
    '<svg viewBox="0 0 24 24"><path d="M4.5 7h15M9.5 7V4.8h5V7m-7.5 0 .8 11.8a2 2 0 0 0 2 1.9h4.4a2 2 0 0 0 2-1.9L17 7M10 11v5.5M14 11v5.5"/></svg>';

  function homeDevices(s) {
    const pairing = (s && s.pairing) || {};
    const devices = [];
    if (Array.isArray(pairing.pairedDevices)) {
      for (const item of pairing.pairedDevices) {
        if (!item) continue;
        const id = Number(item.id) || 0;
        const name = String(item.deviceName || '').trim();
        if (name) devices.push({ id, deviceName: name });
      }
    }
    if (devices.length > 0) return devices;
    // Older backends only sent the first paired phone's name.
    return pairing.pairedDevice
      ? [{ id: 0, deviceName: String(pairing.pairedDevice) }]
      : [];
  }

  function renderHomePhones(s, devices, scanning) {
    const container = $('homePhones');
    if (!container) return;
    const key = devices.map((device) => `${device.id}:${device.deviceName}`).join('\u0000');
    if (key !== lastHomePhonesKey) {
      lastHomePhonesKey = key;
      container.replaceChildren();
      devices.forEach((device, index) => {
        const card = document.createElement('div');
        card.className = 'card phone-card home-phone';

        const avatar = document.createElement('span');
        avatar.className = 'avatar';
        avatar.textContent = (device.deviceName.trim().charAt(0) || 'P').toUpperCase();

        const copy = document.createElement('div');
        copy.className = 'phone-copy';

        const label = document.createElement('span');
        label.className = 'label';
        label.textContent =
          devices.length > 1
            ? `CONNECTED PHONE ${index + 1} OF ${devices.length}`
            : 'CONNECTED PHONE';

        const name = document.createElement('strong');
        name.textContent = device.deviceName;

        const status = document.createElement('small');
        status.className = 'inline-status';
        const dot = document.createElement('span');
        dot.className = 'status-dot tone-green home-device-dot';
        const sub = document.createElement('span');
        sub.className = 'home-device-sub';
        status.append(dot, sub);
        copy.append(label, name, status);

        const remove = document.createElement('button');
        remove.type = 'button';
        remove.className = 'icon-button danger';
        remove.title = 'Remove phone';
        remove.setAttribute('aria-label', `Remove ${device.deviceName}`);
        remove.dataset.removeDevice = String(device.id);
        remove.innerHTML = TRASH_ICON;

        card.append(avatar, copy, remove);
        container.append(card);
      });
    }
    const statusText = scanning
      ? 'Connected · scanning library'
      : s.status === 'streaming'
        ? 'Streaming now'
        : 'Connected';
    qsa('.home-device-sub', container).forEach((node) => setText(node, statusText));
  }

  function openRemoveModal(device) {
    if (!state || !device) return;
    removeTarget = device;
    setText('confirmRemoveName', device.deviceName);
    setHidden('confirmRemove', false);
    $('confirmRemoveBtn').focus();
  }

  function closeRemoveModal() {
    removeTarget = null;
    setHidden('confirmRemove', true);
    const button = $('confirmRemoveBtn');
    button.disabled = false;
    button.classList.remove('is-busy');
  }

  async function confirmRemovePhone() {
    const target = removeTarget;
    if (!target) return;
    const button = $('confirmRemoveBtn');
    const ok =
      target.id > 0
        ? await runAction(button, 'remove_device', { id: target.id })
        : await runAction(button, 'remove_phone');
    closeRemoveModal();
    if (ok) {
      await poll();
      toast('Phone removed. A new pairing code is ready.', 'success');
    }
  }

  // ---------------------------------------------------------------------
  // Live server usage graph
  // ---------------------------------------------------------------------

  function finiteNumber(value) {
    const number = Number(value);
    return Number.isFinite(number) ? number : 0;
  }

  function clampNumber(value, min, max) {
    return Math.min(max, Math.max(min, value));
  }

  function niceCeiling(value) {
    if (!(value > 0)) return 1;
    const exponent = Math.floor(Math.log10(value));
    const base = 10 ** exponent;
    const fraction = value / base;
    const nice =
      fraction <= 1 ? 1 : fraction <= 2 ? 2 : fraction <= 2.5 ? 2.5 : fraction <= 5 ? 5 : 10;
    return nice * base;
  }

  function formatPercent(value) {
    return `${clampNumber(finiteNumber(value), 0, 100).toFixed(1)}%`;
  }

  function formatMegabytes(bytes) {
    const mb = Math.max(0, finiteNumber(bytes)) / 1048576;
    return `${mb < 100 ? mb.toFixed(1) : Math.round(mb)} MB`;
  }

  function recordUsage(s) {
    const metrics = s && s.metrics;
    if (!metrics) return;
    const sample = {
      cpu: clampNumber(finiteNumber(metrics.cpuPercent), 0, 100),
      memoryBytes: Math.max(0, finiteNumber(metrics.memoryBytes)),
      memoryPercent: clampNumber(finiteNumber(metrics.memoryPercent), 0, 100),
      streams: Math.max(0, finiteNumber(metrics.activeStreams)),
      running: metrics.running ? 100 : 0,
    };
    usage.samples.push(sample);
    while (usage.samples.length > USAGE_POINTS) usage.samples.shift();
    usage.lastMetrics = metrics;
    paintUsage(true);
  }

  function paintUsage(updateLegend) {
    const samples = usage.samples;
    const last = samples[samples.length - 1];
    if (updateLegend && last) {
      setText('usageCpuValue', formatPercent(last.cpu));
      setText('usageMemoryValue', formatMegabytes(last.memoryBytes));
      setText('usageStreamsValue', String(Math.round(last.streams)));
      setText('usageServerValue', last.running ? 'Running' : 'Stopped');
      const memoryValue = $('usageMemoryValue');
      if (memoryValue) memoryValue.title = `${formatPercent(last.memoryPercent)} of total RAM`;
    }

    const canvas = $('usageCanvas');
    if (!canvas) return;
    const rect = canvas.getBoundingClientRect();
    const width = Math.floor(rect.width);
    const height = Math.floor(rect.height);
    if (width <= 0 || height <= 0) return;
    const ratio = window.devicePixelRatio || 1;
    const pixelWidth = Math.max(1, Math.round(width * ratio));
    const pixelHeight = Math.max(1, Math.round(height * ratio));
    if (canvas.width !== pixelWidth) canvas.width = pixelWidth;
    if (canvas.height !== pixelHeight) canvas.height = pixelHeight;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;
    ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
    ctx.clearRect(0, 0, width, height);

    const padX = 8;
    const padY = 9;
    const plotWidth = width - padX * 2;
    const plotHeight = height - padY * 2;
    if (plotWidth <= 0 || plotHeight <= 0) return;

    // Dashed guide lines at the top, middle and bottom of the plot.
    ctx.save();
    ctx.strokeStyle = 'rgba(255, 255, 255, 0.07)';
    ctx.lineWidth = 1;
    ctx.setLineDash([3, 4]);
    for (let line = 0; line <= 2; line += 1) {
      const y = padY + (plotHeight * line) / 2;
      ctx.beginPath();
      ctx.moveTo(padX, y);
      ctx.lineTo(padX + plotWidth, y);
      ctx.stroke();
    }
    ctx.restore();

    if (samples.length === 0) return;

    // Every line auto-scales to its own recent peak so small readings stay readable.
    const peak = (pick) =>
      samples.reduce((highest, sample) => Math.max(highest, pick(sample)), 0);
    const cpuMax = Math.min(100, Math.max(5, niceCeiling(peak((sample) => sample.cpu) * 1.25)));
    const memoryMax = niceCeiling(
      Math.max((peak((sample) => sample.memoryBytes) / 1048576) * 1.25, 4)
    );
    const streamsMax = Math.max(4, niceCeiling(peak((sample) => sample.streams) * 1.25));
    const series = [
      { color: USAGE_COLORS.server, max: 100, value: (sample) => sample.running, step: true },
      { color: USAGE_COLORS.streams, max: streamsMax, value: (sample) => sample.streams },
      {
        color: USAGE_COLORS.memory,
        max: memoryMax,
        value: (sample) => sample.memoryBytes / 1048576,
      },
      { color: USAGE_COLORS.cpu, max: cpuMax, value: (sample) => sample.cpu },
    ];

    const count = samples.length;
    const stepX = plotWidth / (USAGE_POINTS - 1);
    const startX = padX + plotWidth - (count - 1) * stepX;
    series.forEach(({ color, max, value, step }) => {
      if (!(max > 0)) return;
      const pointX = (index) => startX + index * stepX;
      const pointY = (sample) =>
        padY + plotHeight - clampNumber(value(sample) / max, 0, 1) * plotHeight;

      ctx.save();
      ctx.strokeStyle = color;
      ctx.fillStyle = color;
      ctx.lineWidth = 1.8;
      ctx.lineCap = 'round';
      ctx.lineJoin = 'round';
      ctx.shadowColor = color;
      ctx.shadowBlur = 7;

      if (count === 1) {
        ctx.beginPath();
        ctx.arc(pointX(0), pointY(samples[0]), 2.2, 0, Math.PI * 2);
        ctx.fill();
      } else {
        ctx.beginPath();
        ctx.moveTo(pointX(0), pointY(samples[0]));
        for (let index = 1; index < count; index += 1) {
          const x = pointX(index);
          if (step) {
            ctx.lineTo(x, pointY(samples[index - 1]));
            ctx.lineTo(x, pointY(samples[index]));
          } else {
            ctx.lineTo(x, pointY(samples[index]));
          }
        }
        ctx.stroke();
        ctx.shadowBlur = 0;
        ctx.beginPath();
        ctx.arc(pointX(count - 1), pointY(samples[count - 1]), 2.2, 0, Math.PI * 2);
        ctx.fill();
      }
      ctx.restore();
    });
  }

  // ---------------------------------------------------------------------
  // Rendering
  // ---------------------------------------------------------------------

  function applyState(s) {
    state = s;
    const running = Boolean(s.running);
    const scanning = Boolean(s.scanning);
    const devices = homeDevices(s);
    const deviceLabel = devices.map((item) => item.deviceName).join(', ') || null;
    const folder = s.folder || null;
    const hasAddress = Boolean(s.connection.serverUrl);
    const view = !running ? 'setup' : devices.length > 0 ? 'home' : 'pair';
    const shownView = settingsOpen ? 'settings' : view;
    if (!running || devices.length !== 1) addPhoneOpen = false;

    document.body.dataset.status = s.status || 'stopped';
    document.body.dataset.view = shownView;
    document.body.dataset.settings = settingsOpen ? 'open' : 'closed';

    // View switching ---------------------------------------------------
    setHidden('pairView', shownView !== 'pair');
    setHidden('homeView', shownView !== 'home');
    setHidden('setupView', shownView !== 'setup');
    setHidden('settingsView', shownView !== 'settings');

    const settingsBtn = $('settingsBtn');
    settingsBtn.setAttribute('aria-pressed', settingsOpen ? 'true' : 'false');
    settingsBtn.classList.toggle('is-active', settingsOpen);
    settingsBtn.title = settingsOpen ? 'Close settings' : 'Settings';

    if (shownView !== lastView) {
      lastView = shownView;
      const content = $('content');
      if (content) content.scrollTop = 0;
    }

    // Pairing cards (Pair view + Add phone panel on Home) --------------
    qsa('[data-pair="eyebrow"]').forEach((node) => {
      setText(
        node,
        scanning ? 'SCANNING YOUR MUSIC' : node.dataset.pairIdle || 'PAIR YOUR PHONE'
      );
    });
    setAllText(
      '[data-pair="modeBadge"]',
      s.modes.selected === 'anywhere' ? 'Tailscale' : s.modes.selectedShort
    );
    qsa('[data-pair="scan"]').forEach((node) => setHidden(node, !scanning));
    setAllText('[data-pair="code"]', s.pairing.prettyCode || '000 000');
    qsa('[data-pair="copy"]').forEach((button) => {
      button.disabled = !s.pairing.code;
    });

    // Pair view (running, waiting for phone) ---------------------------
    setText('pairPhoneName', deviceLabel || 'Phone not connected');
    setText(
      'pairPhoneSub',
      devices.length > 0
        ? 'Connected'
        : scanning
          ? 'Waiting for the scan to finish…'
          : 'Waiting for your phone to pair…'
    );
    const pairPhoneDot = $('pairPhoneDot');
    setTone(pairPhoneDot, devices.length > 0 ? 'green' : scanning ? 'blue' : 'amber');
    pairPhoneDot.classList.toggle('pulse', devices.length === 0 && !scanning);

    // Home view (paired) ----------------------------------------------
    const homeAddBtn = $('homeAddPhoneBtn');
    const showAddPhone = addPhoneOpen && devices.length < MAX_PAIRED_DEVICES;
    homeAddBtn.hidden = devices.length >= MAX_PAIRED_DEVICES;
    homeAddBtn.disabled = devices.length >= MAX_PAIRED_DEVICES;
    homeAddBtn.classList.toggle('is-active', showAddPhone);
    homeAddBtn.setAttribute('aria-expanded', showAddPhone ? 'true' : 'false');
    const addPhoneTitle = showAddPhone ? 'Close pairing' : 'Add another phone';
    homeAddBtn.title = addPhoneTitle;
    homeAddBtn.setAttribute('aria-label', addPhoneTitle);
    setHidden('homePairPanel', !showAddPhone);
    setText('homePhoneSlots', `${devices.length} of ${MAX_PAIRED_DEVICES} connected`);
    renderHomePhones(s, devices, scanning);
    setText('homeSongCount', numberFormat.format(s.library.songs));
    const skipped = Number(s.library.skipped) || 0;
    setText('homeSongLabel', s.library.songs === 1 ? 'song found in your folder' : 'songs found in your folder');
    const homeRescanBtn = $('homeRescanBtn');
    homeRescanBtn.disabled = scanning || !folder || !running || pending.has('rescan');
    setText('homeRescanLabel', scanning ? 'Scanning…' : 'Rescan');
    $('homeStopBtn').disabled = scanning || pending.has('stop') || pending.has('start');

    // Setup · music folder ---------------------------------------------
    setText(
      'folderCount',
      folder ? `${numberFormat.format(s.library.songs)} ${s.library.songs === 1 ? 'song' : 'songs'}` : ''
    );
    setText('folderPath', folder || 'No folder chosen yet');
    $('folderPath').classList.toggle('is-empty', !folder);
    $('folderPath').title = folder || '';
    $('chooseFolderBtn').disabled = running || folderPickerOpen || pending.has('choose_folder');
    setText(
      'chooseFolderLabel',
      folderPickerOpen ? 'Choosing…' : folder ? 'Change music folder' : 'Choose a music folder'
    );

    // Setup · Tailscale -------------------------------------------------
    const ts = s.tailscale;
    const tsSwitch = $('tsSwitch');
    tsSwitch.setAttribute('aria-checked', ts.enabled ? 'true' : 'false');
    tsSwitch.disabled = pending.has('tailscale_toggle');
    tsSwitch.title = ts.enabled ? 'Turn built-in Tailscale off' : 'Turn built-in Tailscale on';

    setText('tsStatusText', ts.statusText);
    setTone($('tsStatusDot'), ts.statusTone);
    setText('tsAuthText', ts.authText);
    setTone($('tsAuthDot'), ts.authTone);

    setHidden('tsAuthBox', !ts.showAuthUrl);
    if (ts.showAuthUrl) setText('tsAuthUrl', ts.authUrl);

    const errorsBox = $('tsErrors');
    if (ts.errors && ts.errors.length > 0) {
      errorsBox.hidden = false;
      const signature = ts.errors.join('\n');
      if (errorsBox.dataset.signature !== signature) {
        errorsBox.dataset.signature = signature;
        errorsBox.replaceChildren(
          ...ts.errors.map((message) => {
            const row = document.createElement('div');
            row.textContent = message;
            return row;
          })
        );
      }
    } else {
      errorsBox.hidden = true;
      errorsBox.dataset.signature = '';
      errorsBox.replaceChildren();
    }

    $('tsSignInBtn').disabled = !ts.canSignIn || pending.has('tailscale_sign_in');
    $('tsSignOutBtn').disabled = !ts.canSignOut || pending.has('tailscale_sign_out');
    $('tsOpenUrlBtn').disabled = !ts.authUrl;
    $('tsCopyUrlBtn').disabled = !ts.authUrl;

    // Setup · Connections (Anywhere only) ------------------------------
    setText('modeAnywhereLabel', s.modes.anywhere.label || 'Anywhere (Tailscale)');
    const modeAnywhere = $('modeAnywhere');
    const selectedAnywhere = s.modes.selected === 'anywhere';
    modeAnywhere.classList.toggle('selected', selectedAnywhere);
    modeAnywhere.setAttribute('aria-pressed', selectedAnywhere ? 'true' : 'false');
    modeAnywhere.disabled = !s.modes.anywhere.available || pending.has('set_mode');

    const connectionHint = s.modes.anywhere.available
      ? s.connection.addressHint || ''
      : 'Turn on Tailscale and sign in, then press Refresh network.';
    setHidden('connectionHint', !connectionHint);
    if (connectionHint) setText('connectionHint', connectionHint);

    const addressRow = $('addressRow');
    addressRow.classList.toggle('has-url', hasAddress);
    addressRow.classList.toggle('is-empty', !hasAddress);
    setText('serverUrl', hasAddress ? s.connection.serverUrl : 'Not available yet');
    $('copyUrlBtn').disabled = !hasAddress;

    const listenLine = $('listenLine');
    listenLine.classList.toggle('is-live', running);
    listenLine.classList.toggle('tone-amber', s.connection.listenTone === 'amber');
    const listenText = (s.connection.listenLine || '').replace(
      /\s+Both the private Wi-Fi and Tailscale addresses are served when available\.?$/,
      ''
    );
    setText('listenText', listenText);
    setHidden(listenLine, !running);

    // Setup · Start / Refresh ------------------------------------------
    const startBtn = $('startBtn');
    const busyLifecycle = pending.has('start') || pending.has('stop');
    startBtn.disabled = scanning || busyLifecycle;
    const startUse = startBtn.querySelector('use');
    if (startUse) startUse.setAttribute('href', running ? '#i-stop' : '#i-play');
    setText(
      'startLabel',
      running
        ? pending.has('stop')
          ? 'Stopping…'
          : 'Stop server'
        : pending.has('start')
          ? 'Starting…'
          : 'Start server'
    );
    $('refreshBtn').disabled = running || pending.has('refresh_network');

    // Stopped summary --------------------------------------------------
    setText('stoppedFolder', folder || 'No folder chosen yet');
    $('stoppedFolder').classList.toggle('is-empty', !folder);
    $('stoppedFolder').title = folder || '';
    setText('stoppedBadge', scanning ? 'Scanning…' : folder ? 'Ready' : 'Setup needed');
    setText(
      'stoppedHint',
      scanning
        ? 'Scanning your music folder…'
        : folder
          ? `${numberFormat.format(s.library.songs)} ${
              s.library.songs === 1 ? 'song' : 'songs'
            } found in your folder. Open Settings for folder, port and Tailscale details.`
          : 'Open Settings to choose your music folder, port and Tailscale.'
    );

    // Settings · Details -----------------------------------------------
    setText('detailPhase', s.statusLabel || s.status || 'Stopped');
    setText('detailFolder', folder || 'Not chosen');
    setText(
      'detailLibrary',
      `${numberFormat.format(s.library.songs)} ${s.library.songs === 1 ? 'song' : 'songs'}${
        skipped > 0 ? ` · ${numberFormat.format(skipped)} skipped` : ''
      }`
    );
    setText('detailVersion', s.version || '—');
    setText('detailPort', s.port);
    setText('detailLan', s.network.lanIp || 'Not detected');
    setText('detailTailscale', s.network.tailscaleIp || 'Not detected');
    setText('detailPairedPhones', deviceLabel || 'None');
    setText('detailAppData', s.storage.appDataDir || '—');
    setText('detailLocalData', s.storage.localDataDir || '—');
    setText('detailHelper', s.storage.helperDir || '—');

    // Settings · Application update ------------------------------------
    paintUpdate(s);
    maybePromptUpdate(s);

    // Error banner, lockout, QR and port -------------------------------
    renderErrorBanner();
    syncLockout(s.pairing.lockoutRemainingMs);
    tickLockout();
    updateQr(s);
    paintPort();
    paintUsage(false);

    if (!loadedOnce) {
      loadedOnce = true;
      document.body.classList.add('is-ready');
    }
  }

  // ---------------------------------------------------------------------
  // Event wiring
  // ---------------------------------------------------------------------

  function setSettingsOpen(open) {
    settingsOpen = Boolean(open);
    if (state) applyState(state);
  }

  function wire() {
    // Settings
    $('settingsBtn').addEventListener('click', () => setSettingsOpen(!settingsOpen));
    $('settingsDoneBtn').addEventListener('click', () => setSettingsOpen(false));
    $('openSettingsBtn').addEventListener('click', () => setSettingsOpen(true));

    // Server lifecycle
    $('startBtn').addEventListener('click', (e) => toggleServer(e.currentTarget));
    $('homeStopBtn').addEventListener('click', (e) => toggleServer(e.currentTarget));

    // Network
    $('refreshBtn').addEventListener('click', (e) => refreshNetwork(e.currentTarget));
    $('modeAnywhere').addEventListener('click', (e) => selectAnywhere(e.currentTarget));

    // Folder & library
    $('chooseFolderBtn').addEventListener('click', () => chooseFolder());
    $('homeRescanBtn').addEventListener('click', (e) => rescan(e.currentTarget));

    // Copy buttons
    $('copyUrlBtn').addEventListener('click', () => {
      if (state) copyText(state.connection.serverUrl, 'Server address copied.');
    });
    qsa('[data-pair="copy"]').forEach((button) => {
      button.addEventListener('click', () => {
        if (state) copyText(state.pairing.code, 'Pairing code copied.');
      });
    });

    // Add another phone from Home
    $('homeAddPhoneBtn').addEventListener('click', () => {
      if (!state) return;
      if (homeDevices(state).length >= MAX_PAIRED_DEVICES) {
        toast('Both phone slots are full. Remove a phone first.', 'info');
        return;
      }
      addPhoneOpen = !addPhoneOpen;
      applyState(state);
    });

    // Remove phone modal (one card per paired phone)
    $('homePhones').addEventListener('click', (event) => {
      const target = event.target instanceof Element ? event.target.closest('[data-remove-device]') : null;
      if (!target || !state) return;
      const id = Number(target.dataset.removeDevice);
      const device = homeDevices(state).find((item) => item.id === id);
      if (device) openRemoveModal(device);
    });
    $('confirmCancelBtn').addEventListener('click', closeRemoveModal);
    $('confirmRemoveBtn').addEventListener('click', confirmRemovePhone);
    $('confirmRemove').addEventListener('click', (event) => {
      if (event.target === $('confirmRemove')) closeRemoveModal();
    });

    // Tailscale
    $('tsSwitch').addEventListener('click', (e) => toggleTailscale(e.currentTarget));
    $('tsSignInBtn').addEventListener('click', (e) => tailscaleSignIn(e.currentTarget));
    $('tsSignOutBtn').addEventListener('click', (e) => tailscaleSignOut(e.currentTarget));
    $('tsOpenUrlBtn').addEventListener('click', (e) => openTailscaleUrl(e.currentTarget));
    $('tsCopyUrlBtn').addEventListener('click', () => {
      if (state && state.tailscale.authUrl) {
        copyText(state.tailscale.authUrl, 'Sign-in link copied.');
      }
    });

    // Port
    $('portInput').addEventListener('input', () => {
      portDirty = true;
      portError = '';
      paintPort();
    });
    $('portInput').addEventListener('keydown', (event) => {
      if (event.key === 'Enter') {
        event.preventDefault();
        savePort();
      } else if (event.key === 'Escape') {
        portDirty = false;
        portError = '';
        $('portInput').blur();
        paintPort();
      }
    });
    $('savePortBtn').addEventListener('click', savePort);

    // Error dismiss
    $('errorDismissBtn').addEventListener('click', dismissError);

    // Application update
    $('checkUpdateBtn').addEventListener('click', (e) => checkForUpdates(e.currentTarget));
    $('downloadUpdateBtn').addEventListener('click', (e) => downloadUpdate(e.currentTarget));
    $('installUpdateBtn').addEventListener('click', (e) => installUpdate(e.currentTarget));
    $('updateLaterBtn').addEventListener('click', () => hideUpdatePrompt(true));
    $('updateNowBtn').addEventListener('click', (e) => acceptUpdatePrompt(e.currentTarget));
    $('updatePrompt').addEventListener('click', (event) => {
      if (event.target === $('updatePrompt')) hideUpdatePrompt(true);
    });

    // The graph canvas is sized in CSS pixels, so repaint when the window resizes.
    window.addEventListener('resize', () => paintUsage(false));

    // Escape closes the update prompt, the confirm dialog or settings
    document.addEventListener('keydown', (event) => {
      if (event.key !== 'Escape') return;
      if (!$('updatePrompt').hidden) {
        hideUpdatePrompt(true);
      } else if (!$('confirmRemove').hidden) {
        closeRemoveModal();
      } else if (settingsOpen) {
        setSettingsOpen(false);
      }
    });
  }

  // ---------------------------------------------------------------------
  // Start
  // ---------------------------------------------------------------------

  // Poll slowly while the window is hidden or minimized so the desktop app
  // does not keep waking up for a page nobody is looking at.
  let pollTimer = 0;
  function schedulePoll() {
    clearTimeout(pollTimer);
    pollTimer = setTimeout(async () => {
      await poll();
      schedulePoll();
    }, document.hidden ? HIDDEN_POLL_MS : POLL_MS);
  }
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) poll();
    schedulePoll();
  });

  wire();
  poll();
  schedulePoll();
  setInterval(tickLockout, 100);
})();

// Frameless window: drag, minimize and close are handled by the Rust shell.
document.getElementById('winbar').addEventListener('mousedown', (event) => {
  if (event.button !== 0) return;
  const button = event.target.closest('[data-win], #settingsBtn');
  if (!button) window.ipc?.postMessage('drag');
});
document.querySelectorAll('[data-win]').forEach((button) =>
  button.addEventListener('click', () => window.ipc?.postMessage(button.dataset.win))
);
