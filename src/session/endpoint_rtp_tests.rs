use super::*;

fn yealink_sdp(pt: u8, direction: &str, key: &str) -> String {
    format!(
        "v=0\r\no=- 20115 20117 IN IP4 10.75.0.122\r\ns=SDP data\r\n\
         c=IN IP4 10.75.0.122\r\nt=0 0\r\nm=audio 12670 RTP/SAVP {pt} 9 0 101\r\n\
         a=rtpmap:{pt} opus/48000/2\r\n\
         a=fmtp:{pt} sprop-maxcapturerate=16000; maxaveragebitrate=20000; maxplaybackrate=48000; useylrtx=1; useinbandfec=1\r\n\
         a=rtpmap:9 G722/8000\r\na=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:101 telephone-event/8000\r\na=ptime:20\r\n\
         a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{key}\r\na={direction}\r\n"
    )
}

async fn yealink_answered_endpoint(key: &str) -> RtpEndpoint {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 40000, 40100)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = mpsc::channel(16);
    let mut opus = sdp::CODEC_OPUS;
    opus.fmtp = Some(std::borrow::Cow::Owned(
        sdp::OpusProfile {
            bitrate: 30_000,
            ..sdp::OpusProfile::advertised_default()
        }
        .fmtp(),
    ));
    let (mut endpoint, offer) = RtpEndpoint::create_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        pair,
        "127.0.0.1".parse().unwrap(),
        &[opus, sdp::CODEC_TELEPHONE_EVENT],
        RtpMediaSecurity::Srtp,
        tx,
    )
    .unwrap();
    assert!(!offer.contains("useylrtx"));
    endpoint
        .accept_answer(&yealink_sdp(111, "sendrecv", key).replace("111 9 0 101", "111 101"))
        .unwrap();
    endpoint
}

#[tokio::test]
async fn reinvite_answer_advertises_local_opus_capabilities() {
    let key = base64_encode(&[7; 30]);
    let mut ep = yealink_answered_endpoint(&key).await;
    let local_profile = ep.opus_receive_profile;
    for direction in ["sendonly", "sendrecv", "sendonly", "sendrecv"] {
        let offer = yealink_sdp(107, direction, &key)
            .replace("0 101", "0 105")
            .replace("rtpmap:101", "rtpmap:105");
        let answer = ep.update_remote_sdp(&offer).unwrap();
        assert!(
            !answer.contains("useylrtx"),
            "must not enable an unsupported vendor mode: {answer}"
        );
        let parsed = sdp::parse_sdp(&answer);
        assert_eq!(parsed.opus_profile, Some(local_profile));
        assert_eq!(parsed.codecs[0].pt, 107);
        assert_eq!(ep.send_codec.as_ref().unwrap().pt, 107);
        assert_eq!(ep.telephone_event_pt, Some(105));
        assert_eq!(parsed.telephone_event_pt, Some(105));
        assert_eq!(ep.telephone_event_clock_rate, 8000);
        assert_eq!(
            sdp::OpusProfile::from_codec(ep.send_codec.as_ref().unwrap()).bitrate,
            20_000
        );
    }
}

#[tokio::test]
async fn reinvite_remapped_opus_restores_bidirectional_srtp_and_rejects_replay() {
    use crate::media::codec::{AudioDecoder, AudioEncoder, OpusDecoder, OpusEncoder};
    let key = base64_encode(&[7; 30]);
    let mut ep = yealink_answered_endpoint(&key).await;
    let tx_key = ep.srtp_tx_key_b64.clone().unwrap();
    let mut phone_tx = SrtpContext::from_sdes_key(&key).unwrap();
    let mut phone_rx = SrtpContext::from_sdes_key(&tx_key).unwrap();
    let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let source = phone.local_addr().unwrap();
    let mut encoder = OpusEncoder::new().unwrap();
    let mut payload = Vec::new();
    encoder.encode(&vec![1000; 960], &mut payload).unwrap();
    let first = phone_tx
        .protect(&RtpHeader::build(111, 65535, 0, 42, false, &payload))
        .unwrap();
    assert!(ep.handle_rtp(&first, source).is_some());
    ep.update_remote_sdp(&yealink_sdp(107, "sendonly", &key))
        .unwrap();
    ep.update_remote_sdp(&yealink_sdp(107, "sendrecv", &key))
        .unwrap();
    assert!(
        ep.handle_rtp(&first, source).is_none(),
        "unchanged SDES key must retain replay history"
    );
    let source_id = EndpointId::new_v4();
    let mut decoder = OpusDecoder::new().unwrap();
    let mut pcm = Vec::new();
    for sequence in 0..100u16 {
        let timestamp = u32::from(sequence + 1) * 960;
        let protected = phone_tx
            .protect(&RtpHeader::build(
                107, sequence, timestamp, 42, false, &payload,
            ))
            .unwrap();
        let inbound = ep
            .handle_rtp(&protected, source)
            .expect("resumed uplink must accept the negotiated payload type");
        assert!(
            ep.handle_rtp(&protected, source).is_none(),
            "a resumed SRTP packet cannot be replayed"
        );
        decoder.decode(&inbound.payload, &mut pcm).unwrap();
        assert_eq!(pcm.len(), 960);
        let packet = RoutedRtpPacket {
            source_endpoint_id: source_id,
            payload_type: ep.send_codec.as_ref().unwrap().pt,
            sequence_number: sequence,
            timestamp,
            ssrc: 123,
            marker: false,
            payload: payload.clone(),
        };
        ep.write_rtp(&packet, &Metrics::new())
            .await
            .unwrap()
            .unwrap();
        let mut buffer = [0; 2048];
        let (length, _) =
            tokio::time::timeout(Duration::from_secs(1), phone.recv_from(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        let clear = phone_rx.unprotect(&buffer[..length]).unwrap();
        let header = RtpHeader::parse(&clear).unwrap();
        assert_eq!(
            header.payload_type, 107,
            "downlink must use the new remote receive mapping"
        );
        decoder.decode(header.payload(&clear), &mut pcm).unwrap();
        assert_eq!(pcm.len(), 960);
    }
    assert_eq!(ep.stats.inbound_packets, 101);
    assert_eq!(ep.rtcp_stats.cumulative_lost(), 0);
}

#[tokio::test]
async fn reinvite_rejects_removed_encoding_without_mutating_media() {
    let key = base64_encode(&[7; 30]);
    let mut ep = yealink_answered_endpoint(&key).await;
    let codec = ep.send_codec.clone();
    let address = ep.remote_rtp_addr;
    let direction = ep.config.direction;
    let offer = yealink_sdp(107, "inactive", &key);
    for invalid in [
        offer.replace("107 9 0 101", "9 0 101"),
        offer.replace("useylrtx=1", "minptime=40"),
        offer
            .replace("0 101", "0 111")
            .replace("rtpmap:101", "rtpmap:111"),
    ] {
        assert!(ep.update_remote_sdp(&invalid).is_err());
        assert_eq!(ep.send_codec, codec);
        assert_eq!(ep.remote_rtp_addr, address);
        assert_eq!(ep.config.direction, direction);
    }
}

// ── is_rtcp_mux_packet tests ────────────────────────────────────

#[test]
fn test_rtcp_mux_detects_sr() {
    // Sender Report: PT = 200 (0xC8)
    let pkt = [0x80, 200u8, 0x00, 0x06];
    assert!(RtpEndpoint::is_rtcp_mux_packet(&pkt));
}

#[test]
fn test_rtcp_mux_detects_rr() {
    // Receiver Report: PT = 201 (0xC9)
    let pkt = [0x80, 201u8, 0x00, 0x01];
    assert!(RtpEndpoint::is_rtcp_mux_packet(&pkt));
}

#[test]
fn test_rtcp_mux_detects_sdes() {
    let pkt = [0x80, 202u8, 0x00, 0x02];
    assert!(RtpEndpoint::is_rtcp_mux_packet(&pkt));
}

#[test]
fn test_rtcp_mux_detects_bye() {
    let pkt = [0x80, 203u8, 0x00, 0x01];
    assert!(RtpEndpoint::is_rtcp_mux_packet(&pkt));
}

#[test]
fn test_rtcp_mux_detects_app() {
    let pkt = [0x80, 204u8, 0x00, 0x03];
    assert!(RtpEndpoint::is_rtcp_mux_packet(&pkt));
}

#[test]
fn test_rtcp_mux_rejects_extended_types() {
    // Extended RTCP types (205-213) are excluded from demux to avoid collision
    // with RTP packets that have marker bit set + PT 77-85.
    // These are handled by the RTCP parser after initial classification.
    for pt in 205..=213u8 {
        let pkt = [0x80, pt, 0x00, 0x01];
        assert!(
            !RtpEndpoint::is_rtcp_mux_packet(&pkt),
            "PT {pt} should NOT be detected as RTCP in demux (extended range excluded)"
        );
    }
}

#[test]
fn test_rtcp_mux_rejects_rtp_pcmu() {
    // RTP PCMU: PT = 0, with marker bit clear → byte 1 = 0x00
    let pkt = [0x80, 0x00, 0x00, 0x01];
    assert!(!RtpEndpoint::is_rtcp_mux_packet(&pkt));
}

#[test]
fn test_rtcp_mux_rejects_rtp_pcmu_with_marker() {
    // RTP PCMU with marker bit set: byte 1 = 0x80 | 0 = 0x80 (128)
    let pkt = [0x80, 0x80, 0x00, 0x01];
    assert!(!RtpEndpoint::is_rtcp_mux_packet(&pkt));
}

#[test]
fn test_rtcp_mux_rejects_rtp_opus_111() {
    // RTP Opus PT=111: byte 1 = 111 (0x6F), no marker
    let pkt = [0x80, 111, 0x00, 0x01];
    assert!(!RtpEndpoint::is_rtcp_mux_packet(&pkt));
}

#[test]
fn test_rtcp_mux_rejects_rtp_opus_111_marker() {
    // RTP Opus PT=111 with marker: byte 1 = 0x80 | 111 = 0xEF (239)
    let pkt = [0x80, 0xEF, 0x00, 0x01];
    assert!(!RtpEndpoint::is_rtcp_mux_packet(&pkt));
}

#[test]
fn test_rtcp_mux_rejects_rtp_g722() {
    // RTP G.722: PT = 9
    let pkt = [0x80, 9, 0x00, 0x01];
    assert!(!RtpEndpoint::is_rtcp_mux_packet(&pkt));
}

#[test]
fn test_rtcp_mux_rejects_too_short() {
    assert!(!RtpEndpoint::is_rtcp_mux_packet(&[]));
    assert!(!RtpEndpoint::is_rtcp_mux_packet(&[0x80]));
}

#[test]
fn test_rtcp_mux_boundary_values() {
    // 199 should NOT match (just below RTCP range)
    assert!(!RtpEndpoint::is_rtcp_mux_packet(&[0x80, 199]));
    // 200 should match (first RTCP PT — SR)
    assert!(RtpEndpoint::is_rtcp_mux_packet(&[0x80, 200]));
    // 204 should match (last safe RTCP PT — APP)
    assert!(RtpEndpoint::is_rtcp_mux_packet(&[0x80, 204]));
    // 205 should NOT match (excluded to avoid marker-bit collision)
    assert!(!RtpEndpoint::is_rtcp_mux_packet(&[0x80, 205]));
}

// ── rtcp_mux address negotiation tests ──────────────────────────

fn make_sdp_with_mux(port: u16, rtcp_mux: bool) -> String {
    let mut sdp = format!(
        "v=0\r\n\
         o=- 123 1 IN IP4 10.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 10.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP 0 101\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:101 telephone-event/8000\r\n\
         a=sendrecv\r\n"
    );
    if rtcp_mux {
        sdp.push_str("a=rtcp-mux\r\n");
    }
    sdp
}

#[tokio::test]
async fn test_from_offer_with_rtcp_mux_sets_same_port() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51000, 51100)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);

    let sdp = make_sdp_with_mux(20000, true);
    let (ep, answer) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        &sdp,
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .unwrap();

    assert!(ep.rtcp_mux);
    assert!(sdp::parse_sdp(&answer).rtcp_mux);
    assert_eq!(
        ep.remote_rtp_addr.unwrap().port(),
        ep.remote_rtcp_addr.unwrap().port(),
        "with rtcp-mux, RTCP addr should equal RTP addr"
    );
    assert_eq!(ep.remote_rtcp_addr.unwrap().port(), 20000);
}

