use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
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

    let (mut rtc, answer_sdp, primary_local_addr) =
        build_rtc_and_accept_offer(offer_sdp, &hub.candidate_ips(), local_port)?;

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

fn build_rtc_and_accept_offer(
    offer_sdp: &str,
    candidate_ips: &[Ipv4Addr],
    local_port: u16,
) -> Result<(Rtc, String, SocketAddr)> {
    let mut rtc = Rtc::builder()
        .clear_codecs()
        .enable_h264(true)
        .build(Instant::now());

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

    Ok((rtc, answer.to_sdp_string(), primary_addr))
}

struct SessionState {
    video_mid: Option<Mid>,
    video_pt: Option<Pt>,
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
    let mut shutdown_rx = hub.subscribe_shutdown();
    let mut recv_buf = vec![0u8; 64 * 1024];

    let mut state = SessionState {
        video_mid: None,
        video_pt: None,
        connected: false,
        ever_connected: false,
        need_keyframe: true,
        disconnected: false,
    };
    let stream_origin = Instant::now();

    // Initial drain (processes MediaAdded from accept_offer).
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

        let sleep_dur = next_timeout.saturating_duration_since(Instant::now());
        let timer = tokio::time::sleep(sleep_dur.max(Duration::from_millis(1)));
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
                                let now = Instant::now();
                                let elapsed_us = frame
                                    .captured_at
                                    .saturating_duration_since(stream_origin)
                                    .as_micros() as u64;
                                let rtp_ticks = elapsed_us.saturating_mul(90) / 1000;
                                let mtime = MediaTime::from_90khz(rtp_ticks);
                                if let Err(err) = writer.write(pt, now, mtime, frame.annex_b.to_vec()) {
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
    loop {
        match rtc.poll_output().context("str0m poll_output failed")? {
            Output::Timeout(instant) => return Ok(instant),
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
                    if media.kind == MediaKind::Video {
                        state.video_mid = Some(media.mid);
                        debug!(mid = ?media.mid, dir = ?media.direction, "WebRTC video track negotiated");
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
        let (mut server, answer_sdp, _) =
            build_rtc_and_accept_offer(&offer_sdp, &[Ipv4Addr::LOCALHOST], server_addr.port())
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
}
