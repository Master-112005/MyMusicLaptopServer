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
  const DEFAULT_PAIR_DESC =
    'Enter this code in the MyMusicServer app on your phone, or scan the QR code with the app.';
  const DEFAULT_QR_UNAVAILABLE =
    'Connect to Wi-Fi or Tailscale, then refresh the network.';

  const PAGE_META = {
    overview: {
      title: 'Overview',
      subtitle: 'Your music, streamed privately to one phone.',
    },
    pairing: {
      title: 'Pairing',
      subtitle: 'Connect the MyMusicServer app on your phone.',
    },
    library: {
      title: 'Library',
      subtitle: 'Songs and folders on this computer.',
    },
    tailscale: {
      title: 'Tailscale',
      subtitle: 'Reach this laptop privately from anywhere.',
    },
    settings: {
      title: 'Settings',
      subtitle: 'Port, storage and app information.',
    },
  };

  const TONE_CLASSES = ['tone-muted', 'tone-amber', 'tone-red', 'tone-green', 'tone-blue', 'tone-violet'];
  const numberFormat = new Intl.NumberFormat();

  const $ = (id) => document.getElementById(id);
  const qsa = (selector, root = document) => Array.from(root.querySelectorAll(selector));

  let state = null;
  let currentPage = 'overview';
  let connectionError = null;
  let folderPickerOpen = false;
  let portDirty = false;
  let portError = '';
  let qrKey = '';
  let polling = false;
  const pending = new Set();
  const lockout = { active: false, until: 0, total: 0 };

  // ---------------------------------------------------------------------
  // Small DOM helpers
  // ---------------------------------------------------------------------

  function setText(target, value) {
    const el = typeof target === 'string' ? $(target) : target;
    const text = value == null ? '' : String(value);
    if (el && el.textContent !== text) el.textContent = text;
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
    return `<svg class="${className}"><use href="#i-${name}"></use></svg>`;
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
    } catch (error) {
      connectionError =
        'Lost contact with the MyMusicServer background process. Keep this window open; retrying…';
      renderErrorBanner();
    } finally {
      polling = false;
    }
  }

  // ---------------------------------------------------------------------
  // Navigation
  // ---------------------------------------------------------------------

  function navigate(page) {
    if (!PAGE_META[page]) page = 'overview';
    const changed = currentPage !== page;
    currentPage = page;
    qsa('.nav-item').forEach((item) => {
      const active = item.dataset.nav === page;
      item.classList.toggle('active', active);
      if (active) item.setAttribute('aria-current', 'page');
      else item.removeAttribute('aria-current');
    });
    qsa('.view').forEach((view) => {
      view.hidden = view.dataset.view !== page;
    });
    setText('pageTitle', PAGE_META[page].title);
    setText('pageSubtitle', PAGE_META[page].subtitle);
    if (changed) $('content').scrollTop = 0;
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
    const locked = Boolean(state.running) && lockout.active && ms > 0;
    const seconds = locked ? Math.ceil(ms / 1000) : 0;
    const percent = locked && lockout.total > 0 ? Math.max(0, Math.min(100, (ms / lockout.total) * 100)) : 0;

    $('pairCode').classList.toggle('locked', locked);
    $('heroCode').classList.toggle('locked', locked);
    setHidden('lockoutBox', !locked);
    setText('lockoutSeconds', `${seconds} s`);
    const bar = $('lockoutBar');
    if (bar) bar.style.width = `${percent}%`;

    setText(
      'pairDesc',
      locked
        ? `Too many wrong codes. Pairing is paused for ${seconds} second${seconds === 1 ? '' : 's'}; a fresh code is ready when the pause ends.`
        : DEFAULT_PAIR_DESC
    );
    setText(
      'heroPairSub',
      locked
        ? `Paused · ${seconds}s`
        : 'Scan or type this code in the MyMusicServer phone app.'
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
    const ready = Boolean(s.running) && hasAddress;
    const key = ready
      ? s.pairing.uri || `${s.pairing.code}@${s.connection.advertisedIp}:${s.port}`
      : '';

    setHidden('pairQrSpotlight', !hasAddress);
    setHidden('pairQrUnavailable', hasAddress);
    if (!hasAddress) {
      setText(
        'pairQrUnavailableText',
        s.connection.addressHint || s.connection.networkHint || DEFAULT_QR_UNAVAILABLE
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
    setText('portBadge', state.port);
    if (!portDirty && document.activeElement !== input) {
      const value = String(state.port);
      if (input.value !== value) input.value = value;
    }
    input.disabled = running;
    const raw = input.value.trim();
    const changed = raw !== String(state.port);
    setHidden('portRunningHint', !running);
    const errorEl = $('portError');
    errorEl.hidden = !portError;
    if (portError) setText(errorEl, portError);
    $('savePortBtn').disabled = running || pending.has('set_port') || !portDirty || !changed;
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
  // Actions
  // ---------------------------------------------------------------------

  async function toggleServer(button) {
    if (!state || state.scanning) return;
    const wasRunning = state.running;
    const ok = await runAction(button, wasRunning ? 'stop' : 'start');
    if (!ok) return;
    await poll();
    if (wasRunning) toast('Server stopped.', 'info');
  }

  async function startServer(button) {
    if (!state || state.running) return;
    const ok = await runAction(button, 'start');
    if (ok) await poll();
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

  async function setMode(mode, button) {
    if (!state || state.modes.selected === mode) return;
    const ok = await runAction(button, 'set_mode', { mode });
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

  function openRemoveModal() {
    if (!state || !state.pairing.pairedDevice) return;
    setText('confirmRemoveName', state.pairing.pairedDevice);
    setHidden('confirmRemove', false);
    $('confirmRemoveBtn').focus();
  }

  function closeRemoveModal() {
    setHidden('confirmRemove', true);
    const button = $('confirmRemoveBtn');
    button.disabled = false;
    button.classList.remove('is-busy');
  }

  async function confirmRemovePhone() {
    const button = $('confirmRemoveBtn');
    const ok = await runAction(button, 'remove_phone');
    closeRemoveModal();
    if (ok) {
      await poll();
      toast('Phone removed. A new pairing code is ready.', 'success');
    }
  }

  // ---------------------------------------------------------------------
  // Rendering
  // ---------------------------------------------------------------------

  function heroCopy(s) {
    const running = Boolean(s.running);
    const scanning = Boolean(s.scanning);
    const device = s.pairing.pairedDevice;

    if (s.status === 'error' || s.phase === 'error') {
      return {
        eyebrow: 'NEEDS ATTENTION',
        title: "The server couldn't start",
        text:
          s.error ||
          'Check the message above, fix the problem, then press Start server again.',
      };
    }
    if (running) {
      if (scanning) {
        return {
          eyebrow: 'SCANNING LIBRARY',
          title: 'Looking through your music…',
          text: 'Reading tags and cover art from your folder. Pairing opens as soon as the scan finishes.',
        };
      }
      if (s.status === 'streaming') {
        return {
          eyebrow: 'STREAMING',
          title: 'Music is playing',
          text: `${device || 'Your phone'} is streaming from this laptop right now. You can close this window to keep it running.`,
        };
      }
      if (device) {
        return {
          eyebrow: 'PHONE PAIRED',
          title: 'Your music is ready to stream',
          text: `${device} is paired and can browse your library. Streams are served straight from this computer.`,
        };
      }
      return {
        eyebrow: 'WAITING FOR PHONE',
        title: 'Ready to pair your phone',
        text: 'Open MyMusicServer on your phone, then scan the QR code or type the 6-digit code. This laptop is listening on your network.',
      };
    }
    if (s.folder) {
      return {
        eyebrow: 'SERVER STOPPED',
        title: 'Ready to share your music',
        text: 'Start MyMusicServer to scan your folder and show a pairing code for your phone.',
      };
    }
    return {
      eyebrow: 'SERVER STOPPED',
      title: 'Ready to share your music',
      text: 'Choose the folder that holds your music, then start MyMusicServer to show a pairing code for your phone.',
    };
  }

  function applyState(s) {
    state = s;
    const running = Boolean(s.running);
    const scanning = Boolean(s.scanning);
    const device = s.pairing.pairedDevice;
    const folder = s.folder;
    const hasAddress = Boolean(s.connection.serverUrl);
    const lockedNow = lockout.active && lockout.until > Date.now();

    document.body.dataset.status = s.status;

    // Sidebar ----------------------------------------------------------
    setText('navCountLibrary', numberFormat.format(s.library.songs));
    setText('sideStatusLabel', s.statusLabel);
    setText('sideStatusSub', running ? `Port ${s.port} · ${s.modes.selectedShort}` : `Port ${s.port}`);
    setText('versionLine', `MyMusicServer v${s.version}`);
    setText('aboutVersion', s.version);

    const pairingDot = $('navDotPairing');
    pairingDot.hidden = !(running && !device && s.status !== 'scanning');
    pairingDot.classList.toggle('pulse', s.status === 'waiting');
    setTone(pairingDot, 'amber');

    const tsDot = $('navDotTailscale');
    const tsAlert = s.tailscale.enabled && ['amber', 'red'].includes(s.tailscale.statusTone);
    tsDot.hidden = !tsAlert;
    setTone(tsDot, s.tailscale.statusTone);

    // Topbar & primary controls ---------------------------------------
    setText('statusPillLabel', s.statusLabel);
    setText('topStartLabel', running ? 'Stop server' : 'Start server');
    $('topStartBtn').querySelector('use').setAttribute('href', running ? '#i-stop' : '#i-play');
    $('topStartBtn').disabled = scanning || pending.has('start') || pending.has('stop');
    $('topStartBtn').title = running ? 'Stop the server' : 'Start the server';

    setText('heroStartLabel', running ? 'Stop server' : 'Start server');
    $('heroStartBtn').querySelector('use').setAttribute('href', running ? '#i-stop' : '#i-play');
    $('heroStartBtn').disabled = scanning || pending.has('start') || pending.has('stop');

    for (const id of ['topRefreshBtn', 'heroRefreshBtn']) {
      const btn = $(id);
      btn.disabled = running || pending.has('refresh_network');
    }

    // Hero copy --------------------------------------------------------
    const copy = heroCopy(s);
    setText('heroEyebrow', copy.eyebrow);
    setText('heroTitle', copy.title);
    setText('heroText', copy.text);
    setText('heroMode', s.modes.selectedShort);
    setText('heroPort', s.port);
    setText(
      'heroSongs',
      `${numberFormat.format(s.library.songs)} ${s.library.songs === 1 ? 'song' : 'songs'}`
    );
    $('heroModeIcon').querySelector('use').setAttribute(
      'href',
      s.modes.selected === 'anywhere' ? '#i-globe' : '#i-wifi'
    );

    // Hero side tile ---------------------------------------------------
    const tileStopped = $('heroTileStopped');
    const tilePair = $('heroTilePair');
    const tileNoAddress = $('heroTileNoAddress');
    const tilePaired = $('heroTilePaired');
    const showPaired = running && Boolean(device) && s.status !== 'error';
    const showNoAddress = running && !device && !hasAddress && s.status !== 'error' && !scanning;
    const showPair = running && !device && hasAddress && s.status !== 'error' && !scanning;
    const showStopped = !showPaired && !showNoAddress && !showPair;

    tileStopped.hidden = !showStopped;
    tilePair.hidden = !showPair;
    tileNoAddress.hidden = !showNoAddress;
    tilePaired.hidden = !showPaired;

    $('qsFolder').classList.toggle('done', Boolean(folder));
    setText('qsFolderSub', folder || 'No folder selected yet');
    $('qsStart').classList.toggle('done', running);
    $('qsPair').classList.toggle('done', Boolean(device));
    setText(
      'qsPairSub',
      device ? `${device} is paired` : 'Scan the QR or enter the 6-digit code'
    );

    setText('heroCode', s.pairing.prettyCode || '000 000');
    setText('heroDeviceName', device || 'Phone');
    setText('heroDeviceBadge', (device || 'P').trim().charAt(0).toUpperCase() || 'P');
    setText(
      'heroDeviceSub',
      s.status === 'streaming' ? 'Streaming right now' : 'Paired and ready'
    );
    setText(
      'heroNoAddressText',
      s.connection.addressHint || s.connection.networkHint || DEFAULT_QR_UNAVAILABLE
    );

    // Connection card --------------------------------------------------
    setText('modeBadge', s.modes.selectedShort);
    setText('modeHomeLabel', s.modes.home.label);
    setText('modeAnywhereLabel', s.modes.anywhere.label);

    const modeHome = $('modeHome');
    const modeAnywhere = $('modeAnywhere');
    const modeButtons = [
      ['home_wifi', modeHome, s.modes.home],
      ['anywhere', modeAnywhere, s.modes.anywhere],
    ];
    for (const [key, btn, info] of modeButtons) {
      btn.classList.toggle('selected', s.modes.selected === key);
      btn.setAttribute('aria-pressed', s.modes.selected === key ? 'true' : 'false');
      btn.disabled = !info.available || pending.has('set_mode');
    }

    const networkHint = s.connection.networkHint;
    setHidden('networkHint', !networkHint);
    if (networkHint) setText('networkHintText', networkHint);

    const addressRow = $('addressRow');
    addressRow.classList.toggle('has-url', hasAddress);
    addressRow.classList.toggle('is-empty', !hasAddress);
    setText('serverUrl', hasAddress ? s.connection.serverUrl : 'Not available yet');
    $('copyUrlBtn').disabled = !hasAddress;

    const addressHint = s.connection.addressHint;
    setHidden('addressHint', !addressHint);
    if (addressHint) setText('addressHintText', addressHint);

    const listenLine = $('listenLine');
    listenLine.classList.toggle('is-live', running);
    listenLine.classList.toggle('tone-amber', s.connection.listenTone === 'amber');
    setText('listenText', s.connection.listenLine);

    // Overview library card -------------------------------------------
    setText('ovSongs', numberFormat.format(s.library.songs));
    setText('ovSkipped', numberFormat.format(s.library.skipped));
    setText('ovFolder', folder || 'No folder chosen yet');
    $('ovFolder').title = folder || '';
    setHidden('scanBadge', !scanning);
    $('ovChooseBtn').disabled = running || pending.has('choose_folder');
    $('ovRescanBtn').disabled =
      !running || scanning || !folder || pending.has('rescan');

    // Checklist --------------------------------------------------------
    const checkFolderDone = Boolean(folder);
    const checkStartDone = running;
    const checkPairDone = Boolean(device);
    const doneCount = [checkFolderDone, checkStartDone, checkPairDone].filter(Boolean).length;
    setText('checkProgress', `${doneCount} of 3 done`);

    const checkFolder = $('checkFolder');
    checkFolder.classList.toggle('done', checkFolderDone);
    setText('checkFolderAction', checkFolderDone ? (running ? 'View' : 'Change') : 'Choose');
    setText(
      'checkFolderSub',
      folder || 'Pick the top folder of your music collection'
    );

    const checkStart = $('checkStart');
    checkStart.classList.toggle('done', checkStartDone);
    setText('checkStartAction', running ? 'Running' : 'Start');
    setText(
      'checkStartSub',
      running ? `Running on port ${s.port}` : 'Scans the folder and starts listening'
    );
    checkStart.disabled = scanning || (!running && pending.has('start'));

    const checkPair = $('checkPair');
    checkPair.classList.toggle('done', checkPairDone);
    setText('checkPairAction', checkPairDone ? 'Manage' : 'Open');
    setText(
      'checkPairSub',
      device ? `${device} is paired` : 'Use the pairing code or scan the QR code'
    );

    setText('ovStoragePath', s.storage.appDataDir);

    // Pairing view -----------------------------------------------------
    setHidden('pairNotRunning', running);
    setHidden('pairWaiting', !running || Boolean(device));
    setHidden('pairPaired', !device);

    $('pairStartBtn').disabled = scanning || pending.has('start');
    $('pairChooseBtn').disabled = folderPickerOpen || pending.has('choose_folder');

    if (running && !device) {
      setText('pairCode', s.pairing.prettyCode || '000 000');
      setText('pairAddress', s.connection.serverUrl || '—');
      setText('pairUri', s.pairing.uri || '—');
      $('copyAddressBtn').disabled = !s.connection.serverUrl;
      $('copyUriBtn').disabled = !s.pairing.uri;
      setText('pairModeLabel', s.modes.selectedShort);
    }

    if (device) {
      setText('pairedDeviceName', device);
      const streaming = s.status === 'streaming';
      $('pairedStatus').classList.toggle('is-streaming', streaming);
      setText(
        'pairedStatusText',
        !running ? 'Paired · server stopped' : streaming ? 'Streaming now' : 'Ready to stream'
      );
    }

    // Library view -----------------------------------------------------
    setText('libSongs', numberFormat.format(s.library.songs));
    setText('libSkipped', numberFormat.format(s.library.skipped));
    setText('libFolder', folder || 'No folder chosen yet');
    $('copyFolderBtn').disabled = !folder;
    setHidden('libScanBadge', !scanning);
    setHidden('libRunningHint', !running);
    $('libChooseBtn').disabled = running || folderPickerOpen || pending.has('choose_folder');
    $('libRescanBtn').disabled =
      !running || scanning || !folder || pending.has('rescan');
    setText('libRescanLabel', scanning ? 'Scanning…' : 'Rescan library');

    // Tailscale view ---------------------------------------------------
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
    const tsToggleBtn = $('tsToggleBtn');
    setText(tsToggleBtn, ts.enabled ? 'Turn off' : 'Turn on');
    tsToggleBtn.disabled = pending.has('tailscale_toggle');

    // Settings storage paths ------------------------------------------
    setText('storageSettings', `${s.storage.appDataDir}\\settings.json`);
    setText('storageTailscale', `${s.storage.appDataDir}\\tailscale`);
    setText('storageHelper', s.storage.helperDir || `${s.storage.localDataDir}\\bin`);

    // Error banner, lockout and QR ------------------------------------
    renderErrorBanner();
    syncLockout(s.pairing.lockoutRemainingMs);
    tickLockout();
    updateQr(s);

    // Port editor ------------------------------------------------------
    paintPort();

    if (!loadedOnce) {
      loadedOnce = true;
      document.body.classList.add('is-ready');
    }
  }

  let loadedOnce = false;

  // ---------------------------------------------------------------------
  // Event wiring
  // ---------------------------------------------------------------------

  function wire() {
    qsa('.nav-item').forEach((item) => {
      item.addEventListener('click', () => navigate(item.dataset.nav));
    });
    qsa('[data-nav-link]').forEach((item) => {
      item.addEventListener('click', (event) => {
        event.preventDefault();
        navigate(item.dataset.navLink);
      });
    });
    $('sideStatus').addEventListener('click', () => navigate('overview'));

    // Server lifecycle
    $('topStartBtn').addEventListener('click', (e) => toggleServer(e.currentTarget));
    $('heroStartBtn').addEventListener('click', (e) => toggleServer(e.currentTarget));
    $('pairStartBtn').addEventListener('click', (e) => toggleServer(e.currentTarget));

    // Network
    $('topRefreshBtn').addEventListener('click', (e) => refreshNetwork(e.currentTarget));
    $('heroRefreshBtn').addEventListener('click', (e) => refreshNetwork(e.currentTarget));
    $('modeHome').addEventListener('click', (e) => setMode('home_wifi', e.currentTarget));
    $('modeAnywhere').addEventListener('click', (e) => setMode('anywhere', e.currentTarget));

    // Folder & library
    for (const id of ['ovChooseBtn', 'pairChooseBtn', 'libChooseBtn']) {
      $(id).addEventListener('click', () => chooseFolder());
    }
    for (const id of ['ovRescanBtn', 'libRescanBtn']) {
      $(id).addEventListener('click', (e) => rescan(e.currentTarget));
    }
    $('copyFolderBtn').addEventListener('click', () => {
      if (state && state.folder) copyText(state.folder, 'Folder path copied.');
    });

    // Copy buttons
    $('copyUrlBtn').addEventListener('click', () => {
      if (state) copyText(state.connection.serverUrl, 'Server address copied.');
    });
    $('copyAddressBtn').addEventListener('click', () => {
      if (state) copyText(state.connection.serverUrl, 'Server address copied.');
    });
    $('copyCodeBtn').addEventListener('click', () => {
      if (state) copyText(state.pairing.code, 'Pairing code copied.');
    });
    $('copyUriBtn').addEventListener('click', () => {
      if (state) copyText(state.pairing.uri, 'Pairing link copied.');
    });

    // Hero and checklist links
    $('heroPairBtn').addEventListener('click', () => navigate('pairing'));
    $('checkFolder').addEventListener('click', () => {
      if (state && state.running) {
        navigate('library');
        toast('Stop the server before choosing a different folder.', 'info');
      } else {
        chooseFolder();
      }
    });
    $('checkStart').addEventListener('click', (e) => {
      if (state && state.running) return;
      startServer(e.currentTarget);
    });
    $('checkPair').addEventListener('click', () => navigate('pairing'));

    // Remove phone modal
    $('removePhoneBtn').addEventListener('click', openRemoveModal);
    $('confirmCancelBtn').addEventListener('click', closeRemoveModal);
    $('confirmRemoveBtn').addEventListener('click', confirmRemovePhone);
    $('confirmRemove').addEventListener('click', (event) => {
      if (event.target === $('confirmRemove')) closeRemoveModal();
    });

    // Tailscale
    $('tsSwitch').addEventListener('click', (e) => toggleTailscale(e.currentTarget));
    $('tsToggleBtn').addEventListener('click', (e) => toggleTailscale(e.currentTarget));
    $('tsSignInBtn').addEventListener('click', (e) => tailscaleSignIn(e.currentTarget));
    $('tsSignOutBtn').addEventListener('click', (e) => tailscaleSignOut(e.currentTarget));
    $('tsOpenUrlBtn').addEventListener('click', (e) => openTailscaleUrl(e.currentTarget));
    $('tsCopyUrlBtn').addEventListener('click', () => {
      if (state && state.tailscale.authUrl) {
        copyText(state.tailscale.authUrl, 'Sign-in link copied.');
      }
    });

    // Settings port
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

    // Escape closes the confirm dialog
    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape' && !$('confirmRemove').hidden) {
        closeRemoveModal();
      }
    });
  }

  // ---------------------------------------------------------------------
  // Start
  // ---------------------------------------------------------------------

  navigate('overview');
  wire();
  poll();
  setInterval(poll, POLL_MS);
  setInterval(tickLockout, 100);
})();