#[tokio::test]
async fn test_from_offer_without_rtcp_mux_uses_port_plus_one() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51100, 51200)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);

    let sdp = make_sdp_with_mux(20000, false);
    let (ep, answer) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        &sdp,
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .unwrap();

    assert!(!ep.rtcp_mux);
    assert!(!sdp::parse_sdp(&answer).rtcp_mux);
    assert_eq!(ep.remote_rtp_addr.unwrap().port(), 20000);
    assert_eq!(
        ep.remote_rtcp_addr.unwrap().port(),
        20001,
        "without rtcp-mux, RTCP port should be RTP port + 1"
    );
}

#[tokio::test]
async fn reinvite_answer_negotiates_rtcp_mux_from_each_offer() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51300, 51400)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let (mut endpoint, _) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        &make_sdp_with_mux(20000, true),
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .unwrap();

    for mux in [false, true, false] {
        let answer = endpoint
            .update_remote_sdp(&make_sdp_with_mux(21000, mux))
            .unwrap();
        assert_eq!(sdp::parse_sdp(&answer).rtcp_mux, mux);
        assert_eq!(endpoint.rtcp_mux, mux);
        assert_eq!(
            endpoint.remote_rtcp_addr.unwrap().port(),
            if mux { 21000 } else { 21001 }
        );
    }
}

#[tokio::test]
async fn test_from_offer_and_reinvite_prefer_secure_audio_after_plain_audio() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 61200, 61300)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let offer = "v=0\r\n\
        o=- 123 1 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 30002 RTP/AVP 0 101\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        m=audio 30000 RTP/SAVP 9 101\r\n\
        a=rtpmap:9 G722/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n";

    let (mut ep, answer) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        offer,
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .unwrap();
    assert!(ep.has_srtp());
    assert_eq!(ep.remote_rtp_addr.unwrap().port(), 30000);
    assert_eq!(ep.send_codec.as_ref().map(|codec| codec.name), Some("G722"));
    let media_lines: Vec<&str> = answer
        .lines()
        .filter(|line| line.starts_with("m="))
        .collect();
    assert_eq!(media_lines[0], "m=audio 0 RTP/AVP 0 101");
    assert!(media_lines[1].contains(" RTP/SAVP 9 101"));

    let reinvite = offer.replace("30002", "31002").replace("30000", "31000");
    let answer = ep.update_remote_sdp(&reinvite).unwrap();
    assert!(ep.has_srtp());
    assert_eq!(ep.remote_rtp_addr.unwrap().port(), 31000);
    let media_lines: Vec<&str> = answer
        .lines()
        .filter(|line| line.starts_with("m="))
        .collect();
    assert_eq!(media_lines[0], "m=audio 0 RTP/AVP 0 101");
    assert!(media_lines[1].contains(" RTP/SAVP 9 101"));
}

#[tokio::test]
async fn test_from_offer_answer_advertises_selected_codec_first() {
    // Offer lists PCMU first, then G722, then Opus. We select Opus as the
    // highest-quality codec AND must advertise it first in the answer, so the
    // offerer transmits Opus — matching our send_codec and recv_clock_rate.
    // If the answer kept the offer order (PCMU first), the peer would send
    // PCMU while we encode Opus / clock at 48 kHz, breaking audio.
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 53000, 53100)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);

    let sdp = "v=0\r\n\
        o=- 1 1 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 127.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 20000 RTP/AVP 0 9 111 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:9 G722/8000\r\n\
        a=rtpmap:111 opus/48000/2\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n";

    let (ep, answer) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        sdp,
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .unwrap();

    assert_eq!(
        ep.send_codec.as_ref().map(|c| c.name),
        Some("opus"),
        "should select the highest-quality offered codec (Opus)"
    );
    assert_eq!(
        ep.recv_clock_rate, 48000,
        "recv_clock_rate must track the selected codec (Opus)"
    );

    let m_line = answer
        .lines()
        .find(|l| l.starts_with("m=audio"))
        .expect("answer must contain an m=audio line");
    let pts: Vec<&str> = m_line.split_whitespace().skip(3).collect();
    assert_eq!(
        pts.first().copied(),
        Some("111"),
        "answer must advertise Opus (PT 111) first, not the offerer's first-listed PCMU; got: {m_line}"
    );

    // We decode all inbound media as send_codec, so the answer must NOT
    // advertise the other offered audio PTs (0/PCMU, 9/G722) — only the
    // selected codec plus telephone-event.
    assert_eq!(
        pts,
        vec!["111", "101"],
        "answer must advertise only the selected codec + telephone-event; got: {m_line}"
    );

    // telephone-event must keep the offered 8 kHz clock, not be rewritten to
    // 48 kHz just because Opus was selected (RFC 3264 — don't redefine the PT).
    assert!(
        answer.contains("a=rtpmap:101 telephone-event/8000"),
        "telephone-event must keep its offered 8000 clock rate; answer:\n{answer}"
    );
    assert!(
        !answer.contains("telephone-event/48000"),
        "telephone-event must not be rewritten to 48000; answer:\n{answer}"
    );
}

#[tokio::test]
async fn test_from_offer_selects_matching_telephone_event_when_multiple_are_offered() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 41300, 41400)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let offer = "v=0\r\n\
                 o=Telnyx 1 2 IN IP4 127.0.0.1\r\n\
                 s=Telnyx\r\n\
                 c=IN IP4 127.0.0.1\r\n\
                 t=0 0\r\n\
                 m=audio 20000 RTP/AVP 0 9 101 105\r\n\
                 a=rtpmap:0 PCMU/8000\r\n\
                 a=rtpmap:9 G722/8000\r\n\
                 a=rtpmap:101 telephone-event/8000\r\n\
                 a=fmtp:101 0-15\r\n\
                 a=rtpmap:105 telephone-event/16000\r\n\
                 a=fmtp:105 0-15\r\n\
                 a=sendrecv\r\n";

    let (ep, answer) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        offer,
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .unwrap();

    assert_eq!(ep.send_codec.as_ref().map(|codec| codec.name), Some("G722"));
    assert_eq!(ep.telephone_event_pt, Some(101));
    assert_eq!(ep.telephone_event_clock_rate, 8000);
    assert!(
        answer.contains("m=audio 41300 RTP/AVP 9 101"),
        "answer:\n{answer}"
    );
    assert!(answer.contains("a=rtpmap:101 telephone-event/8000"));
    assert!(
        !answer.contains("telephone-event/16000"),
        "answer:\n{answer}"
    );
}

/// Build a minimal plain-RTP offer for the given connection family.
fn family_offer(is_v6: bool, port: u16) -> String {
    let (ver, addr) = if is_v6 {
        ("IP6", "::1")
    } else {
        ("IP4", "127.0.0.1")
    };
    format!(
        "v=0\r\n\
         o=- 1 1 IN {ver} {addr}\r\n\
         s=-\r\n\
         c=IN {ver} {addr}\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP 0 101\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:101 telephone-event/8000\r\n\
         a=sendrecv\r\n"
    )
}

#[tokio::test]
async fn test_update_remote_sdp_rejects_address_family_flip() {
    // A v4-bound RTP endpoint must reject a re-negotiation that flips the
    // remote to IPv6: the socket is bound to one family and we don't migrate,
    // so accepting it would leave us unable to reach the peer. The guard must
    // also run before any state mutation (no half-applied SDP).
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 41500, 41600)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);

    let (mut ep, _answer) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        &family_offer(false, 20000),
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .unwrap();
    assert!(ep.remote_rtp_addr.unwrap().is_ipv4());

    let err = ep
        .update_remote_sdp(&family_offer(true, 20000))
        .unwrap_err();
    assert!(
        err.to_string().contains("address family"),
        "unexpected error: {err}"
    );
    // State unchanged — the rejected v6 SDP must not have been applied.
    assert!(
        ep.remote_rtp_addr.unwrap().is_ipv4(),
        "remote address must still be the original IPv4 after a rejected flip"
    );
}

#[tokio::test]
async fn test_update_remote_sdp_allows_same_family_renegotiation() {
    // Same-family re-negotiation (e.g. a port change) must still work — the
    // guard only blocks v4↔v6 flips.
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 41600, 41700)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);

    let (mut ep, _answer) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        &family_offer(false, 20000),
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .unwrap();

    ep.update_remote_sdp(&family_offer(false, 21000)).unwrap();
    assert_eq!(
        ep.remote_rtp_addr.unwrap().port(),
        21000,
        "same-family re-INVITE should update the remote port"
    );
}

#[tokio::test]
async fn test_accept_answer_rejects_address_family_flip() {
    // The same guard protects accept_answer: a v4-bound offerer must reject a
    // v6 answer rather than half-apply it.
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 41700, 41800)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);

    let (mut ep, _offer) = RtpEndpoint::create_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        pair,
        "127.0.0.1".parse().unwrap(),
        &[sdp::CODEC_PCMU],
        RtpMediaSecurity::PlainRtp,
        tx,
    )
    .unwrap();

    let err = ep.accept_answer(&family_offer(true, 20000)).unwrap_err();
    assert!(
        err.to_string().contains("address family"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn test_from_offer_applies_initial_remote_direction_in_auto_mode() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 41000, 41100)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);

    let sdp = make_sdp_with_mux(20000, true).replace("a=sendrecv", "a=recvonly");
    let (ep, _answer) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        &sdp,
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .unwrap();

    assert_eq!(
        ep.config.direction,
        EndpointDirection::RecvOnly,
        "remote a=recvonly parses directly to RecvOnly (peer-perspective)"
    );
}

#[tokio::test]
async fn test_accept_answer_with_rtcp_mux_updates_addr() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51200, 51300)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);

    let answer = make_sdp_with_mux(30000, true);
    ep.accept_answer(&answer).unwrap();

    assert!(ep.rtcp_mux);
    assert_eq!(ep.remote_rtp_addr.unwrap().port(), 30000);
    assert_eq!(
        ep.remote_rtcp_addr.unwrap().port(),
        30000,
        "accept_answer with rtcp-mux should set RTCP addr = RTP addr"
    );
}

