(() => {
  'use strict';

  const HEADER_LEN = 14;
  const QUALITY_PRESETS = {
    low: { max_height: 480, quality: 50 },
    balanced: { max_height: 720, quality: 75 },
    sharp: { max_height: 1080, quality: 85 },
  };
  const RECONNECT_DELAYS_MS = [1000, 2000, 4000, 5000];

  // DOM elements
  const pinScreen = document.getElementById('pin-screen');
  const pinForm = document.getElementById('pin-form');
  const pinInput = document.getElementById('pin-input');
  const pinSubmit = document.getElementById('pin-submit');
  const pinError = document.getElementById('pin-error');

  const viewerScreen = document.getElementById('viewer-screen');
  const viewport = document.getElementById('viewport');
  const canvas = document.getElementById('screen');
  const ctx = canvas.getContext('2d', { alpha: false, desynchronized: true });

  const statusOverlay = document.getElementById('status-overlay');
  const statusSpinner = document.getElementById('status-spinner');
  const statusText = document.getElementById('status-text');

  const hud = document.getElementById('hud');
  const connDot = document.getElementById('conn-dot');
  const statsText = document.getElementById('stats-text');
  const btnResetZoom = document.getElementById('btn-reset-zoom');
  const btnHideHud = document.getElementById('btn-hide-hud');
  const monitorSelect = document.getElementById('monitor-select');
  const presetBtns = Array.from(document.querySelectorAll('[data-preset]'));
  const fpsBtns = Array.from(document.querySelectorAll('[data-fps]'));

  // Connection & streaming state
  let ws = null;
  let reconnectTimer = null;
  let reconnectAttempt = 0;
  let pingTimer = null;
  let shouldReconnect = true;
  let wakeLock = null;

  // Frame decoding pipeline (latest-frame-only, zero GPU leak)
  let decoding = false;
  let pendingFrame = null;

  // Telemetry state
  let frameCountWindow = 0;
  let bytesWindow = 0;
  let lastStatSample = performance.now();
  let clientFps = 0;
  let kbps = 0;
  let rttMs = null;
  let streamWidth = 0;
  let streamHeight = 0;
  let currentQuality = 75;
  let currentFpsCap = 30;
  let currentPreset = 'balanced';

  // Zoom & pan state
  let scale = 1;
  let tx = 0;
  let ty = 0;
  let hudTimer = null;

  function showPinScreen(message) {
    viewerScreen.classList.add('hidden');
    pinScreen.classList.remove('hidden');
    if (message) {
      pinError.textContent = message;
      pinError.classList.remove('hidden');
    } else {
      pinError.classList.add('hidden');
    }
    pinInput.value = '';
    pinInput.focus();
  }

  function showViewerScreen() {
    pinScreen.classList.add('hidden');
    viewerScreen.classList.remove('hidden');
    showHudTemporary();
    requestWakeLock();
    connectWs();
  }

  function setStatusOverlay(visible, text, showSpinner = true) {
    if (!visible) {
      statusOverlay.classList.add('hidden');
      return;
    }
    statusText.textContent = text;
    statusSpinner.classList.toggle('hidden', !showSpinner);
    statusOverlay.classList.remove('hidden');
  }

  function setConnDot(state) {
    connDot.className = 'dot ' + (
      state === 'live' ? 'dot-live' :
      state === 'error' ? 'dot-error' :
      'dot-connecting'
    );
  }

  function clearCanvas() {
    if (canvas.width > 0 && canvas.height > 0) {
      ctx.fillStyle = '#000';
      ctx.fillRect(0, 0, canvas.width, canvas.height);
    }
  }

  function updateTelemetryUi() {
    const parts = [`${clientFps} fps`];
    if (rttMs !== null) parts.push(`${Math.round(rttMs)} ms`);
    parts.push(`${kbps} KB/s`);
    if (streamWidth > 0 && streamHeight > 0) {
      parts.push(`${streamWidth}x${streamHeight}`);
    }
    parts.push(`Q${currentQuality}`);
    statsText.textContent = parts.join(' | ');
  }

  setInterval(() => {
    const now = performance.now();
    const dt = (now - lastStatSample) / 1000;
    if (dt >= 0.5) {
      clientFps = Math.round(frameCountWindow / dt);
      kbps = Math.round((bytesWindow / 1024) / dt);
      frameCountWindow = 0;
      bytesWindow = 0;
      lastStatSample = now;
      if (ws && ws.readyState === WebSocket.OPEN) {
        updateTelemetryUi();
      }
    }
  }, 1000);

  // --- Wake Lock (silently ignored on plain HTTP when browser requires HTTPS) ---
  async function requestWakeLock() {
    if (!('wakeLock' in navigator) || document.visibilityState !== 'visible') return;
    try {
      if (wakeLock) return;
      wakeLock = await navigator.wakeLock.request('screen');
      wakeLock.addEventListener('release', () => { wakeLock = null; });
    } catch (_) {
      // Expected on some mobile browsers over plain HTTP.
    }
  }

  // --- WebSocket Lifecycle ---
  function sendControl(obj) {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(obj));
    }
  }

  function cleanupWs() {
    if (pingTimer) {
      clearInterval(pingTimer);
      pingTimer = null;
    }
    if (reconnectTimer) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
    if (ws) {
      ws.onopen = null;
      ws.onmessage = null;
      ws.onerror = null;
      ws.onclose = null;
      try { ws.close(); } catch (_) {}
      ws = null;
    }
  }

  function scheduleReconnect() {
    if (!shouldReconnect) return;
    const delay = RECONNECT_DELAYS_MS[Math.min(reconnectAttempt, RECONNECT_DELAYS_MS.length - 1)];
    reconnectAttempt += 1;
    setConnDot('connecting');
    setStatusOverlay(true, `Reconnecting (${Math.round(delay / 1000)}s)...`, true);
    statsText.textContent = 'Reconnecting...';
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      connectWs();
    }, delay);
  }

  function connectWs() {
    cleanupWs();
    shouldReconnect = true;
    setConnDot('connecting');
    setStatusOverlay(true, 'Connecting...', true);

    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    ws = new WebSocket(`${proto}//${location.host}/ws`);
    ws.binaryType = 'arraybuffer';

    ws.onopen = () => {
      reconnectAttempt = 0;
      setConnDot('live');
      setStatusOverlay(false);
      updateTelemetryUi();

      pingTimer = setInterval(() => {
        sendControl({ type: 'ping', client_ts: Date.now() });
      }, 2000);
      sendControl({ type: 'ping', client_ts: Date.now() });
    };

    ws.onmessage = (ev) => {
      if (typeof ev.data === 'string') {
        handleControlMessage(ev.data);
      } else if (ev.data instanceof ArrayBuffer) {
        handleBinaryFrame(ev.data);
      }
    };

    ws.onerror = () => {
      // onclose handles reconnect / auth check
    };

    ws.onclose = async (ev) => {
      if (pingTimer) {
        clearInterval(pingTimer);
        pingTimer = null;
      }
      ws = null;

      if (ev.code === 4001) {
        // Kicked by host
        shouldReconnect = false;
        clearCanvas();
        showPinScreen('Disconnected by host. Enter the new PIN to reconnect.');
        return;
      }

      if (!shouldReconnect) return;

      // Verify whether session cookie is still valid before retrying forever.
      try {
        const res = await fetch('/api/auth/status', { cache: 'no-store' });
        if (res.ok) {
          const data = await res.json();
          if (!data.authenticated) {
            shouldReconnect = false;
            clearCanvas();
            showPinScreen('Session expired. Enter PIN to reconnect.');
            return;
          }
        }
      } catch (_) {
        // Network temporarily down; fall through to backoff reconnect.
      }

      scheduleReconnect();
    };
  }

  function handleControlMessage(raw) {
    let msg;
    try {
      msg = JSON.parse(raw);
    } catch (_) {
      return;
    }

    switch (msg.type) {
      case 'stream_meta': {
        streamWidth = msg.width || streamWidth;
        streamHeight = msg.height || streamHeight;
        if (streamWidth > 0 && streamHeight > 0) {
          if (canvas.width !== streamWidth || canvas.height !== streamHeight) {
            canvas.width = streamWidth;
            canvas.height = streamHeight;
          }
        }
        populateMonitors(msg.monitors || [], msg.active_monitor_id);
        updateTelemetryUi();
        break;
      }
      case 'host_status': {
        if (msg.state === 'active') {
          setConnDot('live');
          setStatusOverlay(false);
        } else if (msg.state === 'paused') {
          setConnDot('connecting');
          clearCanvas();
          setStatusOverlay(true, msg.message || 'Stream paused by host', false);
        } else if (msg.state === 'locked') {
          setConnDot('connecting');
          clearCanvas();
          setStatusOverlay(true, msg.message || 'Host screen locked', true);
        } else {
          setConnDot('connecting');
          setStatusOverlay(true, msg.message || 'Reconnecting capture...', true);
        }
        break;
      }
      case 'pong': {
        if (typeof msg.client_ts === 'number') {
          rttMs = Math.max(0, Date.now() - msg.client_ts);
        }
        if (typeof msg.quality === 'number') {
          currentQuality = msg.quality;
        }
        updateTelemetryUi();
        break;
      }
      case 'error': {
        if (msg.code === 'kicked') {
          shouldReconnect = false;
          clearCanvas();
          showPinScreen(msg.message || 'Disconnected by host.');
        }
        break;
      }
    }
  }

  function populateMonitors(monitors, activeId) {
    if (!monitors || monitors.length <= 1) {
      monitorSelect.classList.add('hidden');
      return;
    }
    monitorSelect.innerHTML = '';
    for (const m of monitors) {
      const opt = document.createElement('option');
      opt.value = String(m.id);
      opt.textContent = m.name;
      if (m.id === activeId) opt.selected = true;
      monitorSelect.appendChild(opt);
    }
    monitorSelect.classList.remove('hidden');
  }

  // --- Binary Frame Decoding (ImageBitmap + immediate .close()) ---
  function handleBinaryFrame(buf) {
    if (buf.byteLength <= HEADER_LEN) return;
    const view = new DataView(buf);
    const version = view.getUint8(0);
    const codec = view.getUint8(1);
    if (version !== 1 || codec !== 1) return;

    const frameId = view.getUint32(2, false);
    const payload = buf.slice(HEADER_LEN);
    bytesWindow += buf.byteLength;

    // Coalesce: if decoder is busy, overwrite pending frame (ack skipped frame so server doesn't stall).
    if (pendingFrame) {
      sendControl({ type: 'ack', frame_id: pendingFrame.frameId });
    }
    pendingFrame = { frameId, payload };
    if (!decoding) {
      drainDecodeQueue();
    }
  }

  async function drainDecodeQueue() {
    decoding = true;
    try {
      while (pendingFrame) {
        const current = pendingFrame;
        pendingFrame = null;

        const blob = new Blob([current.payload], { type: 'image/jpeg' });
        let bitmap = null;
        try {
          bitmap = await createImageBitmap(blob);
          if (canvas.width !== bitmap.width || canvas.height !== bitmap.height) {
            canvas.width = bitmap.width;
            canvas.height = bitmap.height;
            streamWidth = bitmap.width;
            streamHeight = bitmap.height;
          }
          ctx.drawImage(bitmap, 0, 0);
          frameCountWindow += 1;
        } catch (_) {
          // Ignore corrupted/aborted frame
        } finally {
          if (bitmap) {
            bitmap.close();
          }
          sendControl({ type: 'ack', frame_id: current.frameId });
        }
      }
    } finally {
      decoding = false;
    }
  }

  // --- HUD Visibility & Controls ---
  function showHudTemporary() {
    hud.classList.remove('hud-hidden');
    resetHudHideTimer();
  }

  function hideHud() {
    hud.classList.add('hud-hidden');
    if (hudTimer) {
      clearTimeout(hudTimer);
      hudTimer = null;
    }
  }

  function toggleHud() {
    if (hud.classList.contains('hud-hidden')) {
      showHudTemporary();
    } else {
      hideHud();
    }
  }

  function resetHudHideTimer() {
    if (hudTimer) clearTimeout(hudTimer);
    hudTimer = setTimeout(() => {
      hud.classList.add('hud-hidden');
    }, 3000);
  }

  btnHideHud.addEventListener('click', (e) => {
    e.stopPropagation();
    hideHud();
  });

  btnResetZoom.addEventListener('click', (e) => {
    e.stopPropagation();
    resetZoom();
    resetHudHideTimer();
  });

  for (const btn of presetBtns) {
    btn.addEventListener('click', (e) => {
      e.stopPropagation();
      const key = btn.dataset.preset;
      const preset = QUALITY_PRESETS[key];
      if (!preset) return;
      currentPreset = key;
      presetBtns.forEach((b) => b.classList.toggle('active', b === btn));
      sendControl({
        type: 'set_config',
        max_height: preset.max_height,
        quality: preset.quality,
        max_fps: currentFpsCap,
      });
      resetHudHideTimer();
    });
  }

  for (const btn of fpsBtns) {
    btn.addEventListener('click', (e) => {
      e.stopPropagation();
      const fps = Number(btn.dataset.fps);
      if (!Number.isFinite(fps)) return;
      currentFpsCap = fps;
      fpsBtns.forEach((b) => b.classList.toggle('active', b === btn));
      const preset = QUALITY_PRESETS[currentPreset];
      sendControl({
        type: 'set_config',
        max_height: preset.max_height,
        quality: preset.quality,
        max_fps: currentFpsCap,
      });
      resetHudHideTimer();
    });
  }

  monitorSelect.addEventListener('change', (e) => {
    e.stopPropagation();
    const id = Number(monitorSelect.value);
    if (Number.isInteger(id)) {
      sendControl({ type: 'set_config', monitor_id: id });
    }
    resetHudHideTimer();
  });

  monitorSelect.addEventListener('click', (e) => {
    e.stopPropagation();
    resetHudHideTimer();
  });

  // --- Pinch-to-Zoom, Pan, Double-Tap Reset & Tap HUD Toggle ---
  function clampTransform() {
    scale = Math.min(5, Math.max(1, scale));
    if (scale <= 1.01) {
      scale = 1;
      tx = 0;
      ty = 0;
    } else {
      const vw = viewport.clientWidth;
      const vh = viewport.clientHeight;
      const maxTx = (vw * (scale - 1)) / 2;
      const maxTy = (vh * (scale - 1)) / 2;
      tx = Math.min(maxTx, Math.max(-maxTx, tx));
      ty = Math.min(maxTy, Math.max(-maxTy, ty));
    }
    canvas.style.transform = `translate3d(${tx}px, ${ty}px, 0) scale(${scale})`;
    btnResetZoom.classList.toggle('hidden', scale <= 1.01);
  }

  function resetZoom() {
    scale = 1;
    tx = 0;
    ty = 0;
    clampTransform();
  }

  const activePointers = new Map();
  let lastPinchDist = 0;
  let lastPinchMid = null;
  let dragStart = null;
  let movedDuringGesture = false;
  let lastTapTime = 0;
  let singleTapTimer = null;

  function pointerDistance(a, b) {
    return Math.hypot(a.x - b.x, a.y - b.y);
  }

  function pointerMidpoint(a, b) {
    return { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 };
  }

  viewport.addEventListener('pointerdown', (e) => {
    viewport.setPointerCapture(e.pointerId);
    activePointers.set(e.pointerId, { x: e.clientX, y: e.clientY });

    if (activePointers.size === 1) {
      dragStart = { x: e.clientX, y: e.clientY, tx, ty };
      movedDuringGesture = false;
    } else if (activePointers.size === 2) {
      const [p1, p2] = Array.from(activePointers.values());
      lastPinchDist = pointerDistance(p1, p2);
      lastPinchMid = pointerMidpoint(p1, p2);
      movedDuringGesture = true;
    }
  });

  viewport.addEventListener('pointermove', (e) => {
    if (!activePointers.has(e.pointerId)) return;
    activePointers.set(e.pointerId, { x: e.clientX, y: e.clientY });

    if (activePointers.size === 2) {
      const [p1, p2] = Array.from(activePointers.values());
      const dist = pointerDistance(p1, p2);
      const mid = pointerMidpoint(p1, p2);
      if (lastPinchDist > 0 && lastPinchMid) {
        const factor = dist / lastPinchDist;
        const prevScale = scale;
        const nextScale = Math.min(5, Math.max(1, prevScale * factor));
        const ratio = nextScale / prevScale;

        const cx = viewport.clientWidth / 2;
        const cy = viewport.clientHeight / 2;
        tx = (tx - (mid.x - cx)) * ratio + (mid.x - cx) + (mid.x - lastPinchMid.x);
        ty = (ty - (mid.y - cy)) * ratio + (mid.y - cy) + (mid.y - lastPinchMid.y);
        scale = nextScale;
        clampTransform();
      }
      lastPinchDist = dist;
      lastPinchMid = mid;
      movedDuringGesture = true;
    } else if (activePointers.size === 1 && dragStart) {
      const dx = e.clientX - dragStart.x;
      const dy = e.clientY - dragStart.y;
      if (Math.hypot(dx, dy) > 8) {
        movedDuringGesture = true;
      }
      if (scale > 1.01) {
        tx = dragStart.tx + dx;
        ty = dragStart.ty + dy;
        clampTransform();
      }
    }
  });

  function onPointerEnd(e) {
    activePointers.delete(e.pointerId);
    if (activePointers.size < 2) {
      lastPinchDist = 0;
      lastPinchMid = null;
    }
    if (activePointers.size === 1) {
      const [rem] = Array.from(activePointers.values());
      dragStart = { x: rem.x, y: rem.y, tx, ty };
      return;
    }
    if (activePointers.size === 0 && !movedDuringGesture) {
      const now = Date.now();
      if (now - lastTapTime < 280) {
        if (singleTapTimer) {
          clearTimeout(singleTapTimer);
          singleTapTimer = null;
        }
        lastTapTime = 0;
        if (scale > 1.05) {
          resetZoom();
        } else {
          scale = 2.2;
          clampTransform();
        }
      } else {
        lastTapTime = now;
        singleTapTimer = setTimeout(() => {
          singleTapTimer = null;
          toggleHud();
        }, 260);
      }
    }
    dragStart = null;
  }

  viewport.addEventListener('pointerup', onPointerEnd);
  viewport.addEventListener('pointercancel', onPointerEnd);

  // Desktop mouse wheel zoom convenience
  viewport.addEventListener('wheel', (e) => {
    e.preventDefault();
    const factor = e.deltaY < 0 ? 1.15 : 1 / 1.15;
    scale = Math.min(5, Math.max(1, scale * factor));
    clampTransform();
  }, { passive: false });

  window.addEventListener('resize', clampTransform);

  // Reconnect immediately & re-acquire Wake Lock when returning from phone lock / background tab
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'visible' && !viewerScreen.classList.contains('hidden')) {
      requestWakeLock();
      if (!ws && shouldReconnect) {
        if (reconnectTimer) {
          clearTimeout(reconnectTimer);
          reconnectTimer = null;
        }
        reconnectAttempt = 0;
        connectWs();
      }
    }
  });

  // --- PIN Auth Form ---
  pinForm.addEventListener('submit', async (e) => {
    e.preventDefault();
    const pin = pinInput.value.replace(/\D/g, '').trim();
    if (pin.length !== 6) {
      pinError.textContent = 'Enter all 6 digits.';
      pinError.classList.remove('hidden');
      return;
    }

    pinSubmit.disabled = true;
    pinError.classList.add('hidden');
    try {
      const res = await fetch('/api/auth/pin', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ pin }),
      });
      if (res.ok) {
        showViewerScreen();
        return;
      }
      const body = await res.json().catch(() => ({}));
      if (res.status === 429) {
        const secs = body.retry_after_secs || 300;
        pinError.textContent = `Too many attempts. Try again in ${secs}s.`;
      } else if (typeof body.remaining_attempts === 'number') {
        pinError.textContent = `Invalid PIN (${body.remaining_attempts} attempts left).`;
      } else {
        pinError.textContent = 'Invalid PIN.';
      }
      pinError.classList.remove('hidden');
      pinInput.select();
    } catch (_) {
      pinError.textContent = 'Unable to reach host server.';
      pinError.classList.remove('hidden');
    } finally {
      pinSubmit.disabled = false;
    }
  });

  // --- Bootstrap ---
  async function init() {
    const params = new URLSearchParams(location.search);
    const errParam = params.get('err');
    if (params.has('err') || params.has('t')) {
      history.replaceState({}, '', '/');
    }

    try {
      const res = await fetch('/api/auth/status', { cache: 'no-store' });
      const data = await res.json();
      if (data.authenticated) {
        showViewerScreen();
        return;
      }
    } catch (_) {
      // Fall back to PIN screen
    }

    const hint = errParam === 'qr_invalid'
      ? 'QR link expired or already used. Enter the 6-digit PIN from the host terminal.'
      : null;
    showPinScreen(hint);
  }

  init();
})();
