use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::rtp::Extension;
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::protocol::TransportMode;
use crate::server::hub::{Hub, ViewerHandle};

/// Owns a running `str0m` WebRTC peer task; dropping it aborts the UDP loop cleanly.
pub struct WebRtcSession {
    task: JoinHandle<()>,
}

impl Drop for WebRtcSession {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Negotiates an H.264 ICE-lite WebRTC session from a browser SDP Offer and spawns the
/// async UDP media pump. Returns the SDP Answer string + handle to the running peer task.
pub async fn start_webrtc_session(
    offer_sdp: &str,
    hub: Arc<Hub>,
    viewer: ViewerHandle,
) -> Result<(String, WebRtcSession)> {
    let udp = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
        .await
        .context("failed to bind ephemeral UDP socket for WebRTC")?;
    let local_port = udp.local_addr()?.port();

    let (mut rtc, answer_sdp, primary_local_addr) = build_rtc_and_accept_offer(
        offer_sdp,
        &hub.candidate_ips(),
        local_port,
        hub.audio_enabled(),
    )?;

    // Switch this viewer to WebRTC H.264 right away so the capture pipeline spins up H.264.
    viewer.set_transport(TransportMode::Webrtc);
    hub.request_keyframe();

    let task = tokio::spawn(async move {
        run_webrtc_loop(&mut rtc, udp, primary_local_addr, local_port, hub, viewer).await;
    });

    Ok((answer_sdp, WebRtcSession { task }))
}

/// Strips mDNS (`.local`) and non-IP `a=candidate:` lines from browser SDP offers before
/// parsing with `str0m` (whose SDP candidate parser requires literal IP addresses).
/// In `ice-lite` mode, the server learns the client's actual LAN IP from incoming STUN packets.
fn sanitize_offer_sdp(offer_sdp: &str) -> String {
    let mut out = String::with_capacity(offer_sdp.len());
    for line in offer_sdp.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = trimmed.strip_prefix("a=candidate:") {
            let mut parts = rest.split_whitespace();
            // Format: <foundation> <component> <protocol> <priority> <ip> <port> typ <type> ...
            let proto = parts.nth(2);
            let addr_str = parts.nth(1);
            let is_valid_udp_ip = matches!(proto, Some(p) if p.eq_ignore_ascii_case("udp"))
                && matches!(addr_str, Some(a) if a.parse::<IpAddr>().is_ok());
            if !is_valid_udp_ip {
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

/// Ensures the negotiated Opus `a=fmtp:` line advertises stereo playback (`stereo=1;sprop-stereo=1`),
/// because Chrome/Android otherwise defaults to mono decoding even when stereo Opus frames are sent.
fn ensure_opus_stereo_fmtp(sdp: &str) -> String {
    let mut opus_pt: Option<String> = None;
    for line in sdp.lines() {
        let trimmed = line.trim_end_matches('\r');
        if let Some(rest) = trimmed.strip_prefix("a=rtpmap:")
            && let Some((pt, codec)) = rest.split_once(' ')
            && codec.to_ascii_lowercase().starts_with("opus/48000")
        {
            opus_pt = Some(pt.to_string());
            break;
        }
    }
    let Some(pt) = opus_pt else {
        return sdp.to_string();
    };

    let fmtp_prefix = format!("a=fmtp:{pt} ");
    let mut found_fmtp = false;
    let mut out = String::with_capacity(sdp.len() + 32);

    for line in sdp.split_inclusive('\n') {
        let has_crlf = line.ends_with("\r\n");
        let eol = if has_crlf { "\r\n" } else { "\n" };
        let trimmed = line.trim_end_matches(['\r', '\n']);

        if let Some(params) = trimmed.strip_prefix(&fmtp_prefix) {
            found_fmtp = true;
            let mut tokens: Vec<String> = Vec::new();
            let mut has_stereo = false;
            let mut has_sprop_stereo = false;
            for raw_tok in params.split(';') {
                let tok = raw_tok.trim();
                if tok.is_empty() {
                    continue;
                }
                if tok.eq_ignore_ascii_case("stereo=1") {
                    has_stereo = true;
                    tokens.push(tok.to_string());
                } else if tok.eq_ignore_ascii_case("stereo=0") {
                    has_stereo = true;
                    tokens.push("stereo=1".to_string());
                } else if tok.eq_ignore_ascii_case("sprop-stereo=1") {
                    has_sprop_stereo = true;
                    tokens.push(tok.to_string());
                } else if tok.eq_ignore_ascii_case("sprop-stereo=0") {
                    has_sprop_stereo = true;
                    tokens.push("sprop-stereo=1".to_string());
                } else {
                    tokens.push(tok.to_string());
                }
            }
            if !has_stereo {
                tokens.push("stereo=1".to_string());
            }
            if !has_sprop_stereo {
                tokens.push("sprop-stereo=1".to_string());
            }
            out.push_str(&fmtp_prefix);
            out.push_str(&tokens.join(";"));
            out.push_str(eol);
            continue;
        }

        out.push_str(line);
    }

    if !found_fmtp {
        let rtpmap_prefix = format!("a=rtpmap:{pt} ");
        let mut with_fmtp = String::with_capacity(out.len() + 64);
        for line in out.split_inclusive('\n') {
            let eol = if line.ends_with("\r\n") { "\r\n" } else { "\n" };
            with_fmtp.push_str(line);
            if line.trim_end_matches(['\r', '\n']).starts_with(&rtpmap_prefix) {
                with_fmtp.push_str(&format!(
                    "a=fmtp:{pt} minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1{eol}"
                ));
            }
        }
        return with_fmtp;
    }

    out
}

fn build_rtc_and_accept_offer(
    offer_sdp: &str,
    candidate_ips: &[Ipv4Addr],
    local_port: u16,
    audio_enabled: bool,
) -> Result<(Rtc, String, SocketAddr)> {
    let mut builder = Rtc::builder()
        .clear_codecs()
        .enable_h264(true)
        // Advertise playout-delay RTP extension so browsers minimize jitter buffer latency.
        .set_extension(5, Extension::PlayoutDelay);
    if audio_enabled {
        builder = builder.enable_opus(true, false);
    }
    let mut rtc = builder.build(Instant::now());

    let mut primary_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_port);
    let mut added_ips: Vec<Ipv4Addr> = Vec::new();

    for &ip in candidate_ips {
        if !added_ips.contains(&ip) {
            let addr = SocketAddr::new(IpAddr::V4(ip), local_port);
            if added_ips.is_empty() {
                primary_addr = addr;
            }
            if let Ok(cand) = Candidate::host(addr, "udp") {
                rtc.add_local_candidate(cand);
                added_ips.push(ip);
            }
        }
    }

    // Always also offer 127.0.0.1 so local desktop browser testing connects immediately.
    if !added_ips.contains(&Ipv4Addr::LOCALHOST) {
        let lo = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_port);
        if let Ok(cand) = Candidate::host(lo, "udp") {
            rtc.add_local_candidate(cand);
        }
    }

    let cleaned = sanitize_offer_sdp(offer_sdp);
    let offer = SdpOffer::from_sdp_string(&cleaned).context("invalid WebRTC SDP offer")?;
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .context("str0m failed to accept WebRTC SDP offer (ensure browser supports H.264)")?;

    let answer_sdp = if audio_enabled {
        ensure_opus_stereo_fmtp(&answer.to_sdp_string())
    } else {
        answer.to_sdp_string()
    };

    debug!("WebRTC SDP answer:\n{answer_sdp}");

    Ok((rtc, answer_sdp, primary_addr))
}

struct SessionState {
    video_mid: Option<Mid>,
    video_pt: Option<Pt>,
    audio_mid: Option<Mid>,
    audio_pt: Option<Pt>,
    audio_rtp_ticks: Option<u64>,
    connected: bool,
    ever_connected: bool,
    need_keyframe: bool,
    disconnected: bool,
}

async fn run_webrtc_loop(
    rtc: &mut Rtc,
    udp: UdpSocket,
    local_addr: SocketAddr,
    local_port: u16,
    hub: Arc<Hub>,
    viewer: ViewerHandle,
) {
    let mut h264_rx = hub.subscribe_h264();
    let mut opus_rx = hub.subscribe_opus();
    let mut shutdown_rx = hub.subscribe_shutdown();
    let mut recv_buf = vec![0u8; 64 * 1024];

    let mut state = SessionState {
        video_mid: None,
        video_pt: None,
        audio_mid: None,
        audio_pt: None,
        audio_rtp_ticks: None,
        connected: false,
        ever_connected: false,
        need_keyframe: true,
        disconnected: false,
    };
    let stream_origin = Instant::now();

    // Prime str0m/ICE with an initial Timeout so `IceAgent::last_now` is initialized
    // (is-0.12 returns `poll_timeout() == None` -> `not_happening()` until the first Timeout).
    if let Err(err) = rtc.handle_input(Input::Timeout(Instant::now())) {
        warn!("WebRTC initial timeout failed: {err}");
        viewer.set_transport(TransportMode::Jpeg);
        return;
    }

    // Initial drain (processes MediaAdded and starts ICE connectivity checks).
    let mut next_timeout = match drain_outputs(rtc, &udp, &hub, &mut state).await {
        Ok(t) => t,
        Err(err) => {
            warn!("WebRTC initial output drain failed: {err}");
            viewer.set_transport(TransportMode::Jpeg);
            return;
        }
    };

    loop {
        if state.disconnected || !rtc.is_alive() {
            break;
        }

        let sleep_dur = next_timeout
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(1), Duration::from_secs(1));
        let timer = tokio::time::sleep(sleep_dur);
        tokio::pin!(timer);

        tokio::select! {
            biased;

            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    rtc.disconnect();
                    break;
                }
            }

            recv = udp.recv_from(&mut recv_buf) => {
                match recv {
                    Ok((len, src_addr)) => {
                        let now = Instant::now();
                        let dest_addr = if src_addr.ip().is_loopback() {
                            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_port)
                        } else {
                            local_addr
                        };
                        match Receive::new(Protocol::Udp, src_addr, dest_addr, &recv_buf[..len]) {
                            Ok(packet) => {
                                if let Err(err) = rtc.handle_input(Input::Receive(now, packet)) {
                                    warn!("WebRTC input error: {err}");
                                    break;
                                }
                            }
                            Err(_) => continue,
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {
                        // Windows returns WSAECONNRESET (10054) when an earlier UDP probe to an
                        // unreachable remote candidate (e.g. WSL/Docker adapter) triggers ICMP Port Unreachable.
                        continue;
                    }
                    Err(err) => {
                        debug!("WebRTC UDP recv error: {err}");
                        break;
                    }
                }
            }

            frame_res = h264_rx.recv(), if state.connected => {
                match frame_res {
                    Ok(frame) => {
                        if state.need_keyframe {
                            if !frame.is_keyframe {
                                continue;
                            }
                            state.need_keyframe = false;
                        }
                        if let Some(mid) = state.video_mid
                            && let Some(writer) = rtc.writer(mid)
                        {
                            let pt = state.video_pt.or_else(|| {
                                writer
                                    .payload_params()
                                    .find(|p| {
                                        p.spec().codec == Codec::H264
                                            && p.spec().format.packetization_mode == Some(1)
                                    })
                                    .or_else(|| {
                                        writer
                                            .payload_params()
                                            .find(|p| p.spec().codec == Codec::H264)
                                    })
                                    .map(|p| p.pt())
                            });
                            if let Some(pt) = pt {
                                state.video_pt = Some(pt);
                                let elapsed_us = frame
                                    .captured_at
                                    .saturating_duration_since(stream_origin)
                                    .as_micros() as u64;
                                let rtp_ticks = elapsed_us.saturating_mul(90) / 1000;
                                let mtime = MediaTime::from_90khz(rtp_ticks);
                                if let Err(err) = writer
                                    // Zero playout delay prevents Chrome Android from dropping painted frames on SurfaceTexture.
                                    .playout_delay(MediaTime::ZERO, MediaTime::ZERO)
                                    .write(pt, frame.captured_at, mtime, Arc::clone(&frame.annex_b))
                                {
                                    debug!("WebRTC writer.write failed: {err}");
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(skipped, "WebRTC H.264 receiver lagged; requesting fresh IDR keyframe");
                        state.need_keyframe = true;
                        hub.request_keyframe();
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }

            pkt_res = opus_rx.recv(), if state.connected && state.audio_mid.is_some() => {
                match pkt_res {
                    Ok(pkt) => {
                        if !viewer.is_audio_active() {
                            state.audio_rtp_ticks = None;
                            continue;
                        }
                        if let Some(mid) = state.audio_mid
                            && let Some(writer) = rtc.writer(mid)
                        {
                            let pt = state.audio_pt.or_else(|| {
                                writer
                                    .payload_params()
                                    .find(|p| p.spec().codec == Codec::Opus)
                                    .map(|p| p.pt())
                            });
                            if let Some(pt) = pt {
                                state.audio_pt = Some(pt);
                                const AUDIO_DRIFT_REANCHOR_TICKS: u64 = 2880; // 60 ms at 48 kHz
                                let wall_ticks = pkt
                                    .captured_at
                                    .saturating_duration_since(stream_origin)
                                    .as_micros() as u64
                                    * 48
                                    / 1000;
                                let ticks = match state.audio_rtp_ticks {
                                    Some(prev) => {
                                        let next = prev.saturating_add(u64::from(pkt.samples));
                                        if pkt.is_resume {
                                            // On resume after silence, re-anchor forward without ever going backwards.
                                            wall_ticks.max(next)
                                        } else if next.abs_diff(wall_ticks) > AUDIO_DRIFT_REANCHOR_TICKS {
                                            // Keep RTP timestamps strictly monotonic even if wall-clock lags behind.
                                            wall_ticks.max(prev.saturating_add(1))
                                        } else {
                                            next
                                        }
                                    }
                                    None => wall_ticks,
                                };
                                state.audio_rtp_ticks = Some(ticks);
                                let mtime = MediaTime::new(ticks, Frequency::FORTY_EIGHT_KHZ);
                                // Do not force zero playout delay on audio; Wi-Fi needs a small jitter buffer.
                                if let Err(err) = writer.write(pt, pkt.captured_at, mtime, Arc::clone(&pkt.data)) {
                                    debug!("WebRTC audio writer.write failed: {err}");
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(skipped, "WebRTC Opus receiver lagged; re-anchoring audio timestamp");
                        state.audio_rtp_ticks = None;
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }

            _ = &mut timer => {
                if let Err(err) = rtc.handle_input(Input::Timeout(Instant::now())) {
                    warn!("WebRTC timeout handling failed: {err}");
                    break;
                }
            }
        }

        match drain_outputs(rtc, &udp, &hub, &mut state).await {
            Ok(t) => next_timeout = t,
            Err(err) => {
                warn!("WebRTC output drain ended: {err}");
                break;
            }
        }
    }

    debug!("WebRTC peer session ended");
}

async fn drain_outputs(
    rtc: &mut Rtc,
    udp: &UdpSocket,
    hub: &Hub,
    state: &mut SessionState,
) -> Result<Instant> {
    let mut immediate_timeouts = 0u32;
    loop {
        match rtc.poll_output().context("str0m poll_output failed")? {
            Output::Timeout(instant) => {
                // str0m queues frames on writer.write() and packetizes them on the next
                // Input::Timeout, returning already_happened(). Drive due timeouts inline
                // so frames never stall on Windows' 15.6ms timer granularity.
                let now = Instant::now();
                if instant <= now && immediate_timeouts < 64 && rtc.is_alive() {
                    immediate_timeouts += 1;
                    rtc.handle_input(Input::Timeout(now))
                        .context("str0m immediate timeout failed")?;
                    continue;
                }
                return Ok(instant);
            }
            Output::Transmit(tx) => {
                if let Err(err) = udp.send_to(&tx.contents, tx.destination).await {
                    debug!(dest = %tx.destination, "WebRTC UDP send error: {err}");
                }
            }
            Output::Event(ev) => match ev {
                Event::Connected => {
                    state.connected = true;
                    state.ever_connected = true;
                    state.need_keyframe = true;
                    hub.request_keyframe();
                    println!("[+] WebRTC H.264 connected (UDP streaming active)");
                    info!("WebRTC ICE/DTLS connected (streaming H.264)");
                }
                Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                    state.connected = false;
                    // In ice-lite mode, str0m transitions Checking -> Disconnected immediately
                    // before the remote peer sends its first STUN Binding Request. Only end
                    // the session if we had already connected and later lost connectivity.
                    if state.ever_connected {
                        state.disconnected = true;
                        debug!("WebRTC ICE disconnected after active session");
                    } else {
                        debug!("WebRTC ICE idle (waiting for incoming STUN from client)");
                    }
                }
                Event::MediaAdded(media) => {
                    match media.kind {
                        MediaKind::Video => {
                            state.video_mid = Some(media.mid);
                            debug!(mid = ?media.mid, dir = ?media.direction, "WebRTC video track negotiated");
                        }
                        MediaKind::Audio => {
                            state.audio_mid = Some(media.mid);
                            debug!(mid = ?media.mid, dir = ?media.direction, "WebRTC audio track negotiated");
                        }
                    }
                }
                Event::KeyframeRequest(_) => {
                    state.need_keyframe = true;
                    hub.request_keyframe();
                    debug!("WebRTC RTCP PLI/FIR received -> forcing H.264 keyframe");
                }
                _ => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdp_offer_with_mdns_candidates_negotiates_h264_ice_lite_answer() {
        // Real browser-style recvonly H.264 SDP offer including mDNS .local + TCP candidates.
        let sample_offer = "\
v=0\r\n\
o=- 123456789 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
a=msid-semantic: WMS\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtcp:9 IN IP4 0.0.0.0\r\n\
a=ice-ufrag:testufrag\r\n\
a=ice-pwd:testpasswordlongenough123456\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 H264/90000\r\n\
a=rtcp-fb:96 nack\r\n\
a=rtcp-fb:96 nack pli\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=candidate:1 1 udp 2122260223 3f7e8a9b-1234-4567-89ab-cdef01234567.local 54321 typ host generation 0\r\n\
a=candidate:2 1 tcp 1518280447 192.168.1.15 9 typ host tcptype active generation 0\r\n";

        let (_, answer, _) = build_rtc_and_accept_offer(
            sample_offer,
            &[Ipv4Addr::new(192, 168, 1, 42)],
            50000,
            true,
        )
        .expect("must negotiate H.264 WebRTC answer even with mDNS .local candidates");

        assert!(answer.contains("H264/90000"), "answer must negotiate H264");
        assert!(answer.contains("192.168.1.42"), "answer must include LAN host candidate");
        assert!(answer.contains("a=sendonly"), "answer must reply sendonly for recvonly offer");
    }

    #[tokio::test]
    async fn full_ice_dtls_srtp_h264_roundtrip_over_real_udp() {
        use str0m::media::Direction;

        // Bind two real local UDP sockets (client + server)
        let client_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_udp.local_addr().unwrap();
        let server_addr = server_udp.local_addr().unwrap();

        // Client (simulating mobile browser): Full ICE, offers recvonly H.264
        let mut client = Rtc::builder()
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        client.add_local_candidate(Candidate::host(client_addr, "udp").unwrap());
        let mut api = client.sdp_api();
        let _mid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = api.apply().expect("offer created");
        let offer_sdp = offer.to_sdp_string();

        // Server: uses our exact production `build_rtc_and_accept_offer`
        let (mut server, answer_sdp, _) = build_rtc_and_accept_offer(
            &offer_sdp,
            &[Ipv4Addr::LOCALHOST],
            server_addr.port(),
            true,
        )
        .expect("server accepts offer");

        let answer = str0m::change::SdpAnswer::from_sdp_string(&answer_sdp).unwrap();
        client.sdp_api().accept_answer(pending, answer).unwrap();

        let mut client_connected = false;
        let mut server_connected = false;
        let mut s_buf = vec![0u8; 64 * 1024];
        let mut c_buf = vec![0u8; 64 * 1024];
        let deadline = Instant::now() + Duration::from_secs(5);

        while !(client_connected && server_connected) && Instant::now() < deadline {
            // Drain server outputs -> UDP
            loop {
                match server.poll_output().expect("server poll") {
                    Output::Timeout(_) => break,
                    Output::Transmit(tx) => {
                        server_udp.send_to(&tx.contents, tx.destination).await.unwrap();
                    }
                    Output::Event(Event::Connected) => {
                        server_connected = true;
                    }
                    _ => {}
                }
            }
            // Drain client outputs -> UDP
            loop {
                match client.poll_output().expect("client poll") {
                    Output::Timeout(_) => break,
                    Output::Transmit(tx) => {
                        client_udp.send_to(&tx.contents, tx.destination).await.unwrap();
                    }
                    Output::Event(Event::Connected) => {
                        client_connected = true;
                    }
                    _ => {}
                }
            }
            if client_connected && server_connected {
                break;
            }

            // Deliver any pending UDP packets to both peers
            let tick = tokio::time::sleep(Duration::from_millis(15));
            tokio::pin!(tick);
            tokio::select! {
                Ok((n, src)) = server_udp.recv_from(&mut s_buf) => {
                    let pkt = Receive::new(Protocol::Udp, src, server_addr, &s_buf[..n]).unwrap();
                    server.handle_input(Input::Receive(Instant::now(), pkt)).unwrap();
                }
                Ok((n, src)) = client_udp.recv_from(&mut c_buf) => {
                    let pkt = Receive::new(Protocol::Udp, src, client_addr, &c_buf[..n]).unwrap();
                    client.handle_input(Input::Receive(Instant::now(), pkt)).unwrap();
                }
                _ = &mut tick => {
                    let now = Instant::now();
                    server.handle_input(Input::Timeout(now)).unwrap();
                    client.handle_input(Input::Timeout(now)).unwrap();
                }
            }
        }

        assert!(server_connected, "server WebRTC ICE+DTLS failed to connect");
        assert!(client_connected, "client WebRTC ICE+DTLS failed to connect");
    }

    #[test]
    fn opus_fmtp_enforces_stereo_without_substring_collision() {
        let sdp_sprop_only =
            "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;sprop-stereo=1\r\n";
        let fixed = ensure_opus_stereo_fmtp(sdp_sprop_only);
        let fmtp_line = fixed
            .lines()
            .find(|l| l.starts_with("a=fmtp:111 "))
            .expect("fmtp line");
        let params: Vec<&str> = fmtp_line
            .trim_start_matches("a=fmtp:111 ")
            .split(';')
            .collect();
        assert!(params.contains(&"stereo=1"), "must add stereo=1 even when sprop-stereo=1 exists: {fmtp_line}");
        assert!(params.contains(&"sprop-stereo=1"));

        let sdp_stereo_zero =
            "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 stereo=0;useinbandfec=1\r\n";
        let fixed2 = ensure_opus_stereo_fmtp(sdp_stereo_zero);
        assert!(!fixed2.contains("stereo=0"), "must replace stereo=0: {fixed2}");
        assert!(fixed2.contains("stereo=1") && fixed2.contains("sprop-stereo=1"));
    }

    async fn connect_test_webrtc_peer(
        with_audio: bool,
    ) -> (
        Arc<Hub>,
        crate::server::hub::ViewerGuard,
        Rtc,
        UdpSocket,
        SocketAddr,
        Option<Mid>,
        WebRtcSession,
        String,
    ) {
        use crate::capture::CaptureTarget;
        use crate::encode::PipelineConfig;
        use crate::protocol::MonitorInfo;
        use crate::server::hub::HubConfig;
        use str0m::media::Direction;

        let hub = Hub::new(HubConfig {
            max_clients: 2,
            initial_config: PipelineConfig {
                max_width: 1280,
                max_height: 720,
                quality: 75,
                max_fps: 60,
            },
            initial_target: CaptureTarget::Monitor(0),
            initial_monitors: vec![MonitorInfo {
                id: 0,
                name: "Primary".into(),
                width: 1920,
                height: 1080,
                is_primary: true,
                rect: None,
            }],
            webrtc_enabled: true,
            audio_enabled: true,
            audio_config: crate::audio::AudioConfig::default(),
            candidate_ips: vec![Ipv4Addr::LOCALHOST],
            control_available: false,
        });
        let guard = hub
            .try_acquire_viewer(IpAddr::V4(Ipv4Addr::LOCALHOST), "Test".into())
            .unwrap();
        if with_audio {
            guard.set_audio(true).unwrap();
        }

        let client_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_udp.local_addr().unwrap();

        let mut builder = Rtc::builder().clear_codecs().enable_h264(true);
        if with_audio {
            builder = builder.enable_opus(true, false);
        }
        let mut client = builder.build(Instant::now());
        client.add_local_candidate(Candidate::host(client_addr, "udp").unwrap());
        let mut api = client.sdp_api();
        let _video_mid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let audio_mid = if with_audio {
            Some(api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None))
        } else {
            None
        };
        let (offer, pending) = api.apply().unwrap();

        let (answer_sdp, session) =
            start_webrtc_session(&offer.to_sdp_string(), Arc::clone(&hub), guard.handle())
                .await
                .unwrap();
        let answer = str0m::change::SdpAnswer::from_sdp_string(&answer_sdp).unwrap();
        client.sdp_api().accept_answer(pending, answer).unwrap();

        let mut c_buf = vec![0u8; 64 * 1024];
        let mut connected = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !connected && Instant::now() < deadline {
            loop {
                match client.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(tx) => {
                        client_udp.send_to(&tx.contents, tx.destination).await.unwrap();
                    }
                    Output::Event(Event::Connected) => connected = true,
                    _ => {}
                }
            }
            if connected {
                break;
            }
            let tick = tokio::time::sleep(Duration::from_millis(5));
            tokio::pin!(tick);
            tokio::select! {
                Ok((n, src)) = client_udp.recv_from(&mut c_buf) => {
                    let pkt = Receive::new(Protocol::Udp, src, client_addr, &c_buf[..n]).unwrap();
                    client.handle_input(Input::Receive(Instant::now(), pkt)).unwrap();
                }
                _ = &mut tick => {
                    client.handle_input(Input::Timeout(Instant::now())).unwrap();
                }
            }
        }
        assert!(connected, "WebRTC test client failed to connect");

        (hub, guard, client, client_udp, client_addr, audio_mid, session, answer_sdp)
    }

    #[tokio::test]
    async fn webrtc_loop_delivers_60fps_without_timer_stalls_or_drops() {
        use crate::encode::H264Frame;

        // Real NVENC/SW encoded Annex-B IDR + P-frame fixtures
        #[cfg(windows)]
        let (idr_bytes, p_bytes): (Arc<[u8]>, Arc<[u8]>) = {
            use crate::encode::h264_mf::MfH264Encoder;
            let mut enc = MfH264Encoder::new(320, 180, 60, 1_500_000).unwrap();
            let mut bgra = vec![0u8; 320 * 180 * 4];
            let mut out = Vec::new();
            let mut idr = None;
            let mut p = None;
            for i in 0..10u8 {
                for (j, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    px[0] = ((j % 251) as u8).wrapping_add(i.wrapping_mul(23));
                    px[1] = 100;
                    px[2] = 180;
                    px[3] = 255;
                }
                if let Some(u) = enc.encode_bgra(&bgra, i == 0, &mut out).unwrap() {
                    if u.is_keyframe && idr.is_none() {
                        idr = Some(Arc::<[u8]>::from(out.as_slice()));
                    } else if !u.is_keyframe && p.is_none() {
                        p = Some(Arc::<[u8]>::from(out.as_slice()));
                    }
                }
                if idr.is_some() && p.is_some() {
                    break;
                }
            }
            (idr.expect("idr"), p.expect("p-frame"))
        };

        let (hub, _guard, mut client, client_udp, client_addr, _, _session, _) =
            connect_test_webrtc_peer(false).await;
        let mut c_buf = vec![0u8; 64 * 1024];

        // Publish 25 frames spaced ~16.67ms apart (60 fps) from a background OS thread
        // so Windows timer granularity doesn't distort producer cadence.
        let hub_prod = Arc::clone(&hub);
        let sent_times = Arc::new(std::sync::Mutex::new(Vec::<Instant>::new()));
        let sent_times_prod = Arc::clone(&sent_times);
        let prod = std::thread::spawn(move || {
            let start = Instant::now();
            for i in 0..25u32 {
                let target = start + Duration::from_nanos(u64::from(i) * 16_666_667);
                while Instant::now() < target {
                    std::hint::spin_loop();
                }
                let now = Instant::now();
                sent_times_prod.lock().unwrap().push(now);
                let frame = Arc::new(H264Frame {
                    width: 320,
                    height: 180,
                    is_keyframe: i == 0,
                    captured_at: now,
                    annex_b: if i == 0 {
                        Arc::clone(&idr_bytes)
                    } else {
                        Arc::clone(&p_bytes)
                    },
                });
                hub_prod.publish_h264_frame(frame, 60.0);
            }
        });

        let mut recv_times: Vec<Instant> = Vec::new();
        let recv_deadline = Instant::now() + Duration::from_millis(1200);
        while recv_times.len() < 25 && Instant::now() < recv_deadline {
            let next_t = loop {
                match client.poll_output().unwrap() {
                    Output::Timeout(t) => break t,
                    Output::Transmit(tx) => {
                        client_udp.send_to(&tx.contents, tx.destination).await.unwrap();
                    }
                    Output::Event(Event::MediaData(_)) => {
                        recv_times.push(Instant::now());
                    }
                    _ => {}
                }
            };
            let wait = next_t
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10));
            let tick = tokio::time::sleep(wait.max(Duration::from_millis(1)));
            tokio::pin!(tick);
            tokio::select! {
                Ok((n, src)) = client_udp.recv_from(&mut c_buf) => {
                    let pkt = Receive::new(Protocol::Udp, src, client_addr, &c_buf[..n]).unwrap();
                    client.handle_input(Input::Receive(Instant::now(), pkt)).unwrap();
                }
                _ = &mut tick => {
                    client.handle_input(Input::Timeout(Instant::now())).unwrap();
                }
            }
        }
        prod.join().unwrap();

        let sent = sent_times.lock().unwrap();
        let mut latencies_ms: Vec<f64> = Vec::new();
        for (s, r) in sent.iter().zip(recv_times.iter()) {
            latencies_ms.push(r.saturating_duration_since(*s).as_secs_f64() * 1000.0);
        }
        let mut gaps_ms: Vec<f64> = Vec::new();
        for w in recv_times.windows(2) {
            gaps_ms.push(w[1].saturating_duration_since(w[0]).as_secs_f64() * 1000.0);
        }
        let max_lat = latencies_ms.iter().copied().fold(0.0f64, f64::max);
        let avg_lat = if latencies_ms.is_empty() {
            0.0
        } else {
            latencies_ms.iter().sum::<f64>() / latencies_ms.len() as f64
        };
        let min_gap = gaps_ms.iter().copied().fold(f64::INFINITY, f64::min);
        let max_gap = gaps_ms.iter().copied().fold(0.0f64, f64::max);
        assert_eq!(recv_times.len(), 25, "must deliver all 25 frames without drops");
        assert!(
            max_lat < 5.0,
            "local WebRTC transmit latency too high (timer stall): max={max_lat:.2}ms, avg={avg_lat:.2}ms"
        );
        assert!(
            max_gap < 22.0 && min_gap > 10.0,
            "local WebRTC frame cadence too jerky (bursting): min_gap={min_gap:.2}ms, max_gap={max_gap:.2}ms"
        );
    }

    #[tokio::test]
    async fn webrtc_dual_track_negotiates_stereo_opus_and_delivers_audio_packets() {
        use crate::audio::INTERLEAVED_FRAME_LEN;
        use crate::audio::opus::OpusFrameEncoder;

        let (hub, _guard, mut client, client_udp, client_addr, audio_mid, _session, answer_sdp) =
            connect_test_webrtc_peer(true).await;
        let audio_mid = audio_mid.expect("audio mid negotiated");
        let mut c_buf = vec![0u8; 64 * 1024];

        assert!(answer_sdp.contains("opus/48000"), "answer must negotiate Opus");
        assert!(answer_sdp.contains("stereo=1"), "answer must advertise stereo Opus");

        // Publish 3 real Opus packets into Hub and assert client receives audio MediaData.
        let mut enc = OpusFrameEncoder::new(96).unwrap();
        let tone = vec![0.3f32; INTERLEAVED_FRAME_LEN];
        for _ in 0..3 {
            enc.push_samples(&tone, Instant::now(), |pkt| {
                hub.publish_opus_packet(Arc::new(pkt));
            })
            .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let mut audio_packets_received = 0usize;
        let recv_deadline = Instant::now() + Duration::from_secs(2);
        while audio_packets_received < 3 && Instant::now() < recv_deadline {
            let next_t = loop {
                match client.poll_output().unwrap() {
                    Output::Timeout(t) => break t,
                    Output::Transmit(tx) => {
                        client_udp.send_to(&tx.contents, tx.destination).await.unwrap();
                    }
                    Output::Event(Event::MediaData(data)) if data.mid == audio_mid => {
                        assert!(!data.data.is_empty());
                        audio_packets_received += 1;
                    }
                    _ => {}
                }
            };
            let wait = next_t
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10));
            let tick = tokio::time::sleep(wait.max(Duration::from_millis(1)));
            tokio::pin!(tick);
            tokio::select! {
                Ok((n, src)) = client_udp.recv_from(&mut c_buf) => {
                    let pkt = Receive::new(Protocol::Udp, src, client_addr, &c_buf[..n]).unwrap();
                    client.handle_input(Input::Receive(Instant::now(), pkt)).unwrap();
                }
                _ = &mut tick => {
                    client.handle_input(Input::Timeout(Instant::now())).unwrap();
                }
            }
        }

        assert_eq!(audio_packets_received, 3, "must deliver all 3 Opus audio packets over WebRTC");
    }
}