#[tokio::test]
async fn test_bump_outbound_ssrc_resets_srtp_tx_roc() {
    // Regression for post-hold one-way audio. On unhold the outbound SSRC is
    // rotated via bump_outbound_ssrc(); the peer re-initialises its per-SSRC
    // ROC at 0 for the new SSRC, so our SRTP TX ROC must reset too. Without
    // the reset, a stale highest_seq in the upper half (> 0x8000) plus the
    // post-bump low sequence number spuriously bumps TX ROC to 1. The auth
    // tag covers the ROC, so a fresh receiver (ROC 0) rejects every packet —
    // the just-unheld peer hears nothing while still being heard.
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 52100, 52200)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);

    let key_material: [u8; 30] = [
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F,
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D, 0x1E,
    ];
    let key = base64_encode(&key_material);
    ep.srtp_tx = Some(SrtpContext::from_sdes_key(&key).unwrap());

    // Drive the TX context's highest_seq into the upper half (> 0x8000) — the
    // state a hold's worth of outbound (hold music) leaves behind.
    let high =
        crate::media::rtp::RtpHeader::build(0, 0xFFF0, 1600, 0x1111_1111, false, &[0x11; 160]);
    ep.srtp_tx.as_mut().unwrap().protect(&high).unwrap();

    // Unhold: rotate the outbound SSRC.
    ep.bump_outbound_ssrc();

    // Next outbound packet rides the new SSRC with a fresh low sequence.
    let low = crate::media::rtp::RtpHeader::build(0, 0x0001, 160, ep.our_ssrc, false, &[0xAA; 160]);
    let encrypted = ep.srtp_tx.as_mut().unwrap().protect(&low).unwrap();

    // A brand-new receiver (ROC 0, as the peer derives for the new SSRC) must
    // authenticate + decrypt. Fails if TX ROC was left/bumped to 1.
    let mut fresh_rx = SrtpContext::from_sdes_key(&key).unwrap();
    let decrypted = fresh_rx
        .unprotect(&encrypted)
        .expect("fresh receiver must decrypt post-bump packet (TX ROC must reset to 0)");
    assert_eq!(decrypted, low);
}

#[tokio::test]
async fn test_accept_answer_without_rtcp_mux_uses_port_plus_one() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51300, 51400)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);

    let answer = make_sdp_with_mux(30000, false);
    ep.accept_answer(&answer).unwrap();

    assert!(!ep.rtcp_mux);
    assert_eq!(ep.remote_rtcp_addr.unwrap().port(), 30001);
}

#[tokio::test]
async fn test_accept_answer_applies_initial_remote_direction_in_auto_mode() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 41100, 41200)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let codecs = vec![
        crate::media::sdp::CODEC_PCMU,
        crate::media::sdp::CODEC_TELEPHONE_EVENT,
    ];

    let (mut ep, _offer) = RtpEndpoint::create_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        pair,
        "127.0.0.1".parse().unwrap(),
        &codecs,
        RtpMediaSecurity::PlainRtp,
        tx,
    )
    .unwrap();

    let answer = make_sdp_with_mux(30000, true).replace("a=sendrecv", "a=sendonly");
    ep.accept_answer(&answer).unwrap();

    assert_eq!(
        ep.config.direction,
        EndpointDirection::SendOnly,
        "remote a=sendonly parses directly to SendOnly (peer-perspective)"
    );
}

#[tokio::test]
async fn test_update_remote_sdp_updates_addr_with_rtcp_mux() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51400, 51500)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);

    // First set an initial address via accept_answer
    let initial = make_sdp_with_mux(30000, true);
    ep.accept_answer(&initial).unwrap();
    assert_eq!(ep.remote_rtp_addr.unwrap().port(), 30000);

    // Re-INVITE with a different port — update_remote_sdp should pick it up
    let reinvite = make_sdp_with_mux(40000, true);
    ep.update_remote_sdp(&reinvite).unwrap();

    assert_eq!(ep.remote_rtp_addr.unwrap().port(), 40000);
    assert_eq!(ep.remote_rtcp_addr.unwrap().port(), 40000);
}

#[tokio::test]
async fn test_update_remote_sdp_preserves_codecs() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51500, 51600)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);

    // Seed the offered codec set so accept_answer's intersect-with-offer logic
    // actually populates self.codecs (it would otherwise reject everything).
    ep.codecs = vec![
        crate::media::sdp::CODEC_PCMU,
        crate::media::sdp::CODEC_TELEPHONE_EVENT,
    ];

    // Initial answer: PCMU only
    let initial = make_sdp_with_mux(30000, true);
    ep.accept_answer(&initial).unwrap();
    let codecs_before = ep.codecs.clone();
    let send_codec_before = ep.send_codec.clone();
    assert!(
        !codecs_before.is_empty(),
        "initial accept_answer should populate codecs"
    );

    // Re-INVITE with a different codec list (PCMA added, different PT)
    let reinvite = "\
        v=0\r\n\
        o=- 123 2 IN IP4 10.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 10.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 40000 RTP/AVP 8 0 101\r\n\
        a=rtpmap:8 PCMA/8000\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n\
        a=rtcp-mux\r\n";

    ep.update_remote_sdp(reinvite).unwrap();

    // Address updated
    assert_eq!(ep.remote_rtp_addr.unwrap().port(), 40000);
    // Codecs unchanged — this is the whole point of update_remote_sdp vs accept_answer
    assert_eq!(
        ep.codecs, codecs_before,
        "update_remote_sdp must NOT modify codec list"
    );
    assert_eq!(
        ep.send_codec, send_codec_before,
        "update_remote_sdp must NOT modify send_codec"
    );
}

#[tokio::test]
async fn test_update_remote_sdp_resets_addr_lock() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 55100, 55200)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);

    // Initial answer and manually lock the address
    let initial = make_sdp_with_mux(30000, true);
    ep.accept_answer(&initial).unwrap();
    ep.addr_locked = true;

    let reinvite = make_sdp_with_mux(40000, true);
    ep.update_remote_sdp(&reinvite).unwrap();

    assert!(
        !ep.addr_locked,
        "update_remote_sdp should reset addr lock so new NAT bindings can be learned"
    );
}

// Build a minimal valid PCMU RTP packet for symmetric-RTP latch tests.
fn make_rtp_packet(ssrc: u32) -> Vec<u8> {
    crate::media::rtp::RtpHeader::build(0, 1, 160, ssrc, false, &[0u8; 160])
}

#[tokio::test]
async fn public_sdp_peer_can_receive_before_sending_rtp() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51810, 51910)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    let answer = make_sdp_with_mux(30000, true).replace("10.0.0.1", "8.8.8.8");
    ep.accept_answer(&answer).unwrap();

    assert!(
        ep.outbound_rtp_is_ready(),
        "a receive-first public carrier must hear caller media"
    );
    assert!(
        ep.remote_ssrc.is_none(),
        "sending first must not fabricate receive identity"
    );
    assert!(
        !ep.addr_locked,
        "sending first must not lock the receive tuple"
    );

    let actual_source: SocketAddr = "8.8.4.4:40000".parse().unwrap();
    assert!(ep.handle_rtp(&make_rtp_packet(42), actual_source).is_some());
    assert_eq!(ep.remote_rtp_addr, Some(actual_source));
    assert!(
        ep.addr_locked,
        "validated inbound media still establishes the tuple"
    );
}

#[tokio::test]
async fn private_sdp_peer_waits_for_validated_media_after_reanswer() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51810, 51910)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    ep.accept_answer(&make_sdp_with_mux(30000, true)).unwrap();
    assert!(!ep.outbound_rtp_is_ready());

    let actual_source: SocketAddr = "8.8.8.8:40000".parse().unwrap();
    assert!(ep.handle_rtp(&make_rtp_packet(42), actual_source).is_some());
    assert!(ep.outbound_rtp_is_ready());

    ep.accept_answer(&make_sdp_with_mux(31000, true)).unwrap();
    assert!(
        !ep.outbound_rtp_is_ready(),
        "an old SSRC must not bypass a new private SDP destination"
    );
    assert!(ep.handle_rtp(&make_rtp_packet(43), actual_source).is_some());
    assert!(ep.outbound_rtp_is_ready());
}

#[tokio::test]
async fn reinvite_rechecks_public_and_private_send_readiness() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51810, 51910)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    ep.accept_answer(&make_sdp_with_mux(30000, true).replace("10.0.0.1", "8.8.8.8"))
        .unwrap();
    assert!(ep.outbound_rtp_is_ready());

    let actual_source: SocketAddr = "8.8.4.4:40000".parse().unwrap();
    assert!(ep.handle_rtp(&make_rtp_packet(42), actual_source).is_some());
    ep.update_remote_sdp(&make_sdp_with_mux(31000, true))
        .unwrap();
    assert!(ep.remote_ssrc.is_none());
    assert!(!ep.addr_locked);
    assert!(
        !ep.outbound_rtp_is_ready(),
        "a previously learned peer must not enable a new private destination"
    );

    ep.update_remote_sdp(&make_sdp_with_mux(32000, true).replace("10.0.0.1", "8.8.8.8"))
        .unwrap();
    assert!(ep.remote_ssrc.is_none());
    assert!(
        ep.outbound_rtp_is_ready(),
        "a new public destination can receive before sending"
    );
}

#[tokio::test]
async fn private_sdp_drops_outbound_rtp_until_validated_packet_latches_peer() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51810, 51910)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer.local_addr().unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    ep.accept_answer(&make_sdp_with_mux(30000, true)).unwrap();
    let packet = RoutedRtpPacket {
        source_endpoint_id: EndpointId::new_v4(),
        payload_type: 0,
        sequence_number: 1,
        timestamp: 160,
        ssrc: 42,
        marker: false,
        payload: vec![0xff; 160],
    };
    let metrics = Metrics::new();
    assert!(ep.write_rtp(&packet, &metrics).await.unwrap().is_none());
    assert_eq!(ep.stats.outbound_packets, 0);

    assert!(ep.handle_rtp(&make_rtp_packet(43), peer_addr).is_some());
    let sent = ep.write_rtp(&packet, &metrics).await.unwrap().unwrap();
    let mut received = [0u8; 256];
    let (length, _) = tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&received[..length], sent.as_slice());
    assert_eq!(ep.stats.outbound_packets, 1);
}

#[tokio::test]
async fn test_wildcard_source_latches_public_nat_tuple() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51810, 51910)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    ep.codecs = vec![sdp::CODEC_PCMU, sdp::CODEC_TELEPHONE_EVENT];

    // Answer advertises a private (NAT'd) address: 10.0.0.1:30000.
    ep.accept_answer(&make_sdp_with_mux(30000, true)).unwrap();
    assert_eq!(ep.remote_rtp_addr.unwrap().ip().to_string(), "10.0.0.1");

    // First media actually arrives from the public post-NAT source.
    let public_src: SocketAddr = "203.0.113.7:50000".parse().unwrap();
    let _ = ep.handle_rtp(&make_rtp_packet(0x1234_5678), public_src);

    assert_eq!(
        ep.remote_rtp_addr,
        Some(public_src),
        "must latch the public source the media came from, not the SDP address"
    );
    assert_eq!(
        ep.remote_rtcp_addr,
        Some(public_src),
        "rtcp-mux: RTCP address follows the latched RTP source"
    );
    assert!(
        ep.addr_locked,
        "the first validated packet locks its exact tuple"
    );

    let different_tuple: SocketAddr = "198.51.100.9:50001".parse().unwrap();
    assert!(
        ep.handle_rtp(&make_rtp_packet(0x1234_5678), different_tuple)
            .is_none(),
        "the wildcard applies only before latching, not after"
    );
}

