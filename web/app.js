(() => {
  'use strict';

  const HEADER_LEN = 14;
  const QUALITY_PRESETS = {
    low: { max_height: 480, quality: 50 },
    balanced: { max_height: 720, quality: 75 },
    sharp: { max_height: 1080, quality: 85 },
  };
  const RECONNECT_DELAYS_MS = [1000, 2000, 4000, 5000];
  const WEBRTC_CONNECT_TIMEOUT_MS = 7000;

  // DOM elements
  const pinScreen = document.getElementById('pin-screen');
  const pinForm = document.getElementById('pin-form');
  const pinInput = document.getElementById('pin-input');
  const pinSubmit = document.getElementById('pin-submit');
  const pinError = document.getElementById('pin-error');

  const viewerScreen = document.getElementById('viewer-screen');
  const viewport = document.getElementById('viewport');
  const videoEl = document.getElementById('video');
  const canvas = document.getElementById('screen');
  const ctx = canvas.getContext('2d', { alpha: false, desynchronized: true });
  const touchFeedback = document.getElementById('touch-feedback');

  const statusOverlay = document.getElementById('status-overlay');
  const statusSpinner = document.getElementById('status-spinner');
  const statusText = document.getElementById('status-text');
  const toastEl = document.getElementById('toast');

  const controlDock = document.getElementById('control-dock');
  const btnInputMode = document.getElementById('btn-input-mode');
  const btnKeyboard = document.getElementById('btn-keyboard');
  const btnDockHud = document.getElementById('btn-dock-hud');

  const keyboardBar = document.getElementById('keyboard-bar');
  const kbdInput = document.getElementById('kbd-input');
  const btnKbdClose = document.getElementById('btn-kbd-close');
  const kbdKeyBtns = Array.from(document.querySelectorAll('.kbd-btn[data-key]'));
  const kbdModBtns = Array.from(document.querySelectorAll('.kbd-btn[data-mod]'));
  const kbdComboBtns = Array.from(document.querySelectorAll('.kbd-btn[data-combo]'));

  const hud = document.getElementById('hud');
  const connDot = document.getElementById('conn-dot');
  const statsText = document.getElementById('stats-text');
  const btnControl = document.getElementById('btn-control');
  const btnAudio = document.getElementById('btn-audio');
  const btnTransport = document.getElementById('btn-transport');
  const btnResetZoom = document.getElementById('btn-reset-zoom');
  const btnFullscreen = document.getElementById('btn-fullscreen');
  const btnHideHud = document.getElementById('btn-hide-hud');
  const volumeWrap = document.getElementById('volume-wrap');
  const volumeSlider = document.getElementById('volume-slider');
  const monitorSelect = document.getElementById('monitor-select');
  const presetBtns = Array.from(document.querySelectorAll('[data-preset]'));
  const fpsBtns = Array.from(document.querySelectorAll('[data-fps]'));

  // Connection & transport state
  let ws = null;
  let pc = null;
  let remoteStream = null;
  let webrtcFallbackTimer = null;
  let reconnectTimer = null;
  let reconnectAttempt = 0;
  let pingTimer = null;
  let shouldReconnect = true;
  let wakeLock = null;
  let toastTimer = null;

  let serverWebrtcEnabled = false;
  let serverAudioEnabled = false;
  let serverControlAvailable = false;
  let hostAudioMuted = false;
  let userAudioEnabled = false;
  let userControlEnabled = false;
  let preferredTransport = 'webrtc'; // 'webrtc' | 'jpeg'
  let activeTransport = 'jpeg';      // 'webrtc' | 'jpeg'
  let initialTransportStarted = false;
  let hostBlanked = false;
  let streamMode = 'view_only';      // host permission: 'view_only' | 'control'
  let inputMode = 'touch';           // 'touch' | 'trackpad' | 'pan'
  let keyboardOpen = false;
  let composingText = false;
  const stickyMods = new Set();      // 'control' | 'alt' | 'shift' | 'meta'
  const KBD_SENTINEL = '\u200B';

  const isIOS = /iP(hone|ad|od)/.test(navigator.userAgent)
    || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
  let savedVolume = 1.0;
  try {
    const rawVol = localStorage.getItem('lanview_vol');
    if (rawVol !== null) {
      const parsed = Number(rawVol);
      if (Number.isFinite(parsed) && parsed >= 0 && parsed <= 1) {
        savedVolume = parsed;
      }
    }
  } catch (_) {}
  if (volumeSlider) {
    volumeSlider.value = String(Math.round(savedVolume * 100));
  }

  function showToast(text, durationMs = 3600) {
    if (!toastEl) return;
    toastEl.textContent = text;
    toastEl.classList.remove('hidden');
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      toastTimer = null;
      toastEl.classList.add('hidden');
    }, durationMs);
  }

  // JPEG decoding pipeline (latest-frame-only, zero GPU leak)
  let decoding = false;
  let pendingFrame = null;

  // Telemetry state
  const hasVideoFrameCb = typeof HTMLVideoElement !== 'undefined'
    && typeof HTMLVideoElement.prototype.requestVideoFrameCallback === 'function';
  let videoFrameCbId = null;
  let videoFrameCountWindow = 0;
  let frameCountWindow = 0;
  let bytesWindow = 0;
  let lastStatSample = performance.now();
  let lastRtcBytes = 0;
  let lastRtcFramesDecoded = 0;
  let lastRtcStatsTime = performance.now();
  let clientFps = 0;
  let kbps = 0;
  let rttMs = null;
  let streamWidth = 0;
  let streamHeight = 0;
  let currentQuality = 75;
  let currentFpsCap = 60;
  let currentPreset = 'balanced';

  // Zoom & pan state
  let scale = 1;
  let tx = 0;
  let ty = 0;
  let hudTimer = null;

  function showPinScreen(message) {
    cancelTouchSession();
    closeKeyboard(false);
    controlDock.classList.add('hidden');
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

  function syncMediaVisibility() {
    if (hostBlanked) {
      videoEl.classList.add('hidden');
      canvas.classList.add('hidden');
      return;
    }
    if (activeTransport === 'webrtc') {
      canvas.classList.add('hidden');
      videoEl.classList.remove('hidden');
    } else {
      videoEl.classList.add('hidden');
      canvas.classList.remove('hidden');
    }
  }

  function updateTransportButton() {
    if (!serverWebrtcEnabled) {
      btnTransport.classList.add('hidden');
    } else {
      btnTransport.classList.remove('hidden');
      btnTransport.textContent = activeTransport === 'webrtc' ? 'H.264' : 'JPEG';
    }
    updateFullscreenButton();
    updateAudioUi();
  }

  function isRtcConnected() {
    return !!(pc && (
      pc.connectionState === 'connected' ||
      pc.iceConnectionState === 'connected' ||
      pc.iceConnectionState === 'completed'
    ));
  }

  function syncAudioPlaybackElement() {
    const audible = serverAudioEnabled
      && activeTransport === 'webrtc'
      && userAudioEnabled
      && !hostAudioMuted
      && !hostBlanked;
    videoEl.muted = !audible;
    if (!isIOS) {
      videoEl.volume = savedVolume;
    }
  }

  function updateAudioUi() {
    const audioSupported = serverAudioEnabled && activeTransport === 'webrtc';
    if (!audioSupported) {
      if (btnAudio) btnAudio.classList.add('hidden');
      if (volumeWrap) volumeWrap.classList.add('hidden');
      syncAudioPlaybackElement();
      return;
    }

    if (btnAudio) {
      btnAudio.classList.remove('hidden');
      btnAudio.classList.toggle('active', userAudioEnabled && !hostAudioMuted);
      btnAudio.classList.toggle('muted-host', hostAudioMuted);
      btnAudio.textContent = hostAudioMuted
        ? 'Host Muted'
        : (userAudioEnabled ? 'Audio ON' : 'Audio Off');
    }

    if (volumeWrap) {
      volumeWrap.classList.toggle('hidden', isIOS || !userAudioEnabled || hostAudioMuted);
    }

    syncAudioPlaybackElement();
  }

  function setUserAudio(enabled) {
    if (enabled) {
      if (!serverAudioEnabled || activeTransport !== 'webrtc') {
        showToast('Audio requires H.264 / WebRTC mode');
        return;
      }
      if (hostAudioMuted) {
        showToast('Audio is muted on the host PC (press "a" on PC to unmute)');
        return;
      }
      userAudioEnabled = true;
      syncAudioPlaybackElement();
      videoEl.play().catch(() => {});
      sendControl({ type: 'set_audio', enabled: true });
    } else {
      userAudioEnabled = false;
      syncAudioPlaybackElement();
      sendControl({ type: 'set_audio', enabled: false });
    }
    updateAudioUi();
  }

  function isFullscreen() {
    return !!(
      document.fullscreenElement ||
      document.webkitFullscreenElement ||
      videoEl.webkitDisplayingFullscreen
    );
  }

  function canUseContainerFullscreen() {
    return !!(
      viewerScreen.requestFullscreen ||
      viewerScreen.webkitRequestFullscreen ||
      document.documentElement.requestFullscreen ||
      document.documentElement.webkitRequestFullscreen
    );
  }

  function canUseVideoFullscreen() {
    return activeTransport === 'webrtc' && typeof videoEl.webkitEnterFullscreen === 'function';
  }

  function updateFullscreenButton() {
    if (!btnFullscreen) return;
    const supported = canUseContainerFullscreen() || canUseVideoFullscreen();
    btnFullscreen.classList.toggle('hidden', !supported);
    btnFullscreen.textContent = isFullscreen() ? 'Exit' : 'Full';
  }

  async function toggleFullscreen() {
    try {
      if (isFullscreen()) {
        if (document.exitFullscreen) {
          await document.exitFullscreen();
        } else if (document.webkitExitFullscreen) {
          document.webkitExitFullscreen();
        } else if (typeof videoEl.webkitExitFullscreen === 'function') {
          videoEl.webkitExitFullscreen();
        }
        return;
      }

      const target = viewerScreen.requestFullscreen || viewerScreen.webkitRequestFullscreen
        ? viewerScreen
        : document.documentElement;

      if (target.requestFullscreen) {
        try {
          await target.requestFullscreen({ navigationUI: 'hide' });
        } catch (_) {
          await target.requestFullscreen();
        }
      } else if (target.webkitRequestFullscreen) {
        target.webkitRequestFullscreen();
      } else if (canUseVideoFullscreen()) {
        videoEl.webkitEnterFullscreen();
      }
    } catch (_) {
      // Fallback to native iOS video fullscreen if container requestFullscreen rejected.
      if (canUseVideoFullscreen()) {
        try { videoEl.webkitEnterFullscreen(); } catch (_) {}
      }
    } finally {
      updateFullscreenButton();
    }
  }

  function startVideoFrameCounter() {
    if (!hasVideoFrameCb || videoFrameCbId !== null) return;
    const onVideoFrame = () => {
      videoFrameCbId = null;
      if (activeTransport !== 'webrtc' || !videoEl.srcObject) return;
      videoFrameCountWindow += 1;
      videoFrameCbId = videoEl.requestVideoFrameCallback(onVideoFrame);
    };
    videoFrameCbId = videoEl.requestVideoFrameCallback(onVideoFrame);
  }

  function stopVideoFrameCounter() {
    if (hasVideoFrameCb && videoFrameCbId !== null && typeof videoEl.cancelVideoFrameCallback === 'function') {
      try { videoEl.cancelVideoFrameCallback(videoFrameCbId); } catch (_) {}
    }
    videoFrameCbId = null;
    videoFrameCountWindow = 0;
  }

  function clearCanvas() {
    if (canvas.width > 0 && canvas.height > 0) {
      ctx.fillStyle = '#000';
      ctx.fillRect(0, 0, canvas.width, canvas.height);
    }
  }

  function isControlActive() {
    return serverControlAvailable && streamMode === 'control' && userControlEnabled;
  }

  function updateTelemetryUi() {
    const tag = activeTransport === 'webrtc' ? 'H.264' : 'JPEG';
    const parts = [tag];
    if (isControlActive()) parts.push('CTRL');
    parts.push(`${clientFps} fps`);
    if (rttMs !== null) parts.push(`${Math.round(rttMs)} ms`);
    parts.push(`${kbps} KB/s`);
    if (streamWidth > 0 && streamHeight > 0) {
      parts.push(`${streamWidth}x${streamHeight}`);
    }
    statsText.textContent = parts.join(' | ');
  }

  function sendInput(payload) {
    if (!isControlActive() || hostBlanked) return;
    sendControl({ type: 'input_event', payload });
  }

  function releaseAllRemoteInput() {
    clearStickyMods(false);
    if (ws && ws.readyState === WebSocket.OPEN && isControlActive()) {
      sendControl({ type: 'input_event', payload: { kind: 'release_all' } });
    }
  }

  function syncDockPosition() {
    if (!isControlActive() || keyboardOpen) {
      controlDock.classList.add('hidden');
      return;
    }
    controlDock.classList.remove('hidden');
    controlDock.classList.toggle('hud-open', !hud.classList.contains('hud-hidden'));
  }

  function updateControlButton() {
    if (!btnControl) return;
    if (!serverControlAvailable) {
      btnControl.classList.add('hidden');
      return;
    }
    const hostLocked = streamMode !== 'control';
    btnControl.classList.remove('hidden');
    btnControl.classList.toggle('active', userControlEnabled && !hostLocked);
    btnControl.classList.toggle('muted-host', hostLocked);
    btnControl.textContent = hostLocked
      ? 'Ctrl Locked'
      : (userControlEnabled ? 'Control ON' : 'Control Off');
  }

  function setUserControl(enabled) {
    if (enabled) {
      if (!serverControlAvailable) return;
      if (streamMode !== 'control') {
        showToast('Control is locked on the host PC (press "c" on PC to unlock)');
        return;
      }
      userControlEnabled = true;
      sendControl({ type: 'set_control', enabled: true });
    } else {
      cancelTouchSession();
      closeKeyboard(false);
      releaseAllRemoteInput();
      userControlEnabled = false;
      sendControl({ type: 'set_control', enabled: false });
    }
    syncControlUi();
  }

  function syncControlUi() {
    updateControlButton();
    if (!isControlActive()) {
      cancelTouchSession();
      closeKeyboard(false);
      controlDock.classList.add('hidden');
      updateTelemetryUi();
      return;
    }
    const label =
      inputMode === 'touch' ? 'Touch' :
      inputMode === 'trackpad' ? 'Trackpad' :
      'Pan';
    btnInputMode.textContent = label;
    btnInputMode.classList.toggle('active', inputMode !== 'pan');
    btnKeyboard.classList.toggle('active', keyboardOpen);
    syncDockPosition();
    updateTelemetryUi();
  }

  function showTouchRipple(clientX, clientY, isRightClick) {
    if (!touchFeedback) return;
    const dot = document.createElement('span');
    dot.className = isRightClick ? 'touch-ripple touch-ripple-right' : 'touch-ripple';
    dot.style.left = `${clientX}px`;
    dot.style.top = `${clientY}px`;
    touchFeedback.appendChild(dot);
    const remove = () => {
      if (dot.parentNode) dot.parentNode.removeChild(dot);
    };
    dot.addEventListener('animationend', remove, { once: true });
    setTimeout(remove, 400);
  }

  function clientToNormalized(clientX, clientY) {
    const el = activeTransport === 'webrtc' ? videoEl : canvas;
    const mediaW = activeTransport === 'webrtc'
      ? (videoEl.videoWidth || streamWidth)
      : (canvas.width || streamWidth);
    const mediaH = activeTransport === 'webrtc'
      ? (videoEl.videoHeight || streamHeight)
      : (canvas.height || streamHeight);
    if (!mediaW || !mediaH) return null;

    const rect = el.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return null;

    const elAspect = rect.width / rect.height;
    const mediaAspect = mediaW / mediaH;
    let contentLeft = rect.left;
    let contentTop = rect.top;
    let contentW = rect.width;
    let contentH = rect.height;

    if (elAspect > mediaAspect) {
      contentW = rect.height * mediaAspect;
      contentLeft = rect.left + (rect.width - contentW) / 2;
    } else if (elAspect < mediaAspect) {
      contentH = rect.width / mediaAspect;
      contentTop = rect.top + (rect.height - contentH) / 2;
    }

    const rawX = (clientX - contentLeft) / contentW;
    const rawY = (clientY - contentTop) / contentH;
    const inside = rawX >= 0 && rawX <= 1 && rawY >= 0 && rawY <= 1;
    return {
      x: Math.min(1, Math.max(0, rawX)),
      y: Math.min(1, Math.max(0, rawY)),
      inside,
    };
  }

  setInterval(async () => {
    if (!ws || ws.readyState !== WebSocket.OPEN) return;

    if (activeTransport === 'webrtc' && isRtcConnected()) {
      try {
        const stats = await pc.getStats();
        const now = performance.now();
        const dt = Math.max(0.2, (now - lastRtcStatsTime) / 1000);
        let statFps = null;
        let framesDecoded = null;
        let totalBytes = 0;
        let sawBytes = false;
        stats.forEach((report) => {
          if (report.type === 'inbound-rtp' && (report.kind === 'video' || report.kind === 'audio')) {
            if (typeof report.bytesReceived === 'number') {
              totalBytes += report.bytesReceived;
              sawBytes = true;
            }
            if (report.kind === 'video') {
              if (typeof report.framesPerSecond === 'number') statFps = report.framesPerSecond;
              if (typeof report.framesDecoded === 'number') framesDecoded = report.framesDecoded;
              if (report.frameWidth > 0 && report.frameHeight > 0) {
                streamWidth = report.frameWidth;
                streamHeight = report.frameHeight;
              }
            }
          } else if (report.type === 'candidate-pair' && report.state === 'succeeded') {
            if (typeof report.currentRoundTripTime === 'number') {
              rttMs = report.currentRoundTripTime * 1000;
            }
          }
        });
        if (sawBytes) {
          if (lastRtcBytes > 0 && totalBytes >= lastRtcBytes) {
            kbps = Math.round(((totalBytes - lastRtcBytes) / 1024) / dt);
          }
          lastRtcBytes = totalBytes;
        }
        const decFps = framesDecoded !== null ? Math.round(Math.max(0, framesDecoded - lastRtcFramesDecoded) / dt) : null;
        if (framesDecoded !== null) lastRtcFramesDecoded = framesDecoded;

        if (hasVideoFrameCb && videoFrameCbId !== null) {
          clientFps = Math.round(videoFrameCountWindow / dt);
          videoFrameCountWindow = 0;
        } else if (decFps !== null) {
          clientFps = decFps;
        } else if (statFps !== null) {
          clientFps = Math.round(statFps);
        }
        lastRtcStatsTime = now;
        updateTelemetryUi();
        return;
      } catch (_) {
        // Fallback to standard counters
      }
    }

    const now = performance.now();
    const dt = (now - lastStatSample) / 1000;
    if (dt >= 0.5) {
      clientFps = Math.round(frameCountWindow / dt);
      kbps = Math.round((bytesWindow / 1024) / dt);
      frameCountWindow = 0;
      bytesWindow = 0;
      lastStatSample = now;
      updateTelemetryUi();
    }
  }, 1000);

  // --- Wake Lock ---
  async function requestWakeLock() {
    if (!('wakeLock' in navigator) || document.visibilityState !== 'visible') return;
    try {
      if (wakeLock) return;
      wakeLock = await navigator.wakeLock.request('screen');
      wakeLock.addEventListener('release', () => { wakeLock = null; });
    } catch (_) {}
  }

  // --- WebRTC H.264 Transport ---
  function closeWebRtc() {
    stopVideoFrameCounter();
    if (webrtcFallbackTimer) {
      clearTimeout(webrtcFallbackTimer);
      webrtcFallbackTimer = null;
    }
    if (pc) {
      pc.ontrack = null;
      pc.oniceconnectionstatechange = null;
      pc.onconnectionstatechange = null;
      try { pc.close(); } catch (_) {}
      pc = null;
    }
    remoteStream = null;
    videoEl.srcObject = null;
    videoEl.muted = true;
    lastRtcBytes = 0;
    lastRtcFramesDecoded = 0;
  }

  function activateJpegFallback(reason) {
    const hadAudio = userAudioEnabled;
    closeWebRtc();
    activeTransport = 'jpeg';
    if (hadAudio) {
      userAudioEnabled = false;
      showToast('Audio unavailable in JPEG mode');
    }
    updateTransportButton();
    syncMediaVisibility();
    sendControl({ type: 'set_transport', mode: 'jpeg', reason: reason || undefined });
    if (reason) {
      console.warn('[lanview]', reason);
    }
    if (!hostBlanked) {
      setConnDot('live');
      setStatusOverlay(false);
    }
    updateTelemetryUi();
  }

  async function startWebRtc() {
    if (!serverWebrtcEnabled || typeof RTCPeerConnection !== 'function') {
      activateJpegFallback('WebRTC unavailable');
      return;
    }

    closeWebRtc();
    activeTransport = 'webrtc';
    updateTransportButton();
    syncMediaVisibility();
    setConnDot('connecting');
    setStatusOverlay(true, 'Connecting H.264 stream...', true);

    try {
      const peer = new RTCPeerConnection({ iceServers: [] });
      pc = peer;
      remoteStream = new MediaStream();
      peer.addTransceiver('video', { direction: 'recvonly' });
      if (serverAudioEnabled) {
        peer.addTransceiver('audio', { direction: 'recvonly' });
      }

      peer.ontrack = (ev) => {
        if (pc !== peer) return;
        // Zero playout hint applies to video only; audio keeps a normal Wi-Fi jitter buffer.
        if (ev.track.kind === 'video' && ev.receiver) {
          if ('playoutDelayHint' in ev.receiver) {
            try { ev.receiver.playoutDelayHint = 0; } catch (_) {}
          }
          if ('jitterBufferTarget' in ev.receiver) {
            try { ev.receiver.jitterBufferTarget = 0; } catch (_) {}
          }
        }
        if (!remoteStream) {
          remoteStream = new MediaStream();
        }
        if (!remoteStream.getTracks().includes(ev.track)) {
          remoteStream.addTrack(ev.track);
        }
        if (videoEl.srcObject !== remoteStream) {
          videoEl.srcObject = remoteStream;
        }
        if (ev.track.kind === 'video') {
          lastRtcStatsTime = performance.now();
          videoFrameCountWindow = 0;
          startVideoFrameCounter();
          syncMediaVisibility();
          updateFullscreenButton();
        }
        syncAudioPlaybackElement();
        videoEl.play().catch(() => {});
      };

      const checkConnected = () => {
        if (pc !== peer) return;
        const ice = peer.iceConnectionState;
        const conn = peer.connectionState;
        if (ice === 'connected' || ice === 'completed' || conn === 'connected') {
          if (webrtcFallbackTimer) {
            clearTimeout(webrtcFallbackTimer);
            webrtcFallbackTimer = null;
          }
          if (!hostBlanked) {
            setConnDot('live');
            setStatusOverlay(false);
          }
          if (userAudioEnabled && serverAudioEnabled) {
            sendControl({ type: 'set_audio', enabled: true });
          }
          updateAudioUi();
          videoEl.play().catch(() => {});
        } else if (ice === 'failed' || conn === 'failed') {
          activateJpegFallback(
            `WebRTC connection failed (ice=${ice}, conn=${conn}, sig=${peer.signalingState}); switched to JPEG`
          );
        }
      };

      peer.oniceconnectionstatechange = checkConnected;
      peer.onconnectionstatechange = checkConnected;

      const offer = await peer.createOffer();
      await peer.setLocalDescription(offer);

      // Brief ICE gather wait (up to 350ms) so browser host candidate is bundled cleanly.
      if (peer.iceGatheringState !== 'complete') {
        await new Promise((resolve) => {
          const t = setTimeout(resolve, 350);
          peer.addEventListener('icegatheringstatechange', () => {
            if (peer.iceGatheringState === 'complete') {
              clearTimeout(t);
              resolve();
            }
          });
        });
      }

      if (pc !== peer || !ws || ws.readyState !== WebSocket.OPEN) return;

      sendControl({ type: 'webrtc_offer', sdp: peer.localDescription.sdp });

      webrtcFallbackTimer = setTimeout(() => {
        if (
          pc === peer &&
          peer.connectionState !== 'connected' &&
          peer.iceConnectionState !== 'connected' &&
          peer.iceConnectionState !== 'completed'
        ) {
          activateJpegFallback(
            `WebRTC timeout (ice=${peer.iceConnectionState}, conn=${peer.connectionState}, sig=${peer.signalingState})`
          );
        }
      }, WEBRTC_CONNECT_TIMEOUT_MS);
    } catch (err) {
      activateJpegFallback(`WebRTC error: ${err}`);
    }
  }

  // --- WebSocket Lifecycle ---
  function sendControl(obj) {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(obj));
    }
  }

  function cleanupWs() {
    initialTransportStarted = false;
    cancelTouchSession();
    clearStickyMods(false);
    closeWebRtc();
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
    hostBlanked = false;
    setConnDot('connecting');
    setStatusOverlay(true, 'Connecting...', true);

    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    ws = new WebSocket(`${proto}//${location.host}/ws`);
    ws.binaryType = 'arraybuffer';

    ws.onopen = () => {
      reconnectAttempt = 0;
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

    ws.onerror = () => {};

    ws.onclose = async (ev) => {
      cancelTouchSession();
      clearStickyMods(false);
      closeWebRtc();
      if (pingTimer) {
        clearInterval(pingTimer);
        pingTimer = null;
      }
      ws = null;

      if (ev.code === 4001) {
        shouldReconnect = false;
        clearCanvas();
        showPinScreen('Disconnected by host. Enter the new PIN to reconnect.');
        return;
      }

      if (!shouldReconnect) return;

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
      } catch (_) {}

      scheduleReconnect();
    };
  }

  async function handleControlMessage(raw) {
    let msg;
    try {
      msg = JSON.parse(raw);
    } catch (_) {
      return;
    }

    switch (msg.type) {
      case 'stream_meta': {
        const firstNegotiation = !initialTransportStarted;
        serverWebrtcEnabled = !!msg.webrtc_enabled;
        serverAudioEnabled = !!msg.audio_enabled;
        hostAudioMuted = !!msg.audio_muted;
        serverControlAvailable = !!msg.control_available;
        streamMode = msg.mode === 'control' ? 'control' : 'view_only';
        streamWidth = msg.width || streamWidth;
        streamHeight = msg.height || streamHeight;
        if (streamWidth > 0 && streamHeight > 0) {
          if (canvas.width !== streamWidth || canvas.height !== streamHeight) {
            canvas.width = streamWidth;
            canvas.height = streamHeight;
          }
        }
        populateMonitors(msg.monitors || [], msg.active_monitor_id);
        updateTransportButton();
        if (firstNegotiation && userControlEnabled && serverControlAvailable && streamMode === 'control') {
          sendControl({ type: 'set_control', enabled: true });
        }
        syncControlUi();

        if (firstNegotiation) {
          initialTransportStarted = true;
          if (serverWebrtcEnabled && preferredTransport === 'webrtc') {
            startWebRtc();
          } else {
            activateJpegFallback();
          }
        } else if (activeTransport === 'webrtc' && userAudioEnabled && !hostAudioMuted) {
          videoEl.play().catch(() => {});
        }
        updateTelemetryUi();
        break;
      }
      case 'webrtc_answer': {
        if (pc && typeof msg.sdp === 'string') {
          try {
            await pc.setRemoteDescription({ type: 'answer', sdp: msg.sdp });
          } catch (err) {
            activateJpegFallback(`Failed to apply WebRTC answer: ${err}`);
          }
        }
        break;
      }
      case 'host_status': {
        if (msg.state === 'active') {
          hostBlanked = false;
          syncMediaVisibility();
          updateAudioUi();
          setConnDot('live');
          setStatusOverlay(false);
          if (activeTransport === 'webrtc') {
            videoEl.play().catch(() => {});
          }
        } else if (msg.state === 'paused') {
          hostBlanked = true;
          cancelTouchSession();
          clearCanvas();
          syncMediaVisibility();
          updateAudioUi();
          setConnDot('connecting');
          setStatusOverlay(true, msg.message || 'Stream paused by host', false);
        } else if (msg.state === 'locked') {
          hostBlanked = true;
          cancelTouchSession();
          clearCanvas();
          syncMediaVisibility();
          updateAudioUi();
          setConnDot('connecting');
          setStatusOverlay(true, msg.message || 'Host screen locked', true);
        } else {
          setConnDot('connecting');
          setStatusOverlay(true, msg.message || 'Reconnecting capture...', true);
        }
        break;
      }
      case 'pong': {
        if (activeTransport !== 'webrtc' && typeof msg.client_ts === 'number') {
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
          closeWebRtc();
          clearCanvas();
          showPinScreen(msg.message || 'Disconnected by host.');
        } else if (msg.code === 'webrtc_failed') {
          activateJpegFallback(msg.message);
        } else if (msg.code === 'read_only_mode') {
          streamMode = 'view_only';
          userControlEnabled = false;
          syncControlUi();
          if (msg.message) showToast(msg.message);
        } else if (msg.code === 'control_busy') {
          userControlEnabled = false;
          syncControlUi();
          showToast(msg.message || 'Another viewer currently controls the host PC');
        } else if (msg.code === 'input_blocked') {
          showToast(msg.message || 'Blocked by Windows (Admin window in focus). Run lanview as Admin.');
        } else if (msg.code === 'audio_unavailable') {
          setUserAudio(false);
          showToast(msg.message || 'PC audio unavailable');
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

  // --- Binary JPEG Decoding (Fallback Mode: ImageBitmap + immediate .close()) ---
  function handleBinaryFrame(buf) {
    if (activeTransport !== 'jpeg' || buf.byteLength <= HEADER_LEN) return;
    const view = new DataView(buf);
    const version = view.getUint8(0);
    const codec = view.getUint8(1);
    if (version !== 1 || codec !== 1) return;

    const frameId = view.getUint32(2, false);
    const payload = buf.slice(HEADER_LEN);
    bytesWindow += buf.byteLength;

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
    syncDockPosition();
    resetHudHideTimer();
  }

  function hideHud() {
    hud.classList.add('hud-hidden');
    syncDockPosition();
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
      syncDockPosition();
    }, 3000);
  }

  btnHideHud.addEventListener('click', (e) => {
    e.stopPropagation();
    hideHud();
  });

  btnFullscreen.addEventListener('click', (e) => {
    e.stopPropagation();
    toggleFullscreen();
    resetHudHideTimer();
  });

  document.addEventListener('fullscreenchange', () => {
    updateFullscreenButton();
    clampTransform();
  });
  document.addEventListener('webkitfullscreenchange', () => {
    updateFullscreenButton();
    clampTransform();
  });
  videoEl.addEventListener('webkitbeginfullscreen', updateFullscreenButton);
  videoEl.addEventListener('webkitendfullscreen', updateFullscreenButton);
  updateFullscreenButton();

  // --- Floating Control Dock & Virtual Keyboard ---
  controlDock.addEventListener('pointerdown', (e) => e.stopPropagation());
  keyboardBar.addEventListener('pointerdown', (e) => e.stopPropagation());

  btnDockHud.addEventListener('click', (e) => {
    e.stopPropagation();
    toggleHud();
  });

  btnInputMode.addEventListener('click', (e) => {
    e.stopPropagation();
    cancelTouchSession();
    releaseAllRemoteInput();
    inputMode =
      inputMode === 'touch' ? 'trackpad' :
      inputMode === 'trackpad' ? 'pan' :
      'touch';
    syncControlUi();
  });

  function updateKeyboardBarOffset() {
    if (!keyboardOpen) {
      keyboardBar.style.bottom = '0px';
      return;
    }
    const vv = window.visualViewport;
    if (vv) {
      const inset = Math.max(0, window.innerHeight - (vv.height + vv.offsetTop));
      keyboardBar.style.bottom = `${inset}px`;
    } else {
      keyboardBar.style.bottom = '0px';
    }
  }

  function resetKbdSentinel() {
    kbdInput.value = KBD_SENTINEL;
    try {
      kbdInput.setSelectionRange(1, 1);
    } catch (_) {}
  }

  function openKeyboard() {
    if (!isControlActive()) return;
    cancelTouchSession();
    activePointers.clear();
    keyboardOpen = true;
    keyboardBar.classList.remove('hidden');
    hideHud();
    syncControlUi();
    resetKbdSentinel();
    // Must focus synchronously inside user gesture for iOS Safari.
    kbdInput.focus({ preventScroll: true });
    updateKeyboardBarOffset();
  }

  function closeKeyboard(sendRelease = true) {
    if (!keyboardOpen) return;
    keyboardOpen = false;
    composingText = false;
    keyboardBar.classList.add('hidden');
    keyboardBar.style.bottom = '0px';
    kbdInput.blur();
    clearStickyMods();
    activePointers.clear();
    if (sendRelease) {
      releaseAllRemoteInput();
    }
    syncControlUi();
  }

  function clearStickyMods() {
    if (stickyMods.size === 0) return;
    stickyMods.clear();
    kbdModBtns.forEach((b) => b.classList.remove('active'));
  }

  function sendKeyComboAtomic(keys) {
    const unique = [];
    for (const k of keys) {
      if (k && !unique.includes(k)) unique.push(k);
    }
    if (unique.length === 0) return;
    sendInput({ kind: 'key_combo', keys: unique });
  }

  function sendKeyTap(code) {
    // Wrap any locally toggled sticky modifiers into ONE atomic SendInput batch
    // so modifiers can never remain stuck if Windows launches an elevated window (e.g. Task Manager).
    const keys = [...stickyMods, code];
    sendKeyComboAtomic(keys);
    clearStickyMods();
  }

  function sendMouseClickAtomic(button, pt) {
    const mods = Array.from(stickyMods);
    const payload = { kind: 'mouse_click', button };
    if (pt) {
      payload.x = pt.x;
      payload.y = pt.y;
    }
    if (mods.length > 0) {
      payload.modifiers = mods;
    }
    sendInput(payload);
    clearStickyMods();
  }

  function asciiCharToRemoteKey(ch) {
    const lower = ch.toLowerCase();
    if (lower >= 'a' && lower <= 'z') return `key_${lower}`;
    if (lower >= '0' && lower <= '9') return `digit_${lower}`;
    if (lower === ' ') return 'space';
    return null;
  }

  function domKeyToRemoteKey(key) {
    switch (key) {
      case 'Enter': return 'enter';
      case 'Backspace': return 'backspace';
      case 'Tab': return 'tab';
      case 'Escape': return 'escape';
      case 'Delete': return 'delete';
      case 'ArrowUp': return 'arrow_up';
      case 'ArrowDown': return 'arrow_down';
      case 'ArrowLeft': return 'arrow_left';
      case 'ArrowRight': return 'arrow_right';
      case 'Home': return 'home';
      case 'End': return 'end';
      case 'PageUp': return 'page_up';
      case 'PageDown': return 'page_down';
      default: return null;
    }
  }

  btnKeyboard.addEventListener('click', (e) => {
    e.stopPropagation();
    if (keyboardOpen) {
      closeKeyboard(true);
    } else {
      openKeyboard();
    }
  });

  btnKbdClose.addEventListener('click', (e) => {
    e.stopPropagation();
    closeKeyboard(true);
  });

  for (const btn of kbdKeyBtns) {
    btn.addEventListener('click', (e) => {
      e.stopPropagation();
      const code = btn.dataset.key;
      if (!code) return;
      sendKeyTap(code);
      if (keyboardOpen) kbdInput.focus({ preventScroll: true });
    });
  }

  for (const btn of kbdModBtns) {
    btn.addEventListener('click', (e) => {
      e.stopPropagation();
      const mod = btn.dataset.mod;
      if (!mod) return;
      if (stickyMods.has(mod)) {
        stickyMods.delete(mod);
        btn.classList.remove('active');
      } else {
        stickyMods.add(mod);
        btn.classList.add('active');
      }
      if (keyboardOpen) kbdInput.focus({ preventScroll: true });
    });
  }

  for (const btn of kbdComboBtns) {
    btn.addEventListener('click', (e) => {
      e.stopPropagation();
      const parts = (btn.dataset.combo || '').split('+').filter(Boolean);
      if (parts.length === 0) return;
      sendKeyComboAtomic([...stickyMods, ...parts]);
      clearStickyMods();
      if (keyboardOpen) kbdInput.focus({ preventScroll: true });
    });
  }

  function hasNonShiftStickyMod() {
    return stickyMods.has('control') || stickyMods.has('alt') || stickyMods.has('meta');
  }

  function flushCommittedText(raw) {
    const clean = raw.replace(/\u200B/g, '');
    if (!clean) return;
    if (hasNonShiftStickyMod() && clean.length === 1) {
      const mapped = asciiCharToRemoteKey(clean);
      if (mapped) {
        sendKeyTap(mapped);
        return;
      }
    }
    sendInput({ kind: 'text', value: clean });
    clearStickyMods();
  }

  kbdInput.addEventListener('compositionstart', () => {
    composingText = true;
  });

  kbdInput.addEventListener('compositionend', () => {
    composingText = false;
    flushCommittedText(kbdInput.value);
    resetKbdSentinel();
  });

  kbdInput.addEventListener('keydown', (e) => {
    if (composingText) return;
    const special = domKeyToRemoteKey(e.key);
    if (special) {
      e.preventDefault();
      sendKeyTap(special);
      resetKbdSentinel();
      return;
    }
    if (hasNonShiftStickyMod() && e.key && e.key.length === 1) {
      const mapped = asciiCharToRemoteKey(e.key);
      if (mapped) {
        e.preventDefault();
        sendKeyTap(mapped);
        resetKbdSentinel();
      }
    }
  });

  kbdInput.addEventListener('input', () => {
    if (composingText) return;
    const val = kbdInput.value;
    if (val === '') {
      // Android Gboard soft Backspace deleted sentinel without emitting keydown('Backspace').
      sendKeyTap('backspace');
      resetKbdSentinel();
      return;
    }
    flushCommittedText(val);
    resetKbdSentinel();
  });

  if (window.visualViewport) {
    window.visualViewport.addEventListener('resize', updateKeyboardBarOffset);
    window.visualViewport.addEventListener('scroll', updateKeyboardBarOffset);
  }

  btnResetZoom.addEventListener('click', (e) => {
    e.stopPropagation();
    resetZoom();
    resetHudHideTimer();
  });

  if (btnControl) {
    btnControl.addEventListener('click', (e) => {
      e.stopPropagation();
      setUserControl(!userControlEnabled);
      resetHudHideTimer();
    });
  }

  if (btnAudio) {
    btnAudio.addEventListener('click', (e) => {
      e.stopPropagation();
      setUserAudio(!userAudioEnabled);
      resetHudHideTimer();
    });
  }

  if (volumeSlider) {
    volumeSlider.addEventListener('input', (e) => {
      e.stopPropagation();
      const val = Number(volumeSlider.value);
      if (Number.isFinite(val)) {
        savedVolume = Math.min(1, Math.max(0, val / 100));
        if (!isIOS) {
          videoEl.volume = savedVolume;
        }
        try { localStorage.setItem('lanview_vol', String(savedVolume)); } catch (_) {}
      }
      resetHudHideTimer();
    });
    volumeSlider.addEventListener('click', (e) => {
      e.stopPropagation();
      resetHudHideTimer();
    });
  }

  btnTransport.addEventListener('click', (e) => {
    e.stopPropagation();
    if (!serverWebrtcEnabled) return;
    if (activeTransport === 'webrtc') {
      preferredTransport = 'jpeg';
      activateJpegFallback('User switched to JPEG');
    } else {
      preferredTransport = 'webrtc';
      sendControl({ type: 'set_transport', mode: 'webrtc' });
      startWebRtc();
    }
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

  // --- Pinch-to-Zoom, Pan, Direct Touch Control & Trackpad ---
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
    const transform = `translate3d(${tx}px, ${ty}px, 0) scale(${scale})`;
    canvas.style.transform = transform;
    videoEl.style.transform = transform;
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

  // Direct-touch & trackpad gesture state
  const LONG_PRESS_MS = 450;
  const DRAG_THRESHOLD_PX = 10;
  let longPressTimer = null;
  let touchSession = null;
  let twoFingerState = null;
  let pendingMovePt = null;
  let pendingRelDx = 0;
  let pendingRelDy = 0;
  let moveRafId = null;

  function scheduleMoveFlush() {
    if (moveRafId !== null) return;
    moveRafId = requestAnimationFrame(() => {
      moveRafId = null;
      if (pendingMovePt) {
        const pt = pendingMovePt;
        pendingMovePt = null;
        sendInput({ kind: 'mouse_move', x: pt.x, y: pt.y });
      }
      if (pendingRelDx !== 0 || pendingRelDy !== 0) {
        const dx = Math.round(pendingRelDx);
        const dy = Math.round(pendingRelDy);
        pendingRelDx = 0;
        pendingRelDy = 0;
        if (dx !== 0 || dy !== 0) {
          sendInput({ kind: 'mouse_move_rel', dx, dy });
        }
      }
    });
  }

  function flushPendingMovesNow() {
    if (moveRafId !== null) {
      cancelAnimationFrame(moveRafId);
      moveRafId = null;
    }
    if (pendingMovePt) {
      const pt = pendingMovePt;
      pendingMovePt = null;
      sendInput({ kind: 'mouse_move', x: pt.x, y: pt.y });
    }
    if (pendingRelDx !== 0 || pendingRelDy !== 0) {
      const dx = Math.round(pendingRelDx);
      const dy = Math.round(pendingRelDy);
      pendingRelDx = 0;
      pendingRelDy = 0;
      if (dx !== 0 || dy !== 0) {
        sendInput({ kind: 'mouse_move_rel', dx, dy });
      }
    }
  }

  function clearLongPressTimer() {
    if (longPressTimer) {
      clearTimeout(longPressTimer);
      longPressTimer = null;
    }
  }

  function cancelTouchSession() {
    clearLongPressTimer();
    flushPendingMovesNow();
    if (touchSession && touchSession.phase === 'dragging' && touchSession.mode === 'touch') {
      sendInput({
        kind: 'mouse_up',
        button: 'left',
        x: touchSession.lastPt.x,
        y: touchSession.lastPt.y,
      });
    }
    touchSession = null;
    twoFingerState = null;
  }

  function isControlGestureActive() {
    return isControlActive() && !hostBlanked && inputMode !== 'pan';
  }

  function pointerDistance(a, b) {
    return Math.hypot(a.x - b.x, a.y - b.y);
  }

  function pointerMidpoint(a, b) {
    return { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 };
  }

  function applyPinchZoomAndPan(p1, p2) {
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
  }

  viewport.addEventListener('pointerdown', (e) => {
    viewport.setPointerCapture(e.pointerId);
    activePointers.set(e.pointerId, { x: e.clientX, y: e.clientY });

    if (!isControlGestureActive()) {
      if (activePointers.size === 1) {
        dragStart = { x: e.clientX, y: e.clientY, tx, ty };
        movedDuringGesture = false;
      } else if (activePointers.size === 2) {
        const [p1, p2] = Array.from(activePointers.values());
        lastPinchDist = pointerDistance(p1, p2);
        lastPinchMid = pointerMidpoint(p1, p2);
        movedDuringGesture = true;
      }
      return;
    }

    // Active remote control mode ('touch' or 'trackpad')
    if (activePointers.size === 1) {
      if (inputMode === 'touch') {
        const pt = clientToNormalized(e.clientX, e.clientY);
        if (!pt || !pt.inside) {
          touchSession = null;
          return;
        }
        touchSession = {
          mode: 'touch',
          phase: 'pending',
          pointerId: e.pointerId,
          startX: e.clientX,
          startY: e.clientY,
          startPt: pt,
          lastPt: pt,
        };
        clearLongPressTimer();
        longPressTimer = setTimeout(() => {
          longPressTimer = null;
          if (!touchSession || touchSession.phase !== 'pending' || activePointers.size !== 1) return;
          touchSession.phase = 'long_pressed';
          sendMouseClickAtomic('right', touchSession.startPt);
          showTouchRipple(touchSession.startX, touchSession.startY, true);
          if (navigator.vibrate) navigator.vibrate(25);
        }, LONG_PRESS_MS);
      } else {
        // Trackpad mode
        touchSession = {
          mode: 'trackpad',
          phase: 'pending',
          pointerId: e.pointerId,
          startX: e.clientX,
          startY: e.clientY,
          lastX: e.clientX,
          lastY: e.clientY,
        };
        clearLongPressTimer();
        longPressTimer = setTimeout(() => {
          longPressTimer = null;
          if (!touchSession || touchSession.phase !== 'pending' || activePointers.size !== 1) return;
          touchSession.phase = 'long_pressed';
          sendMouseClickAtomic('right', null);
          showTouchRipple(touchSession.startX, touchSession.startY, true);
          if (navigator.vibrate) navigator.vibrate(25);
        }, LONG_PRESS_MS);
      }
    } else if (activePointers.size === 2) {
      // Transition cleanly into 2-finger gesture; cancel any pending/active 1-finger action.
      clearLongPressTimer();
      if (touchSession && touchSession.phase === 'dragging' && touchSession.mode === 'touch') {
        flushPendingMovesNow();
        sendInput({
          kind: 'mouse_up',
          button: 'left',
          x: touchSession.lastPt.x,
          y: touchSession.lastPt.y,
        });
      }
      touchSession = null;

      const [p1, p2] = Array.from(activePointers.values());
      const dist = pointerDistance(p1, p2);
      const mid = pointerMidpoint(p1, p2);
      lastPinchDist = dist;
      lastPinchMid = mid;
      twoFingerState = {
        mode: scale > 1.05 ? 'zoom_pan' : 'undecided',
        initialDist: dist,
        initialMid: mid,
        lastMid: mid,
        scrollAccumX: 0,
        scrollAccumY: 0,
        moved: false,
      };
    }
  });

  viewport.addEventListener('pointermove', (e) => {
    if (!activePointers.has(e.pointerId)) return;
    activePointers.set(e.pointerId, { x: e.clientX, y: e.clientY });

    if (!isControlGestureActive()) {
      if (activePointers.size === 2) {
        const [p1, p2] = Array.from(activePointers.values());
        applyPinchZoomAndPan(p1, p2);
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
      return;
    }

    // 2-finger gesture: pinch zoom/pan vs scroll
    if (activePointers.size === 2 && twoFingerState) {
      const [p1, p2] = Array.from(activePointers.values());
      const dist = pointerDistance(p1, p2);
      const mid = pointerMidpoint(p1, p2);
      const dDist = Math.abs(dist - twoFingerState.initialDist);
      const dMid = Math.hypot(mid.x - twoFingerState.initialMid.x, mid.y - twoFingerState.initialMid.y);

      if (dDist > 10 || dMid > 10) {
        twoFingerState.moved = true;
      }

      if (twoFingerState.mode === 'undecided') {
        if (dDist > 18) {
          twoFingerState.mode = 'zoom_pan';
        } else if (dMid > 12) {
          twoFingerState.mode = 'scroll';
        }
      }

      if (twoFingerState.mode === 'zoom_pan') {
        applyPinchZoomAndPan(p1, p2);
      } else if (twoFingerState.mode === 'scroll') {
        const dx = mid.x - twoFingerState.lastMid.x;
        const dy = mid.y - twoFingerState.lastMid.y;
        twoFingerState.scrollAccumX += dx * 2.5;
        twoFingerState.scrollAccumY += dy * 3.0;
        const stepX = Math.trunc(twoFingerState.scrollAccumX);
        const stepY = Math.trunc(twoFingerState.scrollAccumY);
        if (Math.abs(stepX) >= 24 || Math.abs(stepY) >= 24) {
          twoFingerState.scrollAccumX -= stepX;
          twoFingerState.scrollAccumY -= stepY;
          if (inputMode === 'touch') {
            const pt = clientToNormalized(mid.x, mid.y);
            if (pt) {
              sendInput({ kind: 'mouse_wheel', dx: -stepX, dy: stepY, x: pt.x, y: pt.y });
            }
          } else {
            sendInput({ kind: 'mouse_wheel', dx: -stepX, dy: stepY });
          }
        }
      }
      twoFingerState.lastMid = mid;
      return;
    }

    // 1-finger control gesture
    if (activePointers.size === 1 && touchSession && touchSession.pointerId === e.pointerId) {
      if (touchSession.mode === 'touch') {
        const pt = clientToNormalized(e.clientX, e.clientY);
        if (!pt) return;
        touchSession.lastPt = pt;
        if (touchSession.phase === 'pending') {
          const dist = Math.hypot(e.clientX - touchSession.startX, e.clientY - touchSession.startY);
          if (dist > DRAG_THRESHOLD_PX) {
            clearLongPressTimer();
            touchSession.phase = 'dragging';
            sendInput({
              kind: 'mouse_down',
              button: 'left',
              x: touchSession.startPt.x,
              y: touchSession.startPt.y,
            });
            pendingMovePt = pt;
            scheduleMoveFlush();
          }
        } else if (touchSession.phase === 'dragging') {
          pendingMovePt = pt;
          scheduleMoveFlush();
        }
      } else if (touchSession.mode === 'trackpad') {
        const dx = e.clientX - touchSession.lastX;
        const dy = e.clientY - touchSession.lastY;
        touchSession.lastX = e.clientX;
        touchSession.lastY = e.clientY;
        if (touchSession.phase === 'pending') {
          const dist = Math.hypot(e.clientX - touchSession.startX, e.clientY - touchSession.startY);
          if (dist > 6) {
            clearLongPressTimer();
            touchSession.phase = 'moving';
          }
        }
        if (touchSession.phase === 'moving') {
          const gain = 1.65;
          pendingRelDx += dx * gain;
          pendingRelDy += dy * gain;
          scheduleMoveFlush();
        }
      }
    }
  });

  function onPointerEnd(e) {
    activePointers.delete(e.pointerId);
    if (activePointers.size < 2) {
      lastPinchDist = 0;
      lastPinchMid = null;
    }

    if (!isControlGestureActive()) {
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
      return;
    }

    // Active control mode cleanup
    if (twoFingerState) {
      if (activePointers.size === 0) {
        // Quick 2-finger tap in Trackpad mode -> right click
        if (inputMode === 'trackpad' && !twoFingerState.moved) {
          sendMouseClickAtomic('right', null);
        }
        twoFingerState = null;
      }
      return;
    }

    if (touchSession && touchSession.pointerId === e.pointerId) {
      clearLongPressTimer();
      const session = touchSession;
      touchSession = null;

      if (session.mode === 'touch') {
        if (session.phase === 'pending') {
          // Immediate atomic left click at exact tapped point; rapid double tap triggers Windows double-click.
          sendMouseClickAtomic('left', session.startPt);
          showTouchRipple(session.startX, session.startY, false);
        } else if (session.phase === 'dragging') {
          flushPendingMovesNow();
          const endPt = clientToNormalized(e.clientX, e.clientY) || session.lastPt;
          sendInput({ kind: 'mouse_up', button: 'left', x: endPt.x, y: endPt.y });
        }
      } else if (session.mode === 'trackpad') {
        flushPendingMovesNow();
        if (session.phase === 'pending') {
          sendMouseClickAtomic('left', null);
          showTouchRipple(session.startX, session.startY, false);
        }
      }
    }
  }

  viewport.addEventListener('pointerup', onPointerEnd);
  viewport.addEventListener('lostpointercapture', (e) => {
    if (activePointers.has(e.pointerId)) {
      onPointerEnd(e);
    }
  });
  viewport.addEventListener('pointercancel', () => {
    activePointers.clear();
    cancelTouchSession();
    releaseAllRemoteInput();
  });

  viewport.addEventListener('wheel', (e) => {
    e.preventDefault();
    if (isControlGestureActive() && !e.ctrlKey) {
      const dy = Math.round(-e.deltaY);
      const dx = Math.round(e.deltaX);
      if (inputMode === 'touch') {
        const pt = clientToNormalized(e.clientX, e.clientY);
        if (pt && pt.inside) {
          sendInput({ kind: 'mouse_wheel', dx, dy, x: pt.x, y: pt.y });
        }
      } else {
        sendInput({ kind: 'mouse_wheel', dx, dy });
      }
      return;
    }
    const factor = e.deltaY < 0 ? 1.15 : 1 / 1.15;
    scale = Math.min(5, Math.max(1, scale * factor));
    clampTransform();
  }, { passive: false });

  window.addEventListener('resize', () => {
    clampTransform();
    updateKeyboardBarOffset();
  });

  window.addEventListener('blur', () => {
    activePointers.clear();
    cancelTouchSession();
    releaseAllRemoteInput();
  });

  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState !== 'visible') {
      activePointers.clear();
      cancelTouchSession();
      releaseAllRemoteInput();
      return;
    }
    if (!viewerScreen.classList.contains('hidden')) {
      requestWakeLock();
      if (!ws && shouldReconnect) {
        if (reconnectTimer) {
          clearTimeout(reconnectTimer);
          reconnectTimer = null;
        }
        reconnectAttempt = 0;
        connectWs();
      } else if (activeTransport === 'webrtc' && videoEl.paused) {
        videoEl.play().catch(() => {});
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
    } catch (_) {}

    const hint = errParam === 'qr_invalid'
      ? 'QR link expired or already used. Enter the 6-digit PIN from the host terminal.'
      : null;
    showPinScreen(hint);
  }

  init();
})();
