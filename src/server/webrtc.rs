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
        run_webrtc_loop(&mut rtc, udp, primary_local_addr, hub, viewer).await;
    });

    Ok((answer_sdp, WebRtcSession { task }))
}

fn build_rtc_and_accept_offer(
    offer_sdp: &str,
    candidate_ips: &[Ipv4Addr],
    local_port: u16,
) -> Result<(Rtc, String, SocketAddr)> {
    let mut rtc = Rtc::builder()
        .set_ice_lite(true)
        .clear_codecs()
        .enable_h264(true)
        .build();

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

    let offer = SdpOffer::from_sdp_string(offer_sdp).context("invalid WebRTC SDP offer")?;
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
    need_keyframe: bool,
    disconnected: bool,
}

async fn run_webrtc_loop(
    rtc: &mut Rtc,
    udp: UdpSocket,
    local_addr: SocketAddr,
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
                        match Receive::new(Protocol::Udp, src_addr, local_addr, &recv_buf[..len]) {
                            Ok(packet) => {
                                if let Err(err) = rtc.handle_input(Input::Receive(now, packet)) {
                                    debug!("WebRTC input error: {err}");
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
                                    .find(|p| p.spec().codec == Codec::H264)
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
                    debug!("WebRTC timeout handling failed: {err}");
                    break;
                }
            }
        }

        match drain_outputs(rtc, &udp, &hub, &mut state).await {
            Ok(t) => next_timeout = t,
            Err(err) => {
                debug!("WebRTC output drain ended: {err}");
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
                    state.need_keyframe = true;
                    hub.request_keyframe();
                    info!("WebRTC ICE/DTLS connected (streaming H.264)");
                }
                Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                    state.connected = false;
                    state.disconnected = true;
                    debug!("WebRTC ICE disconnected");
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
    fn sdp_offer_negotiates_h264_ice_lite_answer() {
        // Minimal browser-style recvonly H.264 SDP offer.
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
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n";

        let (_, answer, _) = build_rtc_and_accept_offer(
            sample_offer,
            &[Ipv4Addr::new(192, 168, 1, 42)],
            50000,
        )
        .expect("must negotiate H.264 WebRTC answer");

        assert!(answer.contains("a=ice-lite"), "answer must advertise ice-lite");
        assert!(answer.contains("H264/90000"), "answer must negotiate H264");
        assert!(answer.contains("192.168.1.42"), "answer must include LAN host candidate");
        assert!(answer.contains("a=sendonly"), "answer must reply sendonly for recvonly offer");
    }
}