#[tokio::test]
async fn test_empty_source_networks_reject_sdp_mismatch_before_latching() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51910, 52010)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    ep.source_networks = Arc::from([]);
    ep.codecs = vec![sdp::CODEC_PCMU, sdp::CODEC_TELEPHONE_EVENT];

    ep.accept_answer(&make_sdp_with_mux(30000, false)).unwrap();
    let public_src: SocketAddr = "203.0.113.9:40000".parse().unwrap();
    assert_eq!(
        ep.remote_rtp_addr,
        Some("10.0.0.1:30000".parse().unwrap()),
        "the SDP tuple remains in effect before an accepted packet"
    );
    assert!(
        ep.handle_rtp(&make_rtp_packet(0x1234_5678), public_src)
            .is_none(),
        "an explicit empty list retains strict SDP-IP admission"
    );
}

#[tokio::test]
async fn test_reanswer_reopens_tuple_latch_for_established_leg() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 52010, 52110)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    ep.source_networks = vec!["203.0.113.0/24".parse().unwrap()].into();
    ep.codecs = vec![sdp::CODEC_PCMU, sdp::CODEC_TELEPHONE_EVENT];

    // Established leg, already latched to the public source.
    ep.accept_answer(&make_sdp_with_mux(30000, true)).unwrap();
    let public_src: SocketAddr = "203.0.113.7:50000".parse().unwrap();
    let _ = ep.handle_rtp(&make_rtp_packet(0x1234_5678), public_src);
    assert_eq!(ep.remote_rtp_addr, Some(public_src));
    assert!(ep.remote_ssrc.is_some(), "leg is established");

    // Re-answer overwrites the address back to the private SDP value.
    ep.accept_answer(&make_sdp_with_mux(30000, true)).unwrap();
    assert_eq!(ep.remote_rtp_addr.unwrap().ip().to_string(), "10.0.0.1");
    assert_eq!(
        ep.remote_ssrc, None,
        "a re-answer must require fresh media before outbound RTP resumes"
    );

    // Continued media from the same public source must re-latch.
    let _ = ep.handle_rtp(&make_rtp_packet(0x1234_5678), public_src);
    assert_eq!(
        ep.remote_rtp_addr,
        Some(public_src),
        "re-answer must reopen the latch so the established leg re-latches its source"
    );
}

#[tokio::test]
async fn test_reset_rejects_queued_packet_from_before_the_reset() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 52110, 52210)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    ep.codecs = vec![sdp::CODEC_PCMU, sdp::CODEC_TELEPHONE_EVENT];
    ep.accept_answer(&make_sdp_with_mux(30000, true)).unwrap();

    ep.reset_addr_lock();
    let queued_before_reset = ep
        .rtp_latch_reset_at
        .checked_sub(Duration::from_nanos(1))
        .unwrap();
    let source: SocketAddr = "203.0.113.7:50000".parse().unwrap();
    assert!(
        ep.handle_rtp_at(&make_rtp_packet(0x1234_5678), source, queued_before_reset)
            .is_none(),
        "a packet received before the reset cannot establish its next tuple"
    );
    assert!(!ep.addr_locked);

    assert!(
        ep.handle_rtp(&make_rtp_packet(0x1234_5678), source)
            .is_some(),
        "a packet received after the reset can establish the tuple"
    );
    assert_eq!(ep.remote_rtp_addr, Some(source));
}

#[tokio::test]
async fn test_update_remote_sdp_applies_direction_in_auto_mode() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 41200, 41300)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);

    let reinvite_sendonly = "\
        v=0\r\n\
        o=- 123 2 IN IP4 10.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 10.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 40000 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendonly\r\n\
        a=rtcp-mux\r\n";

    ep.update_remote_sdp(reinvite_sendonly).unwrap();
    assert_eq!(
        ep.config.direction,
        EndpointDirection::SendOnly,
        "remote a=sendonly parses directly to SendOnly in auto mode (peer-perspective)"
    );
}

#[tokio::test]
async fn test_update_remote_sdp_manual_override_takes_priority_until_auto() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 41300, 41400)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);

    // Override to RecvOnly so it differs from the direction the SDP below
    // parses to (a=sendonly -> SendOnly), making the override-wins check real.
    ep.set_direction_override(EndpointDirectionUpdate::RecvOnly);
    assert_eq!(ep.config.direction, EndpointDirection::RecvOnly);

    let reinvite_sendonly = "\
        v=0\r\n\
        o=- 123 2 IN IP4 10.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 10.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 40000 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendonly\r\n\
        a=rtcp-mux\r\n";

    ep.update_remote_sdp(reinvite_sendonly).unwrap();
    assert_eq!(
        ep.config.direction,
        EndpointDirection::RecvOnly,
        "manual override must win over remote SDP direction"
    );

    ep.set_direction_override(EndpointDirectionUpdate::Auto);
    assert_eq!(
        ep.config.direction,
        EndpointDirection::SendOnly,
        "switching back to auto should apply last remote SDP direction (a=sendonly -> SendOnly)"
    );
}

#[tokio::test]
async fn test_update_remote_sdp_maps_inactive_direction() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 41400, 41500)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);

    let reinvite_inactive = "\
        v=0\r\n\
        o=- 123 2 IN IP4 10.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 10.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 40000 RTP/AVP 0 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=inactive\r\n\
        a=rtcp-mux\r\n";

    ep.update_remote_sdp(reinvite_inactive).unwrap();
    assert_eq!(ep.config.direction, EndpointDirection::Inactive);
}

/// Regression: when a bridged peer (e.g. Grandstream GXP21xx) sends a
/// hold/unhold re-INVITE, its offer may list codecs in a different order
/// than the original offer. The 200 OK answer we generate must keep the
/// originally-negotiated `send_codec` listed first — otherwise the phone
/// will switch its outbound codec to whatever PT we list first while the
/// rtpbridge endpoint keeps sending the originally-negotiated codec,
/// producing one-way audio after un-hold.
#[tokio::test]
async fn test_update_remote_sdp_answer_lists_send_codec_first() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51900, 52000)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);

    // Original offer lists G722 first — endpoint negotiates G722 as send_codec.
    let original_offer = "\
        v=0\r\n\
        o=- 123 1 IN IP4 10.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 10.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 30000 RTP/AVP 9 0 101\r\n\
        a=rtpmap:9 G722/8000\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n";
    let (mut ep, _initial_answer) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        original_offer,
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .unwrap();
    assert_eq!(
        ep.send_codec.as_ref().map(|c| c.name),
        Some("G722"),
        "send_codec should be G722 from initial offer"
    );

    // Re-INVITE re-orders the codec list: PCMU first now.
    let reinvite = "\
        v=0\r\n\
        o=- 123 2 IN IP4 10.0.0.1\r\n\
        s=-\r\n\
        c=IN IP4 10.0.0.1\r\n\
        t=0 0\r\n\
        m=audio 40000 RTP/AVP 0 9 101\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:9 G722/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=sendrecv\r\n";

    let answer = ep.update_remote_sdp(reinvite).unwrap();

    // Our answer's m= line must list G722's PT (9) first.
    let m_line = answer
        .lines()
        .find(|l| l.starts_with("m=audio"))
        .expect("answer should have m=audio line");
    let pts: Vec<&str> = m_line.split_whitespace().skip(3).collect();
    assert_eq!(
        pts.first().copied(),
        Some("9"),
        "answer's first PT must be G722 (9), not the offerer's preferred PCMU. \
         Full m= line: {m_line}"
    );

    // send_codec must remain unchanged (this is the key invariant of update_remote_sdp).
    assert_eq!(
        ep.send_codec.as_ref().map(|c| c.name),
        Some("G722"),
        "send_codec must remain G722 across re-INVITE"
    );
}

/// Helper: SDP with SRTP crypto line.
fn make_savp_sdp(port: u16, key_b64: &str) -> String {
    format!(
        "v=0\r\n\
         o=- 123 1 IN IP4 10.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 10.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/SAVP 0 101\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:101 telephone-event/8000\r\n\
         a=sendrecv\r\n\
         a=rtcp-mux\r\n\
         a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{key_b64}\r\n"
    )
}

#[tokio::test]
async fn test_from_offer_accepts_srtp_sdes_lifetime() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 54100, 54200)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let key = "E4peZWnTvtquGbT3QN3ZJOM8i0Q2zNLc55bTN2VW";
    let offer =
        make_savp_sdp(30000, key).replace(&format!("inline:{key}"), &format!("inline:{key}|2^32"));

    let (endpoint, answer) = RtpEndpoint::from_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        &offer,
        pair,
        "127.0.0.1".parse().unwrap(),
        tx,
    )
    .expect("a standard SDES lifetime should not reject the call");

    assert!(endpoint.srtp_rx.is_some());
    assert!(endpoint.srtcp_rx.is_some());
    assert!(answer.contains("a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:"));
}

#[tokio::test]
async fn test_accept_answer_rejects_plain_rtp_downgrade_from_srtp_offer() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51600, 51700)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (mut ep, _) = RtpEndpoint::create_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        pair,
        "127.0.0.1".parse().unwrap(),
        &[
            crate::media::sdp::CODEC_PCMU,
            crate::media::sdp::CODEC_TELEPHONE_EVENT,
        ],
        RtpMediaSecurity::Srtp,
        tokio::sync::mpsc::channel(1).0,
    )
    .unwrap();

    let plain_answer = "v=0\r\n\
        o=- 254709 865470 IN IP4 208.69.81.90\r\n\
        s=-\r\n\
        c=IN IP4 208.69.81.90\r\n\
        t=0 0\r\n\
        m=audio 45502 RTP/AVP 0 101\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=fmtp:101 0-15\r\n\
        a=ptime:20\r\n";

    let err = ep.accept_answer(plain_answer).unwrap_err();
    assert!(
        err.to_string().contains("offered SRTP, answered RTP"),
        "unexpected error: {err}"
    );
    assert_eq!(ep.state, EndpointState::Connecting);
    assert!(ep.remote_rtp_addr.is_none());
}

#[tokio::test]
async fn test_accept_answer_rejects_unoffered_srtp() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 55200, 55300)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (mut ep, _) = RtpEndpoint::create_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        pair,
        "127.0.0.1".parse().unwrap(),
        &[crate::media::sdp::CODEC_PCMU],
        RtpMediaSecurity::PlainRtp,
        tokio::sync::mpsc::channel(1).0,
    )
    .unwrap();

    let err = ep
        .accept_answer(&make_savp_sdp(
            45502,
            "E4peZWnTvtquGbT3QN3ZJOM8i0Q2zNLc55bTN2VW",
        ))
        .unwrap_err();
    assert!(
        err.to_string().contains("offered RTP, answered SRTP"),
        "unexpected error: {err}"
    );
    assert_eq!(ep.state, EndpointState::Connecting);
    assert!(ep.remote_rtp_addr.is_none());
}

#[tokio::test]
async fn test_accept_answer_allows_plain_rtp_for_osrtp_offer() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 55300, 55400)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (mut ep, offer) = RtpEndpoint::create_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        pair,
        "127.0.0.1".parse().unwrap(),
        &[
            crate::media::sdp::CODEC_PCMU,
            crate::media::sdp::CODEC_TELEPHONE_EVENT,
        ],
        RtpMediaSecurity::OptionalSrtp,
        tokio::sync::mpsc::channel(1).0,
    )
    .unwrap();

    assert!(offer.contains("m=audio ") && offer.contains(" RTP/AVP 0 101"));
    assert!(offer.contains("a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:"));

    let plain_answer = "v=0\r\n\
        o=- 254709 865470 IN IP4 208.69.81.90\r\n\
        s=-\r\n\
        c=IN IP4 208.69.81.90\r\n\
        t=0 0\r\n\
        m=audio 45502 RTP/AVP 0 101\r\n\
        a=rtpmap:101 telephone-event/8000\r\n\
        a=fmtp:101 0-15\r\n\
        a=ptime:20\r\n";

    ep.accept_answer(plain_answer).unwrap();
    assert_eq!(ep.state, EndpointState::Connected);
    assert!(ep.srtp_tx.is_none());
    assert!(ep.srtcp_tx.is_none());
    assert!(!ep.has_srtp());
}

/// A hold/unhold re-INVITE that carries the same SRTP crypto line as the initial
/// answer must NOT trigger a rekey: resetting the SRTP RX context discards the
/// running rollover counter and produces garbled/static audio for ~5s while the
/// dual-context transition waits out. Phones like the Grandstream GXP2130 reuse
/// the same key across re-INVITEs, so this is the common path.
#[tokio::test]
async fn test_update_remote_sdp_same_srtp_key_skips_rekey() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51700, 51800)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (mut ep, _) = RtpEndpoint::create_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        pair,
        "127.0.0.1".parse().unwrap(),
        &[
            crate::media::sdp::CODEC_PCMU,
            crate::media::sdp::CODEC_TELEPHONE_EVENT,
        ],
        RtpMediaSecurity::Srtp,
        tokio::sync::mpsc::channel(1).0,
    )
    .unwrap();

    let key = "E4peZWnTvtquGbT3QN3ZJOM8i0Q2zNLc55bTN2VW";
    ep.accept_answer(&make_savp_sdp(30000, key)).unwrap();
    assert!(
        ep.srtp_rx.is_some(),
        "initial accept_answer should install SRTP RX"
    );
    assert!(ep.srtp_rx_new.is_none(), "no rekey yet");

    // Simulate that we had already learned a remote SSRC during the call
    ep.remote_ssrc = Some(0xDEAD_BEEF);

    // Re-INVITE with the SAME crypto key
    ep.update_remote_sdp(&make_savp_sdp(40000, key)).unwrap();

    assert!(ep.srtp_rx.is_some(), "SRTP RX context must be preserved");
    assert!(
        ep.srtp_rx_new.is_none(),
        "same-key re-INVITE must NOT start a dual-context transition (would wipe ROC)"
    );
    assert!(
        ep.rekey_switchover.is_none(),
        "no rekey switchover should be scheduled for a same-key re-INVITE"
    );
    assert_eq!(
        ep.remote_rtp_addr.unwrap().port(),
        40000,
        "address still updates"
    );

    // SSRC must be forgotten so it's relearned from the next inbound packet —
    // phones often switch SSRC across hold/unhold (always after RTCP BYE).
    assert!(
        ep.remote_ssrc.is_none(),
        "remote_ssrc must be cleared so it's relearned from the next packet"
    );
}

/// When the re-INVITE carries a genuinely different crypto key, update_remote_sdp
/// must kick off the 5-second dual-context transition so in-flight packets on the
/// old key decrypt until the remote switches over.
#[tokio::test]
async fn test_update_remote_sdp_different_srtp_key_triggers_rekey() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 51800, 51900)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let (mut ep, _) = RtpEndpoint::create_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        pair,
        "127.0.0.1".parse().unwrap(),
        &[
            crate::media::sdp::CODEC_PCMU,
            crate::media::sdp::CODEC_TELEPHONE_EVENT,
        ],
        RtpMediaSecurity::Srtp,
        tokio::sync::mpsc::channel(1).0,
    )
    .unwrap();

    let key1 = "E4peZWnTvtquGbT3QN3ZJOM8i0Q2zNLc55bTN2VW";
    let key2 = "yyuehWOy8nibRn+adLgDP5fiaZ61fEw7RuxBimMr";

    ep.accept_answer(&make_savp_sdp(30000, key1)).unwrap();
    assert_eq!(ep.srtp_rx_key_b64.as_deref(), Some(key1));

    ep.update_remote_sdp(&make_savp_sdp(30000, key2)).unwrap();

    assert!(
        ep.srtp_rx_new.is_some(),
        "different-key re-INVITE must start a dual-context transition"
    );
    assert!(
        ep.rekey_switchover.is_some(),
        "rekey switchover deadline must be set"
    );
    assert_eq!(
        ep.srtp_rx_key_b64.as_deref(),
        Some(key2),
        "key tracker must be updated to the new key"
    );
}

/// Allocate a real socket pair and return a fresh PCMU endpoint suitable
/// for testing the timestamp-continuity logic in isolation.
async fn mk_ts_endpoint(start: u16, end: u16) -> RtpEndpoint {
    let pool =
        crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), start, end).unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    ep.send_codec = Some(crate::media::sdp::CODEC_PCMU); // 8000Hz → 160 step
    ep
}

#[tokio::test]
async fn test_same_srtp_key_can_tighten_but_not_expand_lifetime() {
    let mut ep = mk_ts_endpoint(55500, 55600).await;
    let key = base64_encode(&[0x5A; 30]);
    let offer = make_savp_sdp(30000, &key);
    ep.update_remote_sdp(&offer).unwrap();

    let mut remote_tx = SrtpContext::from_sdes_key(&key).unwrap();
    let first = remote_tx
        .protect(&RtpHeader::build(0, 1, 160, 0x1234, false, &[0x11; 80]))
        .unwrap();
    let source = "10.0.0.1:30000".parse().unwrap();
    assert!(ep.handle_rtp(&first, source).is_some());

    let tightened = offer.replace(&format!("inline:{key}"), &format!("inline:{key}|1"));
    ep.update_remote_sdp(&tightened).unwrap();
    assert!(
        ep.srtp_rx_new.is_none(),
        "tightening a same-key policy must preserve the live context"
    );

    let second = remote_tx
        .protect(&RtpHeader::build(0, 2, 320, 0x1234, false, &[0x22; 80]))
        .unwrap();
    assert!(
        ep.handle_rtp(&second, source).is_none(),
        "the packet accepted before renegotiation must still count toward the tightened lifetime"
    );

    let previous_addr = ep.remote_rtp_addr;
    let expanded = make_savp_sdp(40000, &key);
    assert!(ep.update_remote_sdp(&expanded).is_err());
    assert_eq!(
        ep.remote_rtp_addr, previous_addr,
        "an invalid same-key expansion must be rejected transactionally"
    );
}

#[tokio::test]
async fn test_ts_first_packet_seeds_from_source() {
    let mut ep = mk_ts_endpoint(52000, 52100).await;
    let src = EndpointId::new_v4();

    let (ts, marker) = ep.advance_outbound_timeline(src, 12_345, false);
    assert_eq!(ts, 12_345, "first packet should seed from source TS");
    assert!(!marker, "first packet's marker passes through (false here)");
    assert_eq!(ep.last_outbound_ts, Some(12_345));
    assert_eq!(ep.last_source_id, Some(src));
    assert_eq!(ep.last_source_ts, Some(12_345));
}

/// Regression: a single injected DTMF digit (one RFC 4733 event) must reach
/// the wire as ONE event — one marker, one constant timestamp — even when
/// normal audio is interleaved on the same endpoint. Previously each DTMF
/// packet was run through `advance_outbound_timeline`, so every audio↔DTMF
/// switch forced a marker + timestamp bump and the far end saw the digit
/// many times.
#[tokio::test]
async fn test_dtmf_event_holds_one_ts_across_interleaved_audio() {
    let mut ep = mk_ts_endpoint(52900, 53000).await;
    ep.telephone_event_pt = Some(101);
    let audio_src = EndpointId::new_v4();

    // Audio flowing to this endpoint establishes the timeline.
    ep.advance_outbound_timeline(audio_src, 1000, false);
    ep.advance_outbound_timeline(audio_src, 1160, false);
    let audio_anchor = ep.last_outbound_ts.unwrap();

    // DTMF event begins (marker packet). The injected RTP timestamp is
    // a random value unrelated to our audio timeline.
    let injected_ts = 0xDEAD_BEEF;
    let dtmf_ts0 = ep.dtmf_outbound_ts(true, injected_ts);
    assert_eq!(
        dtmf_ts0,
        audio_anchor.wrapping_add(160),
        "DTMF anchors to the next audio frame, not the injected TS"
    );

    // One audio packet is interleaved between DTMF packets (the real bug
    // trigger). It advances the audio timeline but must not disturb DTMF.
    ep.advance_outbound_timeline(audio_src, 1320, false);

    // Continuation + redundant end packets (marker=false) reuse the anchor.
    for _ in 0..4 {
        let ts = ep.dtmf_outbound_ts(false, injected_ts);
        assert_eq!(ts, dtmf_ts0, "all packets of one event share one TS");
    }

    // A second injected digit (new marker) re-anchors to the now-advanced
    // audio timeline, so it's distinct from the first event.
    let dtmf_ts1 = ep.dtmf_outbound_ts(true, injected_ts);
    assert_ne!(dtmf_ts1, dtmf_ts0, "a new event gets a fresh anchor");
}

/// Regression: two DTMF events back-to-back with NO interleaved audio must
/// still get distinct timestamps. The marker anchor advances
/// `last_outbound_ts`, so the second event re-anchors past the first instead
/// of reusing the same value (which a receiver would dedup as a redundant
/// copy of the first event).
#[tokio::test]
async fn test_dtmf_back_to_back_during_silence_distinct_ts() {
    let mut ep = mk_ts_endpoint(53000, 53100).await;
    ep.telephone_event_pt = Some(101);
    let audio_src = EndpointId::new_v4();

    // Establish an audio timeline, then go silent (no more audio packets).
    ep.advance_outbound_timeline(audio_src, 1000, false);
    let silent_anchor = ep.last_outbound_ts.unwrap();

    // First digit: one marker packet + two redundant end copies.
    let d0 = ep.dtmf_outbound_ts(true, 0xAAAA);
    assert_eq!(d0, silent_anchor.wrapping_add(160));
    assert_eq!(ep.dtmf_outbound_ts(false, 0xAAAA), d0);
    assert_eq!(ep.dtmf_outbound_ts(false, 0xAAAA), d0);

    // Second digit immediately after, still no audio in between.
    let d1 = ep.dtmf_outbound_ts(true, 0xBBBB);
    assert_eq!(d1, d0.wrapping_add(160), "second event advances past first");
    assert_ne!(d1, d0, "back-to-back silent digits must not share a TS");
}

/// Regression: when the first-ever outbound packet is DTMF, it seeds the
/// outbound timeline (`last_outbound_ts`) so the following audio packet
/// advances from the DTMF anchor with a marker, rather than taking the
/// first-packet arm and jumping to the source timestamp under the same SSRC.
#[tokio::test]
async fn test_dtmf_first_seeds_timeline_for_following_audio() {
    let mut ep = mk_ts_endpoint(53100, 53200).await;
    ep.telephone_event_pt = Some(101);
    let audio_src = EndpointId::new_v4();

    // No audio yet — DTMF is the first thing out. Anchor falls back to the
    // injected timestamp and seeds the timeline.
    let injected_ts = 0xC0FF_EE00;
    let d0 = ep.dtmf_outbound_ts(true, injected_ts);
    assert_eq!(
        d0, injected_ts,
        "first-ever DTMF seeds from the injected TS"
    );
    assert_eq!(
        ep.last_outbound_ts,
        Some(injected_ts),
        "DTMF must seed the outbound timeline"
    );

    // Audio now starts. It must advance from the DTMF anchor (source change
    // → one-frame bump + marker), not jump to the source's own timestamp.
    let (ts, marker) = ep.advance_outbound_timeline(audio_src, 5_000, false);
    assert_eq!(
        ts,
        injected_ts.wrapping_add(160),
        "audio advances from the DTMF-seeded anchor, not the source TS"
    );
    assert!(marker, "first audio after DTMF re-anchors with a marker");
}

/// DTMF timestamps advance on the telephone-event clock, not the audio codec
/// clock. With Opus media (48000) but telephone-event negotiated at 8000, the
/// per-event bump must be one 20ms frame at 8000 (160), not 48000 (960) —
/// otherwise digits sent to a SIP phone land on the wrong timeline.
#[tokio::test]
async fn test_dtmf_outbound_ts_uses_te_clock_not_media_clock() {
    let mut ep = mk_ts_endpoint(53300, 53400).await;
    ep.telephone_event_pt = Some(101);
    ep.send_codec = Some(crate::media::sdp::CODEC_OPUS); // media @ 48000
    ep.telephone_event_clock_rate = 8000; // DTMF negotiated @ 8000
    let audio_src = EndpointId::new_v4();

    // Two Opus-spaced audio packets (960 apart) would teach a media-clock
    // bump; the DTMF bump must still be 160.
    ep.advance_outbound_timeline(audio_src, 1000, false);
    ep.advance_outbound_timeline(audio_src, 1960, false);
    let anchor = ep.last_outbound_ts.unwrap();

    let dtmf_ts = ep.dtmf_outbound_ts(true, 0x1234);
    assert_eq!(
        dtmf_ts,
        anchor.wrapping_add(160),
        "DTMF bump must use the te clock (8000/50=160), not media (48000/50=960)"
    );
}

#[tokio::test]
async fn test_ts_same_source_uses_source_delta() {
    let mut ep = mk_ts_endpoint(52100, 52200).await;
    let src = EndpointId::new_v4();

    let (ts1, _) = ep.advance_outbound_timeline(src, 1000, false);
    let (ts2, m2) = ep.advance_outbound_timeline(src, 1160, false);
    let (ts3, m3) = ep.advance_outbound_timeline(src, 1320, false);

    assert_eq!(ts1, 1000, "seed");
    assert_eq!(ts2, 1160, "advance by source delta of 160");
    assert_eq!(ts3, 1320, "advance by source delta of 160");
    assert!(!m2 && !m3, "no marker override on same-source steady flow");
    assert_eq!(
        ep.learned_step,
        Some(160),
        "learned step adopts the source pacing"
    );
}

#[tokio::test]
async fn test_ts_source_change_bumps_one_frame_and_marks() {
    let mut ep = mk_ts_endpoint(52200, 52300).await;
    let src_a = EndpointId::new_v4();
    let src_b = EndpointId::new_v4();

    // Establish a baseline on source A.
    ep.advance_outbound_timeline(src_a, 1000, false);
    ep.advance_outbound_timeline(src_a, 1160, false);
    let last_outbound = ep.last_outbound_ts.unwrap();

    // Source B's timestamps live in a totally different domain.
    let (ts, marker) = ep.advance_outbound_timeline(src_b, 9_999_000, false);

    assert_eq!(
        ts,
        last_outbound.wrapping_add(160),
        "source change must bump by one frame, not jump to source B's TS"
    );
    assert!(
        marker,
        "source change must set marker so the receiver re-anchors"
    );
    assert_eq!(ep.last_source_id, Some(src_b));
    assert_eq!(ep.last_source_ts, Some(9_999_000));
}

#[tokio::test]
async fn test_ts_mixer_passthrough_transition_preserves_continuity() {
    // Reproduces the bug: mixer (source=nil) feeds during hold-music, then
    // we transition back to passthrough from a real source after un-hold.
    // Without destination-owned timeline, the wire timestamp domain jumps.
    let mut ep = mk_ts_endpoint(52300, 52400).await;
    let real_src = EndpointId::new_v4();
    let mixer = EndpointId::nil();

    // Real source pre-hold.
    ep.advance_outbound_timeline(real_src, 5_000, false);
    ep.advance_outbound_timeline(real_src, 5_160, false);

    // Hold: mixer takes over with its own monotonic clock.
    let (mix1, m1) = ep.advance_outbound_timeline(mixer, 9_000_000, false);
    let (mix2, m2) = ep.advance_outbound_timeline(mixer, 9_000_160, false);
    assert_eq!(
        mix1,
        5_160 + 160,
        "mixer first packet bumps by one frame off real source"
    );
    assert!(m1, "transition into mixer sets marker");
    assert_eq!(
        mix2,
        mix1 + 160,
        "subsequent mixer packets follow source delta"
    );
    assert!(!m2, "steady mixer flow does not set marker");

    // Un-hold: real source resumes — and its TS may be wildly different.
    let (resume, m3) = ep.advance_outbound_timeline(real_src, 5_320, false);
    assert_eq!(
        resume,
        mix2 + 160,
        "mixer→passthrough must continue the destination's timeline"
    );
    assert!(
        m3,
        "mixer→passthrough sets marker so jitter buffer re-anchors"
    );
}

#[tokio::test]
async fn test_ts_duplicate_holds_outbound() {
    let mut ep = mk_ts_endpoint(52400, 52500).await;
    let src = EndpointId::new_v4();

    ep.advance_outbound_timeline(src, 1000, false);
    let (ts2, _) = ep.advance_outbound_timeline(src, 1160, false);
    // Same source-TS again — duplicate / retransmit.
    let (ts3, m3) = ep.advance_outbound_timeline(src, 1160, false);

    assert_eq!(
        ts3, ts2,
        "duplicate source TS must not advance the wire timeline"
    );
    assert!(!m3, "duplicate is not a new talk-spurt");
}

#[tokio::test]
async fn test_ts_huge_same_source_jump_clamps_and_marks() {
    let mut ep = mk_ts_endpoint(52500, 52600).await;
    let src = EndpointId::new_v4();

    ep.advance_outbound_timeline(src, 1000, false);
    ep.advance_outbound_timeline(src, 1160, false);
    let last_out = ep.last_outbound_ts.unwrap();

    // Source TS jumps by ~10s (50_000 samples at 8kHz) — way beyond
    // 10×160. Should collapse to one frame and set marker.
    let (ts, marker) = ep.advance_outbound_timeline(src, 1160 + 50_000, false);
    assert_eq!(
        ts,
        last_out + 160,
        "huge in-source jump clamps to one frame"
    );
    assert!(marker, "in-source discontinuity sets marker");
}

#[tokio::test]
async fn test_ts_learned_step_used_for_source_change() {
    let mut ep = mk_ts_endpoint(52600, 52700).await;
    let src_a = EndpointId::new_v4();
    let src_b = EndpointId::new_v4();

    // Source A paces at 320 (40ms ptime). Two packets establish the learned step.
    ep.advance_outbound_timeline(src_a, 1000, false);
    ep.advance_outbound_timeline(src_a, 1320, false);
    assert_eq!(ep.learned_step, Some(320), "learned step adopts 40ms ptime");
    let last_out = ep.last_outbound_ts.unwrap();

    // Source change should now bump by the learned step (320), not the
    // codec's nominal 20ms step (160).
    let (ts, _) = ep.advance_outbound_timeline(src_b, 7777, false);
    assert_eq!(
        ts,
        last_out + 320,
        "source-change bump should use learned step when available"
    );
}

#[tokio::test]
async fn test_ts_no_send_codec_falls_back_to_pcmu_step() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 52700, 52800)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    // Intentionally leave send_codec as None.
    let src_a = EndpointId::new_v4();
    let src_b = EndpointId::new_v4();
    ep.advance_outbound_timeline(src_a, 1000, false);
    let (ts, _) = ep.advance_outbound_timeline(src_b, 50_000, false);
    assert_eq!(ts, 1000 + 160, "fallback step is 160 (8kHz/50)");
}

#[tokio::test]
async fn test_bump_outbound_ssrc_rotates_state() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 52800, 52900)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);

    // Establish a prior outbound timeline as if we'd been sending.
    let src = EndpointId::new_v4();
    ep.advance_outbound_timeline(src, 12_345, false);
    let prev_ssrc = ep.our_ssrc;
    let prev_seq = ep.seq_no;
    assert!(ep.last_outbound_ts.is_some());
    assert!(ep.last_source_id.is_some());

    ep.bump_outbound_ssrc();

    assert_ne!(ep.our_ssrc, prev_ssrc, "SSRC must rotate");
    assert_ne!(
        ep.seq_no, prev_seq,
        "seq_no must restart from a fresh random base"
    );
    assert!(
        ep.last_outbound_ts.is_none(),
        "outbound timeline anchor must be cleared so the next packet \
         seeds from the new random base with a marker bit"
    );
    assert!(ep.last_source_id.is_none());
    assert!(ep.last_source_ts.is_none());
}

#[tokio::test]
async fn test_rtcp_receiver_report_only_applies_to_current_outbound_ssrc() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 53900, 54000)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    let first_ssrc = ep.our_ssrc;

    let mut report = vec![
        0x81, 201, 0x00, 0x07, // V=2, RC=1, Receiver Report
        0, 0, 0, 1, // reporter SSRC
    ];
    report.extend_from_slice(&first_ssrc.to_be_bytes());
    report.extend_from_slice(&[
        0, // fraction lost
        0, 0, 2, // cumulative loss
        0, 0, 0, 5, // extended highest sequence
        0, 0, 0, 160, // jitter
        0, 0, 0, 0, // LSR
        0, 0, 0, 0, // DLSR
    ]);

    ep.remote_rtcp_addr = Some("10.0.0.1:30000".parse().unwrap());
    ep.handle_rtcp(&report, "10.0.0.1:30000".parse().unwrap());
    let accepted = ep
        .rtcp_stats
        .remote_receiver_report()
        .expect("report block for the current sender SSRC must be accepted");
    assert_eq!(accepted.packets_lost, 2);
    assert_eq!(accepted.highest_sequence, 5);

    ep.bump_outbound_ssrc();
    assert!(
        ep.rtcp_stats.remote_receiver_report().is_none(),
        "an SSRC rotation must re-baseline remote receiver-report counters"
    );

    ep.handle_rtcp(&report, "10.0.0.1:30000".parse().unwrap());
    assert!(
        ep.rtcp_stats.remote_receiver_report().is_none(),
        "a delayed report for the retired SSRC must not contaminate the new stream"
    );
}

#[tokio::test]
async fn test_direction_is_sending_classification() {
    // is_sending() == "rtpbridge transmits to the peer" == the peer is
    // willing to receive (peer-perspective: SendRecv or RecvOnly).
    assert!(EndpointDirection::SendRecv.is_sending());
    assert!(EndpointDirection::RecvOnly.is_sending());
    assert!(!EndpointDirection::SendOnly.is_sending());
    assert!(!EndpointDirection::Inactive.is_sending());
}

/// The wire-level counter counts EVERY datagram the RTP and RTCP sockets
/// receive — including non-RTP junk — independently of the media-plane
/// counter, which only counts validated RTP. This is the core property the
/// remote-network-failure signal relies on.
#[tokio::test]
async fn raw_recv_counts_datagrams_on_both_sockets() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 53400, 53500)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    let rtp_addr = ep.local_rtp_addr;
    let rtcp_addr = ep.rtcp_socket.local_addr().unwrap();
    let raw = Arc::clone(&ep.raw_recv);

    // Keep the receiver alive so the recv tasks' blocking sends complete.
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    ep.start_recv_tasks(tx);

    // Two non-RTP datagrams: one to the RTP socket, one to the RTCP socket.
    // Neither parses as RTP media, but both arrived on the wire.
    let sender = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let junk = [0xFFu8; 8];
    sender.send_to(&junk, rtp_addr).await.unwrap();
    sender.send_to(&junk, rtcp_addr).await.unwrap();

    // record() runs before the recv task forwards each datagram, so once we
    // have drained both from the channel we know both were counted.
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("recv task should forward the datagram")
            .expect("session channel stays open");
    }

    assert_eq!(raw.packets(), 2, "both datagrams counted at the wire");
    assert_eq!(raw.bytes(), 16);
    // The media-plane counter is untouched: nothing was parsed as RTP.
    assert_eq!(ep.stats.inbound_packets, 0);
}

/// Junk fed through the media path returns no packet and never bumps the
/// media counter — confirming `stats.inbound_*` is media-only, the
/// complement of the wire-level `raw_recv` counter.
#[tokio::test]
async fn handle_rtp_rejects_junk_without_counting_media() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 53500, 53600)
        .unwrap();
    let pair = pool.allocate_pair().await.unwrap();
    let mut ep = RtpEndpoint::new(EndpointId::new_v4(), EndpointDirection::SendRecv, pair);
    let source = ep.local_rtp_addr;

    let before = ep.stats.inbound_packets;
    // First byte 0xFF => RTP version 3 (invalid); header parse fails.
    let result = ep.handle_rtp(&[0xFFu8; 16], source);
    assert!(result.is_none(), "junk must not parse as RTP");
    assert_eq!(
        ep.stats.inbound_packets, before,
        "media counter only counts validated RTP"
    );
}

#[tokio::test]
async fn security_regression_same_key_preserves_replay_and_rollover() {
    let mut ep = mk_ts_endpoint(54000, 54100).await;
    let key = base64_encode(&[7; 30]);
    let offer = make_savp_sdp(30000, &key);
    ep.update_remote_sdp(&offer).unwrap();
    let mut tx = SrtpContext::from_sdes_key(&key).unwrap();
    let mut rtcp_tx = SrtcpContext::from_sdes_key(&key).unwrap();
    let source = "10.0.0.1:30000".parse().unwrap();
    let first = tx
        .protect(&RtpHeader::build(0, 65535, 0, 42, false, &[0xff; 160]))
        .unwrap();
    assert!(ep.handle_rtp(&first, source).is_some());
    let rolled = tx
        .protect(&RtpHeader::build(0, 0, 160, 42, false, &[0xff; 160]))
        .unwrap();
    assert!(ep.handle_rtp(&rolled, source).is_some());
    let rr = [0x80, 201, 0, 1, 0, 0, 0, 42];
    let old_rtcp = rtcp_tx.protect_rtcp(&rr).unwrap();
    assert!(
        ep.handle_rtcp(&old_rtcp, "10.0.0.1:30000".parse().unwrap())
            .1
            .is_some()
    );
    ep.update_remote_sdp(&offer).unwrap();
    assert!(ep.handle_rtp(&first, source).is_none());
    assert!(ep.handle_rtp(&rolled, source).is_none());
    assert!(
        ep.handle_rtcp(&old_rtcp, "10.0.0.1:30000".parse().unwrap())
            .1
            .is_none()
    );
    let next = tx
        .protect(&RtpHeader::build(0, 1, 320, 42, false, &[0xff; 160]))
        .unwrap();
    assert!(ep.handle_rtp(&next, source).is_some());
    let fresh = tx
        .protect(&RtpHeader::build(0, 1, 320, 43, false, &[0xff; 160]))
        .unwrap();
    assert!(ep.handle_rtp(&fresh, source).is_some());
}

#[tokio::test]
async fn security_regression_rekey_retires_old_rtcp_without_new_rtcp() {
    for new_rtp in [false, true] {
        let mut ep = mk_ts_endpoint(54000, 54100).await;
        let old = base64_encode(&[8; 30]);
        let new = base64_encode(&[9; 30]);
        ep.update_remote_sdp(&make_savp_sdp(30000, &old)).unwrap();
        ep.update_remote_sdp(&make_savp_sdp(30000, &new)).unwrap();
        if new_rtp {
            let mut tx = SrtpContext::from_sdes_key(&new).unwrap();
            let packet = tx
                .protect(&RtpHeader::build(0, 1, 0, 42, false, &[0xff; 160]))
                .unwrap();
            assert!(
                ep.handle_rtp(&packet, "10.0.0.1:30000".parse().unwrap())
                    .is_some()
            );
            assert!(ep.rekey_switchover.is_some());
        }
        ep.rekey_switchover = Some(Instant::now() - Duration::from_secs(1));
        let rr = [0x80, 201, 0, 1, 0, 0, 0, 42];
        let mut old_tx = SrtcpContext::from_sdes_key(&old).unwrap();
        assert!(
            ep.handle_rtcp(
                &old_tx.protect_rtcp(&rr).unwrap(),
                "10.0.0.1:30000".parse().unwrap()
            )
            .1
            .is_none()
        );
        let mut new_tx = SrtcpContext::from_sdes_key(&new).unwrap();
        assert!(
            ep.handle_rtcp(
                &new_tx.protect_rtcp(&rr).unwrap(),
                "10.0.0.1:30000".parse().unwrap()
            )
            .1
            .is_some()
        );
    }
}

#[tokio::test]
async fn security_regression_invalid_secure_sdp_is_transactional() {
    let mut ep = mk_ts_endpoint(54000, 54100).await;
    let key = base64_encode(&[10; 30]);
    let valid = make_savp_sdp(30000, &key);
    ep.update_remote_sdp(&valid).unwrap();
    let previous_addr = ep.remote_rtp_addr;
    for invalid in [
        make_savp_sdp(40000, "broken"),
        make_savp_sdp(40000, &key).replace("AES_CM_128_HMAC_SHA1_80", "UNSUPPORTED"),
        make_savp_sdp(40000, &key)
            .lines()
            .filter(|line| !line.starts_with("a=crypto:"))
            .collect::<Vec<_>>()
            .join("\r\n"),
        make_sdp_with_mux(40000, true),
    ] {
        assert!(ep.update_remote_sdp(&invalid).is_err());
        assert_eq!(ep.remote_rtp_addr, previous_addr);
        assert_eq!(ep.srtp_rx_key_b64.as_deref(), Some(key.as_str()));
        if invalid.contains("RTP/SAVP") {
            assert!(sdp::parse_sdp(&invalid).validate_plain_transport().is_err());
        }
    }
}

#[tokio::test]
async fn security_regression_foreign_rtp_and_rtcp_cannot_mutate_a_call() {
    let mut ep = mk_ts_endpoint(54000, 54100).await;
    ep.source_networks = Arc::from([]);
    ep.update_remote_sdp(&make_sdp_with_mux(30000, true))
        .unwrap();
    let expected = ep.remote_rtp_addr.unwrap();
    let allowed = SocketAddr::new(expected.ip(), 31000);
    let foreign = SocketAddr::new(expected.ip(), 32000);
    let packet = RtpHeader::build(0, 1, 0, 42, false, &[0xff; 160]);
    assert!(
        ep.handle_rtp(&packet, "192.0.2.99:31000".parse().unwrap())
            .is_none()
    );
    assert!(ep.handle_rtp(&packet, allowed).is_some());
    assert!(ep.addr_locked);
    let bad = RtpHeader::build(0, 2, 160, 99, false, &[0xff; 160]);
    assert!(ep.handle_rtp(&bad, foreign).is_none());
    assert_eq!(ep.remote_ssrc, Some(42));
    assert_eq!(ep.remote_rtp_addr, Some(allowed));
    let bye = [0x81, 203, 0, 1, 0, 0, 0, 42];
    assert!(ep.handle_rtcp(&bye, foreign).1.is_none());
    assert!(ep.handle_rtcp(&bye, allowed).0.is_some());
    let mut invalid = packet.clone();
    invalid[0] |= 0x20;
    *invalid.last_mut().unwrap() = 0;
    assert!(ep.handle_rtp(&invalid, allowed).is_none());
    let unknown_pt = RtpHeader::build(88, 3, 320, 99, false, &[0; 160]);
    assert!(ep.handle_rtp(&unknown_pt, allowed).is_none());
}

#[tokio::test]
async fn security_regression_separate_rtcp_learns_an_independent_nat_port() {
    let mut ep = mk_ts_endpoint(54000, 54100).await;
    let offer = make_sdp_with_mux(30000, false) + "a=rtcp:30009\r\n";
    ep.update_remote_sdp(&offer).unwrap();
    assert_eq!(ep.remote_rtcp_addr.unwrap().port(), 30009);
    let ip = ep.remote_rtp_addr.unwrap().ip();
    let rr = [0x80, 201, 0, 1, 0, 0, 0, 42];
    let malformed = [&rr[..], &[0x80, 201, 0, 1][..]].concat();
    let rtcp = SocketAddr::new(ip, 41000);
    assert!(ep.handle_rtcp(&malformed, rtcp).1.is_none());
    assert_eq!(ep.remote_rtcp_addr.unwrap().port(), 30009);
    assert!(ep.handle_rtcp(&rr, rtcp).1.is_some());
    let packet = RtpHeader::build(0, 1, 0, 42, false, &[0xff; 160]);
    assert!(ep.handle_rtp(&packet, SocketAddr::new(ip, 40000)).is_some());
    assert_eq!(ep.remote_rtcp_addr, Some(rtcp));
    assert!(ep.handle_rtcp(&rr, SocketAddr::new(ip, 41001)).1.is_none());
}

#[tokio::test]
async fn transfer_cancels_receive_tasks_with_a_full_packet_queue() {
    let mut ep = mk_ts_endpoint(54000, 54100).await;
    let (sender, mut receiver) = mpsc::channel(1);
    ep.start_recv_tasks(sender);
    let bound = UdpSocket::bind("127.0.0.1:0").await;
    let socket = bound.unwrap();
    let data = RtpHeader::build(0, 1, 0, 42, false, &[0xff; 160]);
    for _ in 0..8 {
        let sent = socket.send_to(&data, ep.local_rtp_addr).await;
        sent.unwrap();
    }
    let observed = tokio::time::timeout(Duration::from_secs(1), async {
        while ep.raw_recv.channel_overflows() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(observed.is_ok());
    let stopped = tokio::time::timeout(Duration::from_millis(250), ep.stop_recv_tasks()).await;
    assert!(stopped.is_ok());
    assert!(receiver.try_recv().is_ok());
}

#[tokio::test]
async fn double_check_osrtp_cannot_downgrade_after_a_secure_answer() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 55300, 55400)
        .unwrap();
    let allocated = pool.allocate_pair().await;
    let (mut endpoint, _) = RtpEndpoint::create_offer(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        allocated.unwrap(),
        "127.0.0.1".parse().unwrap(),
        &[
            crate::media::sdp::CODEC_PCMU,
            crate::media::sdp::CODEC_TELEPHONE_EVENT,
        ],
        RtpMediaSecurity::OptionalSrtp,
        tokio::sync::mpsc::channel(1).0,
    )
    .unwrap();
    let key = base64_encode(&[9; 30]);
    let secure = make_savp_sdp(20000, &key);
    endpoint.accept_answer(&secure).unwrap();
    let transmit_key = endpoint.srtp_tx_key_b64.clone();
    let plain = make_sdp_with_mux(30000, true);
    assert!(
        endpoint.accept_answer(&plain).is_err(),
        "opportunistic plaintext fallback is only valid before SRTP is established"
    );
    assert_eq!(endpoint.srtp_tx_key_b64, transmit_key);
    assert_eq!(endpoint.remote_rtp_addr.unwrap().port(), 20000);
    assert!(endpoint.srtp_tx.is_some() && endpoint.srtp_rx.is_some());
    assert!(endpoint.srtcp_tx.is_some() && endpoint.srtcp_rx.is_some());
}

async fn trusted_rtp_test_pair(
    symmetric_rtp: bool,
    security: RtpMediaSecurity,
) -> (RtpEndpoint, RtpEndpoint, mpsc::Receiver<InboundPacket>) {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 58000, 58100)
        .unwrap();
    let (tx, rx) = mpsc::channel(16);
    let (mut caller, offer) = RtpEndpoint::create_offer_with_rtp_mode(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        pool.allocate_pair().await.unwrap(),
        "127.0.0.1".parse().unwrap(),
        &[sdp::CODEC_PCMU, sdp::CODEC_TELEPHONE_EVENT],
        security,
        tx.clone(),
        symmetric_rtp,
    )
    .unwrap();
    let (callee, answer) = RtpEndpoint::from_offer_with_codec_and_rtp_mode(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        &offer,
        pool.allocate_pair().await.unwrap(),
        "127.0.0.1".parse().unwrap(),
        tx,
        None,
        symmetric_rtp,
    )
    .unwrap();
    caller.accept_answer(&answer).unwrap();
    (caller, callee, rx)
}

fn trusted_rtp_test_packet() -> RoutedRtpPacket {
    RoutedRtpPacket {
        source_endpoint_id: EndpointId::new_v4(),
        payload_type: 0,
        sequence_number: 1,
        timestamp: 160,
        ssrc: 42,
        marker: false,
        payload: vec![0xff; 160],
    }
}

#[tokio::test]
async fn trusted_rtp_fresh_peers_send_before_either_receives_rtp() {
    for security in [RtpMediaSecurity::PlainRtp, RtpMediaSecurity::Srtp] {
        let (mut caller, mut callee, mut packets) = trusted_rtp_test_pair(false, security).await;
        let metrics = Metrics::new();
        let packet = trusted_rtp_test_packet();
        if security == RtpMediaSecurity::Srtp {
            assert!(
                caller
                    .handle_rtp(&make_rtp_packet(99), callee.local_rtp_addr)
                    .is_none()
            );
            assert!(
                callee
                    .handle_rtp(&make_rtp_packet(99), caller.local_rtp_addr)
                    .is_none()
            );
        }
        assert!(caller.write_rtp(&packet, &metrics).await.unwrap().is_some());
        assert!(callee.write_rtp(&packet, &metrics).await.unwrap().is_some());
        assert_eq!(caller.remote_ssrc, None);
        assert_eq!(callee.remote_ssrc, None);
        assert_eq!(caller.stats.inbound_packets, 0);
        assert_eq!(callee.stats.inbound_packets, 0);
        assert!(caller.maybe_send_rtcp(&metrics).await.unwrap().is_none());
        assert!(callee.maybe_send_rtcp(&metrics).await.unwrap().is_none());

        for _ in 0..2 {
            let received = tokio::time::timeout(Duration::from_secs(2), packets.recv())
                .await
                .unwrap()
                .unwrap();
            let endpoint = if received.endpoint_id == caller.id {
                &mut caller
            } else {
                assert_eq!(received.endpoint_id, callee.id);
                &mut callee
            };
            assert!(
                endpoint
                    .handle_rtp_at(&received.data, received.source, received.recv_at)
                    .is_some()
            );
        }
        assert_eq!(caller.remote_ssrc, Some(callee.our_ssrc));
        assert_eq!(callee.remote_ssrc, Some(caller.our_ssrc));
        assert_eq!(caller.remote_rtp_addr, Some(callee.local_rtp_addr));
        assert_eq!(callee.remote_rtp_addr, Some(caller.local_rtp_addr));
        assert_eq!(caller.stats.inbound_packets, 1);
        assert_eq!(callee.stats.inbound_packets, 1);
    }
}

#[tokio::test]
async fn trusted_rtp_default_fresh_private_peers_still_wait_for_inbound() {
    let (mut caller, mut callee, mut packets) =
        trusted_rtp_test_pair(true, RtpMediaSecurity::PlainRtp).await;
    let metrics = Metrics::new();
    let packet = trusted_rtp_test_packet();
    assert!(caller.write_rtp(&packet, &metrics).await.unwrap().is_none());
    assert!(callee.write_rtp(&packet, &metrics).await.unwrap().is_none());
    assert_eq!(caller.stats.outbound_packets, 0);
    assert_eq!(callee.stats.outbound_packets, 0);
    assert!(packets.try_recv().is_err());
}

#[tokio::test]
async fn trusted_rtp_pins_rtp_and_separate_rtcp_after_direction_reset() {
    let pool = crate::net::socket_pool::SocketPool::new("127.0.0.1".parse().unwrap(), 58000, 58100)
        .unwrap();
    let (tx, _rx) = mpsc::channel(16);
    let offer =
        make_sdp_with_mux(30000, false).replace("10.0.0.1", "127.0.0.1") + "a=rtcp:30009\r\n";
    let (mut caller, _) = RtpEndpoint::from_offer_with_codec_and_rtp_mode(
        EndpointId::new_v4(),
        EndpointDirection::SendRecv,
        &offer,
        pool.allocate_pair().await.unwrap(),
        "127.0.0.1".parse().unwrap(),
        tx,
        None,
        false,
    )
    .unwrap();
    caller.source_networks = vec!["0.0.0.0/0".parse().unwrap()].into();
    let expected_rtp = caller.remote_rtp_addr.unwrap();
    let expected_rtcp = caller.remote_rtcp_addr.unwrap();
    let foreign_rtp = SocketAddr::new(expected_rtp.ip(), expected_rtp.port() + 10);
    let foreign_rtcp = SocketAddr::new(expected_rtcp.ip(), expected_rtcp.port() + 10);
    let rr = [0x80, 201, 0, 1, 0, 0, 0, 42];
    for _ in 0..2 {
        assert!(
            caller
                .handle_rtp(&make_rtp_packet(42), foreign_rtp)
                .is_none()
        );
        assert!(
            caller
                .handle_rtp(&make_rtp_packet(42), "127.0.0.2:30000".parse().unwrap())
                .is_none()
        );
        assert!(caller.handle_rtcp(&rr, foreign_rtcp).1.is_none());
        assert_eq!(caller.remote_rtp_addr, Some(expected_rtp));
        assert_eq!(caller.remote_rtcp_addr, Some(expected_rtcp));
        assert!(
            caller
                .handle_rtp(&make_rtp_packet(42), expected_rtp)
                .is_some()
        );
        assert!(caller.handle_rtcp(&rr, expected_rtcp).1.is_some());
        caller.reset_addr_lock();
    }
    assert!(!caller.symmetric_rtp);
}

#[tokio::test]
async fn trusted_rtp_reinvite_preserves_mode_and_pins_new_mux_tuple() {
    let (mut caller, callee, _) = trusted_rtp_test_pair(false, RtpMediaSecurity::PlainRtp).await;
    let old = callee.local_rtp_addr;
    let offer = make_sdp_with_mux(old.port() + 20, true).replace("10.0.0.1", "127.0.0.1");
    caller
        .update_remote_sdp_with_rtp_mode(&offer, None)
        .unwrap();
    let expected = sdp::parse_sdp(&offer).remote_addr.unwrap();
    assert!(!caller.symmetric_rtp);
    assert!(caller.outbound_rtp_is_ready());
    assert_eq!(caller.remote_ssrc, None);
    let rr = [0x80, 201, 0, 1, 0, 0, 0, 42];
    assert!(caller.handle_rtp(&make_rtp_packet(42), old).is_none());
    assert!(caller.handle_rtcp(&rr, old).1.is_none());
    assert!(caller.handle_rtcp(&rr, expected).1.is_some());
    assert_eq!(
        caller.remote_ssrc, None,
        "RTCP must not invent RTP identity"
    );
    assert!(caller.handle_rtp(&make_rtp_packet(42), expected).is_some());
    assert_eq!(caller.remote_rtp_addr, Some(expected));
    assert_eq!(caller.remote_rtcp_addr, Some(expected));
}

#[tokio::test]
async fn trusted_rtp_mode_changes_only_with_successful_remote_sdp() {
    let (mut caller, callee, _) = trusted_rtp_test_pair(false, RtpMediaSecurity::PlainRtp).await;
    let previous = caller.remote_rtp_addr;
    assert!(
        caller
            .accept_answer_with_rtp_mode("invalid", Some(true))
            .is_err()
    );
    assert!(
        caller
            .update_remote_sdp_with_rtp_mode("invalid", Some(true))
            .is_err()
    );
    assert!(!caller.symmetric_rtp);
    assert_eq!(caller.remote_rtp_addr, previous);
    let answer =
        make_sdp_with_mux(callee.local_rtp_addr.port(), false).replace("10.0.0.1", "127.0.0.1");
    caller
        .accept_answer_with_rtp_mode(&answer, Some(true))
        .unwrap();
    assert!(caller.symmetric_rtp);
    assert!(!caller.outbound_rtp_is_ready());
    let nat = SocketAddr::new(
        callee.local_rtp_addr.ip(),
        callee.local_rtp_addr.port() + 10,
    );
    assert!(caller.handle_rtp(&make_rtp_packet(42), nat).is_some());
    assert_eq!(caller.remote_rtp_addr, Some(nat));

    caller
        .update_remote_sdp_with_rtp_mode(&answer, Some(false))
        .unwrap();
    assert!(!caller.symmetric_rtp);
    assert!(caller.outbound_rtp_is_ready());
    assert_eq!(caller.remote_ssrc, None);
    assert!(caller.handle_rtp(&make_rtp_packet(42), nat).is_none());
    caller
        .update_remote_sdp_with_rtp_mode(&answer, Some(true))
        .unwrap();
    assert!(caller.symmetric_rtp);
    assert!(!caller.outbound_rtp_is_ready());
    assert!(caller.handle_rtp(&make_rtp_packet(42), nat).is_some());
}
