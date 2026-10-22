use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Derive the RTCP address from an RTP address (same IP, port + 1).
/// Returns None if the RTP port is 65535 (overflow).
fn rtcp_addr_from_rtp(rtp_addr: SocketAddr) -> Option<SocketAddr> {
    rtp_addr
        .port()
        .checked_add(1)
        .map(|p| SocketAddr::new(rtp_addr.ip(), p))
}

use super::endpoint::{EndpointConfig, InboundPacket, RoutedRtpPacket};
use super::stats::{EndpointStats, RawRecvCounters};
use crate::control::protocol::{
    EndpointDirection, EndpointDirectionUpdate, EndpointId, EndpointState,
};
use crate::media::rtcp::{self, RtcpStats};
use crate::media::rtp::RtpHeader;
use crate::media::sdp::{self, SdpCodec, SdpCrypto};
use crate::media::srtp::{MAX_SRTP_PACKETS_PER_MASTER_KEY, SrtcpContext, SrtpContext};
use crate::metrics::Metrics;
use crate::net::address_policy::is_public_address;
use crate::net::socket_pool::SocketPair;

/// Build inbound SRTP and SRTCP contexts from a remote SDES attribute.
///
/// RFC 4568 uses one lifetime value for both media types. SRTCP applies its
/// stricter 2^31 packet limit inside `SrtcpContext`.
fn remote_srtp_contexts(crypto: &SdpCrypto) -> anyhow::Result<(SrtpContext, SrtcpContext)> {
    let packet_lifetime = remote_srtp_packet_lifetime(crypto);
    let srtp = SrtpContext::from_sdes_key_with_lifetime(&crypto.key_b64, packet_lifetime)?;
    let srtcp = SrtcpContext::from_sdes_key_with_lifetime(&crypto.key_b64, packet_lifetime)?;
    Ok((srtp, srtcp))
}

fn remote_srtp_packet_lifetime(crypto: &SdpCrypto) -> u64 {
    crypto
        .key_lifetime_packets
        .unwrap_or(MAX_SRTP_PACKETS_PER_MASTER_KEY)
}

/// A plain RTP (optionally SRTP) endpoint
pub struct RtpEndpoint {
    pub id: EndpointId,
    pub config: EndpointConfig,
    pub state: EndpointState,
    pub stats: EndpointStats,
    /// Wire-level inbound datagram counters: ALL datagrams the RTP and RTCP
    /// sockets deliver, before parse/decrypt. Shared with the recv tasks, which
    /// increment it. Diverging from `stats.inbound_*` (validated RTP media
    /// only) while this climbs means the peer's path is alive but producing no
    /// media — for plain RTP, RTCP keepalives keep this moving during silence.
    pub raw_recv: Arc<RawRecvCounters>,

    pub rtp_socket: Arc<UdpSocket>,
    pub rtcp_socket: Arc<UdpSocket>,
    pub local_rtp_addr: SocketAddr,
    pub remote_rtp_addr: Option<SocketAddr>,
    pub remote_rtcp_addr: Option<SocketAddr>,
    pub source_networks: Arc<[ipnet::IpNet]>,
    rtcp_addr_locked: bool,
    /// SDP tuple policy, changed only together with an accepted remote SDP.
    symmetric_rtp: bool,

    /// Our SSRC for outgoing RTP
    pub our_ssrc: u32,
    /// Remote SSRC (learned from first received packet)
    pub remote_ssrc: Option<u32>,

    /// Negotiated codecs
    pub codecs: Vec<SdpCodec>,
    /// The codec we're currently sending
    pub send_codec: Option<SdpCodec>,
    /// Clock rate of the inbound (receive) audio codec, for RTCP jitter calculation
    recv_clock_rate: u32,
    /// Telephone-event payload type (for DTMF)
    pub telephone_event_pt: Option<u8>,
    /// Negotiated telephone-event (RFC 4733) clock. DTMF event durations and
    /// timestamps are expressed in this clock, independent of the audio codec
    /// clock (`send_codec`). Defaults to the 8000 SIP convention.
    pub telephone_event_clock_rate: u32,

    /// RTCP statistics
    pub rtcp_stats: RtcpStats,
    /// Last time we sent RTCP
    pub last_rtcp_sent: Instant,

    /// Outgoing sequence number
    pub seq_no: u16,
    /// Last outbound RTP timestamp (for RTCP SR). This is the wire timestamp,
    /// owned by this destination — not a copy of a source packet's timestamp.
    pub last_rtp_timestamp: u32,

    /// Destination-owned outbound RTP timestamp timeline. Set after the first
    /// successful write_rtp so subsequent packets can advance from a known
    /// reference instead of inheriting whatever the source last sent.
    last_outbound_ts: Option<u32>,
    /// Source endpoint of the last packet we wrote. Used to detect source
    /// changes (mixer↔passthrough, file↔normal, source A↔source B) so we
    /// can preserve the destination's RTP timeline across the switch.
    last_source_id: Option<EndpointId>,
    /// Source's RTP timestamp at the last packet we wrote (matched to
    /// `last_source_id`). Lets us compute a delta within the same source.
    last_source_ts: Option<u32>,
    /// Smoothed packet-duration estimate in RTP timestamp units, learned
    /// from recent same-source deltas. Used as the bump on source changes
    /// or discontinuity clamps. Falls back to `clock_rate / 50` (20ms) if
    /// no sane samples have been seen yet.
    learned_step: Option<u32>,
    /// Constant wire timestamp for the in-progress RFC 4733 telephone-event
    /// (DTMF) event. All packets of one event share a single timestamp, so we
    /// anchor it once on the marker packet and hold it across the redundant
    /// and continuation packets — even while normal audio is interleaved on
    /// the same SSRC. Re-anchored on each new event (next marker packet).
    dtmf_wire_ts: Option<u32>,

    /// SRTP context for outgoing packets (None = plain RTP)
    srtp_tx: Option<SrtpContext>,
    /// SRTP context for incoming packets
    srtp_rx: Option<SrtpContext>,

    /// New SRTP RX context during rekey transition period
    srtp_rx_new: Option<SrtpContext>,
    /// When to force-switch to the new SRTP RX context
    rekey_switchover: Option<Instant>,
    /// Base64 SDES key currently installed in srtp_rx — used to skip spurious
    /// rekeys when a re-INVITE echoes back the same key (otherwise a fresh
    /// context with ROC=0 would overwrite the live one with valid ROC state).
    srtp_rx_key_b64: Option<String>,
    /// Base64 SDES key currently installed in srtp_tx — preserved so we can
    /// re-emit the same key in a re-INVITE answer (peer is still using it to
    /// decrypt our packets, so the answer must repeat it).
    srtp_tx_key_b64: Option<String>,
    /// Whether the initial offer used RFC 8643 opportunistic SRTP, allowing a
    /// plain-RTP answer to explicitly decline the offered crypto.
    srtp_optional: bool,

    /// SRTCP context for outgoing RTCP (None = plain RTCP)
    srtcp_tx: Option<SrtcpContext>,
    /// SRTCP context for incoming RTCP
    srtcp_rx: Option<SrtcpContext>,
    /// New SRTCP RX context during rekey transition period
    srtcp_rx_new: Option<SrtcpContext>,

    /// Whether rtcp-mux was negotiated (RTCP on same port as RTP)
    pub rtcp_mux: bool,

    /// Whether a validated media packet has latched the exact remote RTP tuple.
    addr_locked: bool,
    /// Packets received before this time cannot establish the next RTP tuple.
    /// This prevents queued pre-negotiation datagrams from latching after a
    /// re-INVITE or direction reset is applied by the session task.
    rtp_latch_reset_at: Instant,
    /// Equivalent reset barrier for a dedicated RTCP socket.
    rtcp_latch_reset_at: Instant,

    /// Direction control mode:
    /// - Auto: follow SDP direction from re-INVITEs (endpoint.rtp.reinvite)
    /// - Manual: explicit override from endpoint.update_direction
    direction_auto: bool,
    offer_codec_constrained: bool,
    pub opus_receive_profile: sdp::OpusProfile,
    /// Most recently advertised remote SDP direction mapped into local direction.
    last_remote_direction: Option<EndpointDirection>,

    /// Cancellation token for cooperative recv task shutdown
    cancel_token: CancellationToken,
    /// Recv task handles
    recv_tasks: Vec<tokio::task::JoinHandle<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpMediaSecurity {
    PlainRtp,
    OptionalSrtp,
    Srtp,
}

impl RtpEndpoint {
    pub fn new(id: EndpointId, direction: EndpointDirection, socket_pair: SocketPair) -> Self {
        let latch_reset_at = Instant::now();
        Self {
            id,
            config: EndpointConfig { direction },
            state: EndpointState::New,
            stats: EndpointStats::new(),
            raw_recv: Arc::new(RawRecvCounters::default()),
            rtp_socket: Arc::new(socket_pair.rtp_socket),
            rtcp_socket: Arc::new(socket_pair.rtcp_socket),
            local_rtp_addr: socket_pair.rtp_addr,

            remote_rtp_addr: None,
            remote_rtcp_addr: None,
            source_networks: crate::config::default_rtp_source_networks().into(),
            rtcp_addr_locked: false,
            symmetric_rtp: true,
            our_ssrc: rand::random(),
            remote_ssrc: None,
            codecs: Vec::new(),
            send_codec: None,
            recv_clock_rate: 8000,
            telephone_event_pt: None,
            telephone_event_clock_rate: 8000,
            rtcp_stats: RtcpStats::new(),
            last_rtcp_sent: Instant::now(),
            seq_no: rand::random(),
            last_rtp_timestamp: 0,
            last_outbound_ts: None,
            last_source_id: None,
            last_source_ts: None,
            learned_step: None,
            dtmf_wire_ts: None,
            srtp_tx: None,
            srtp_rx: None,
            srtp_rx_new: None,
            rekey_switchover: None,
            srtp_rx_key_b64: None,
            srtp_tx_key_b64: None,
            srtp_optional: false,
            srtcp_tx: None,
            srtcp_rx: None,
            srtcp_rx_new: None,
            rtcp_mux: false,
            addr_locked: false,
            rtp_latch_reset_at: latch_reset_at,
            rtcp_latch_reset_at: latch_reset_at,
            // Auto mode tracks remote SDP direction. An explicit non-default
            // direction at creation is treated as a manual override, so the
            // user's choice survives the initial offer/answer exchange.
            direction_auto: matches!(direction, EndpointDirection::SendRecv),
            offer_codec_constrained: false,
            opus_receive_profile: sdp::OpusProfile::advertised_default(),
            last_remote_direction: None,
            cancel_token: CancellationToken::new(),
            recv_tasks: Vec::new(),
        }
    }

    pub fn set_direction_override(&mut self, update: EndpointDirectionUpdate) {
        if let Some(dir) = update.as_direction() {
            self.config.direction = dir;
            self.direction_auto = false;
        } else {
            self.direction_auto = true;
            self.config.direction = self
                .last_remote_direction
                .unwrap_or(EndpointDirection::SendRecv);
        }
    }

    /// Rotate the outbound SSRC and reset the outbound RTP timeline.
    ///
    /// Used on hold→unhold transitions to give the receiver a fresh stream to
    /// re-anchor its jitter buffer against. Per RFC 3550, a new SSRC SHOULD
    /// start with random seq/timestamp bases, so the peer treats it as an
    /// independent stream rather than a continuation of the prior timeline.
    /// `last_source_id`/`last_source_ts` are also cleared so the next outbound
    /// packet seeds from the new random anchor with a marker bit set (via
    /// `advance_outbound_timeline`'s "first packet" arm).
    pub fn bump_outbound_ssrc(&mut self) {
        let prev = self.our_ssrc;
        self.our_ssrc = rand::random();
        self.seq_no = rand::random();
        let new_ts: u32 = rand::random();
        self.last_outbound_ts = None;
        self.last_source_id = None;
        self.last_source_ts = None;
        self.dtmf_wire_ts = None;
        self.last_rtp_timestamp = new_ts;
        // Receiver reports are keyed to our outbound SSRC. Never carry their
        // counters across the fresh stream we are about to advertise.
        self.rtcp_stats.reset_remote_receiver_report();

        // A new SSRC starts a fresh SRTP stream on the wire: the
        // peer (re-)initialises its per-SSRC rollover counter (ROC) at 0 when it
        // first sees the new SSRC. Per-SSRC TX state (RFC 3711 §3.2.1) makes the
        // new SSRC start at ROC 0 on its own. Retired stream state stays tracked
        // for this key so an SSRC cannot regain packet lifetime by rotating away
        // and later returning; the context bounds the number of tracked SSRCs.
        //
        // (Historically this was load-bearing: when ROC was keyed globally, the
        // stale `highest_seq` could spuriously bump ROC on the new SSRC's first
        // packet so the auth tag — which covers the ROC — failed at the peer,
        // making EVERY outbound SRTP packet drop. That was the one-way-audio seen
        // after a hold long enough to drive the direction back through
        // recvonly→sendrecv. Per-SSRC state removes that failure mode; this reset
        // is now unnecessary.)
        //
        // SRTCP TX index is intentionally NOT reset: the index travels on the
        // wire and the IV is keyed by (ssrc, wire-index), so a new SSRC stays
        // decryptable, and keeping the index monotonic avoids tripping the
        // peer's SRTCP replay window.
        debug!(
            endpoint_id = %self.id,
            prev_ssrc = prev,
            new_ssrc = self.our_ssrc,
            "RTP outbound SSRC rotated"
        );
    }

    /// Start recv tasks for RTP and RTCP sockets
    pub fn start_recv_tasks(&mut self, packet_tx: mpsc::Sender<InboundPacket>) {
        // RTP recv task
        let rtp_socket = Arc::clone(&self.rtp_socket);
        let endpoint_id = self.id;
        let tx = packet_tx.clone();
        let token = self.cancel_token.clone();
        let raw_recv = Arc::clone(&self.raw_recv);
        self.recv_tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let mut last_recv_at: Option<Instant> = None;
            let exit_reason;
            loop {
                tokio::select! {
                    result = rtp_socket.recv_from(&mut buf) => {
                        match result {
                            Ok((n, source)) => {
                                let recv_at = Instant::now();
                                let recv_gap =
                                    last_recv_at.map(|last| recv_at.saturating_duration_since(last));
                                last_recv_at = Some(recv_at);
                                // Wire-level count: every datagram on the RTP
                                // socket, before parse/decrypt drops invalid or
                                // non-RTP traffic.
                                raw_recv.record(n);
                                raw_recv.record_recv_diagnostics(recv_gap, tx.capacity());
                                let packet = InboundPacket {
                                    endpoint_id,
                                    source,
                                    data: buf[..n].to_vec(),
                                    recv_at,
                                    is_rtcp: false,
                                    local: None,
                                };
                                raw_recv.record_enqueue_wait(Duration::ZERO);
                                match tx.try_send(packet) {
                                    Ok(()) => {},
                                    Err(mpsc::error::TrySendError::Full(_)) => raw_recv.record_channel_overflow(),
                                    Err(mpsc::error::TrySendError::Closed(_)) => {
                                        exit_reason = "session channel closed";
                                        break;
                                    }
                                }
                            }
                            Err(e) => {
                                // ECONNREFUSED can arrive on Linux when a previous
                                // send_to triggered ICMP port-unreachable.  This is
                                // transient and must not kill the recv task.
                                debug!(endpoint_id = %endpoint_id, error = %e, "RTP recv transient error, continuing");
                                continue;
                            }
                        }
                    }
                    _ = token.cancelled() => {
                        exit_reason = "cancelled";
                        break;
                    }
                }
            }
            let refs = Arc::strong_count(&rtp_socket);
            info!(endpoint_id = %endpoint_id, reason = exit_reason, arc_refs = refs, "RTP recv task exiting");
        }));

        // RTCP recv task
        let rtcp_socket = Arc::clone(&self.rtcp_socket);
        let endpoint_id = self.id;
        let token = self.cancel_token.clone();
        let raw_recv = Arc::clone(&self.raw_recv);
        self.recv_tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let mut last_recv_at: Option<Instant> = None;
            let exit_reason;
            loop {
                tokio::select! {
                    result = rtcp_socket.recv_from(&mut buf) => {
                        match result {
                            Ok((n, source)) => {
                                let recv_at = Instant::now();
                                let recv_gap =
                                    last_recv_at.map(|last| recv_at.saturating_duration_since(last));
                                last_recv_at = Some(recv_at);
                                // Count RTCP datagrams into the same wire-level
                                // tally: for plain RTP these are the peer's
                                // liveness keepalives during media silence.
                                raw_recv.record(n);
                                raw_recv.record_recv_diagnostics(recv_gap, packet_tx.capacity());
                                let packet = InboundPacket {
                                    endpoint_id,
                                    source,
                                    data: buf[..n].to_vec(),
                                    recv_at,
                                    is_rtcp: true,
                                    local: None,
                                };
                                raw_recv.record_enqueue_wait(Duration::ZERO);
                                match packet_tx.try_send(packet) {
                                    Ok(()) => {},
                                    Err(mpsc::error::TrySendError::Full(_)) => raw_recv.record_channel_overflow(),
                                    Err(mpsc::error::TrySendError::Closed(_)) => {
                                        exit_reason = "session channel closed";
                                        break;
                                    }
                                }
                            }
                            Err(e) => {
                                debug!(endpoint_id = %endpoint_id, error = %e, "RTCP recv transient error, continuing");
                                continue;
                            }
                        }
                    }
                    _ = token.cancelled() => {
                        exit_reason = "cancelled";
                        break;
                    }
                }
            }
            debug!(endpoint_id = %endpoint_id, reason = exit_reason, "RTCP recv task exiting");
        }));
    }

    /// Create from a remote SDP offer, returning our SDP answer.
    /// `socket_pair` is consumed here. On SRTP init failure, the sockets are dropped
    /// (ports released back to OS). The SocketPool wraps its counter so these ports
    /// will be available for future allocations.
    #[allow(dead_code)] // Source-free constructor remains part of the library API.
    pub fn from_offer(
        id: EndpointId,
        direction: EndpointDirection,
        offer_sdp: &str,
        socket_pair: SocketPair,
        bind_ip: std::net::IpAddr,
        packet_tx: mpsc::Sender<InboundPacket>,
    ) -> anyhow::Result<(Self, String)> {
        Self::from_offer_with_codec(
            id,
            direction,
            offer_sdp,
            socket_pair,
            bind_ip,
            packet_tx,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_offer_with_codec_and_rtp_mode(
        id: EndpointId,
        direction: EndpointDirection,
        offer_sdp: &str,
        socket_pair: SocketPair,
        bind_ip: std::net::IpAddr,
        packet_tx: mpsc::Sender<InboundPacket>,
        codec: Option<&str>,
        symmetric_rtp: bool,
    ) -> anyhow::Result<(Self, String)> {
        let (mut endpoint, answer) = Self::from_offer_with_codec(
            id,
            direction,
            offer_sdp,
            socket_pair,
            bind_ip,
            packet_tx,
            codec,
        )?;
        endpoint.symmetric_rtp = symmetric_rtp;
        Ok((endpoint, answer))
    }

    pub fn from_offer_with_codec(
        id: EndpointId,
        direction: EndpointDirection,
        offer_sdp: &str,
        socket_pair: SocketPair,
        bind_ip: std::net::IpAddr,
        packet_tx: mpsc::Sender<InboundPacket>,
        codec: Option<&str>,
    ) -> anyhow::Result<(Self, String)> {
        let parsed = sdp::parse_sdp(offer_sdp);
        parsed.validate_plain_offer()?;

        let mut endpoint = Self::new(id, direction, socket_pair);

        if let Some(dir) = parsed
            .direction
            .as_deref()
            .and_then(endpoint_direction_from_sdp)
        {
            endpoint.last_remote_direction = Some(dir);
            if endpoint.direction_auto {
                endpoint.config.direction = dir;
            }
        }

        // Set remote address from SDP
        endpoint.remote_rtp_addr = parsed.remote_addr;
        endpoint.rtcp_mux = parsed.rtcp_mux;
        if let Some(addr) = parsed.remote_addr {
            if parsed.rtcp_mux {
                endpoint.remote_rtcp_addr = Some(addr);
            } else {
                endpoint.remote_rtcp_addr =
                    parsed.remote_rtcp_addr.or_else(|| rtcp_addr_from_rtp(addr));
            }
        }

        endpoint.telephone_event_pt = parsed.telephone_event_pt;
        endpoint.telephone_event_clock_rate = parsed.telephone_event_clock_rate.unwrap_or(8000);

        // Pick the highest-quality offered codec as our send codec (rather than
        // the offerer's first-listed preference), and learn the receive clock rate.
        endpoint.send_codec = if let Some(name) = codec {
            Some(
                parsed
                    .codecs
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(name) && c.name != "telephone-event")
                    .ok_or_else(|| anyhow::anyhow!("Requested audio codec is absent from offer"))?
                    .clone(),
            )
        } else {
            crate::media::sdp::select_answer_codec(&parsed.codecs).cloned()
        };
        endpoint.recv_clock_rate = endpoint
            .send_codec
            .as_ref()
            .map(|c| c.clock_rate)
            .unwrap_or(8000);

        let telephone = sdp::select_telephone_event_codec(&parsed.codecs, endpoint.recv_clock_rate);
        endpoint.telephone_event_pt = telephone.map(|codec| codec.pt);
        endpoint.telephone_event_clock_rate =
            telephone.map(|codec| codec.clock_rate).unwrap_or(8000);
        // Commit to a single media codec and a single telephone-event mapping.
        // This endpoint decodes ALL inbound media as send_codec (see
        // endpoint_audio_codec) and tracks one RFC 4733 PT/clock. Advertising
        // additional audio or telephone-event mappings would let the peer send a
        // payload we cannot classify correctly.
        endpoint.codecs = endpoint
            .send_codec
            .iter()
            .cloned()
            .chain(
                parsed
                    .codecs
                    .iter()
                    .filter(|c| Some(c.pt) == endpoint.telephone_event_pt)
                    .take(1)
                    .cloned(),
            )
            .collect();

        // Set up SRTP/SRTCP if crypto was offered.
        // RX uses the offerer's key; TX uses an independently generated key
        // to prevent keystream reuse between directions.
        let answer_crypto = if let Some(ref crypto) = parsed.crypto {
            let (srtp_rx, srtcp_rx) = remote_srtp_contexts(crypto)
                .map_err(|e| anyhow::anyhow!("SRTP RX init failed: {e}"))?;
            endpoint.srtp_rx = Some(srtp_rx);
            endpoint.srtcp_rx = Some(srtcp_rx);
            endpoint.srtp_rx_key_b64 = Some(crypto.key_b64.clone());

            // Generate independent TX key
            let mut answer_key_bytes = [0u8; 30];
            for b in answer_key_bytes.iter_mut() {
                *b = rand::random();
            }
            let answer_key_b64 = crate::media::srtp::base64_encode(&answer_key_bytes);

            endpoint.srtp_tx = Some(
                SrtpContext::from_sdes_key(&answer_key_b64)
                    .map_err(|e| anyhow::anyhow!("SRTP TX init failed: {e}"))?,
            );
            endpoint.srtcp_tx = Some(
                SrtcpContext::from_sdes_key(&answer_key_b64)
                    .map_err(|e| anyhow::anyhow!("SRTCP TX init failed: {e}"))?,
            );
            endpoint.srtp_tx_key_b64 = Some(answer_key_b64.clone());

            Some(SdpCrypto {
                tag: crypto.tag,
                suite: crypto.suite.clone(),
                key_b64: answer_key_b64,
                key_lifetime_packets: None,
            })
        } else {
            None
        };

        // Generate SDP answer from the trimmed codec set (selected codec +
        // telephone-event), send_codec first so the offerer transmits the codec
        // we selected (RFC 3264 — the answerer's first listed PT is what the
        // offerer's device sends), matching our send_codec and recv_clock_rate.
        let mut answer_codecs: Vec<&SdpCodec> = Vec::new();
        if let Some(ref send) = endpoint.send_codec {
            answer_codecs.push(send);
        }
        for c in endpoint.codecs.iter() {
            if matches!(endpoint.send_codec, Some(ref send) if send.pt == c.pt) {
                continue;
            }
            answer_codecs.push(c);
        }
        let local_codecs: Vec<_> = answer_codecs
            .iter()
            .map(|codec| {
                let mut local = (*codec).clone();
                if local.name == "opus" {
                    local.fmtp = sdp::CODEC_OPUS.fmtp;
                }
                local
            })
            .collect();
        let local_refs: Vec<_> = local_codecs.iter().collect();
        let answer = sdp::generate_sdp_answer_for_offer(
            SocketAddr::new(bind_ip, endpoint.local_rtp_addr.port()),
            endpoint.local_rtp_addr.port(),
            &local_refs,
            answer_crypto.as_ref(),
            id.as_u128() as u64,
            &parsed,
        )?;

        endpoint.state = EndpointState::Connected;
        endpoint.start_recv_tasks(packet_tx);

        Ok((endpoint, answer))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_offer_with_rtp_mode(
        id: EndpointId,
        direction: EndpointDirection,
        socket_pair: SocketPair,
        bind_ip: std::net::IpAddr,
        codecs: &[SdpCodec],
        media_security: RtpMediaSecurity,
        packet_tx: mpsc::Sender<InboundPacket>,
        symmetric_rtp: bool,
    ) -> anyhow::Result<(Self, String)> {
        let (mut endpoint, offer) = Self::create_offer(
            id,
            direction,
            socket_pair,
            bind_ip,
            codecs,
            media_security,
            packet_tx,
        )?;
        endpoint.symmetric_rtp = symmetric_rtp;
        Ok((endpoint, offer))
    }

    /// Create an SDP offer with the default symmetric RTP policy.
    pub fn create_offer(
        id: EndpointId,
        direction: EndpointDirection,
        socket_pair: SocketPair,
        bind_ip: std::net::IpAddr,
        codecs: &[SdpCodec],
        media_security: RtpMediaSecurity,
        packet_tx: mpsc::Sender<InboundPacket>,
    ) -> anyhow::Result<(Self, String)> {
        let mut endpoint = Self::new(id, direction, socket_pair);
        endpoint.codecs = codecs.to_vec();
        endpoint.opus_receive_profile = codecs
            .iter()
            .find(|c| c.name == "opus")
            .map(sdp::OpusProfile::from_codec)
            .unwrap_or_default();
        endpoint.opus_receive_profile.max_packet_ms = 20;
        endpoint.offer_codec_constrained = codecs
            .iter()
            .filter(|c| c.name != "telephone-event")
            .count()
            == 1;
        endpoint.send_codec = codecs.iter().find(|c| c.name != "telephone-event").cloned();
        let te_codec = codecs.iter().find(|c| c.name == "telephone-event");
        endpoint.telephone_event_pt = te_codec.map(|c| c.pt);
        // Provisional until the answer; we advertise telephone-event at this
        // clock (8000 for a default offer) and finalize in accept_answer.
        endpoint.telephone_event_clock_rate = te_codec.map_or(8000, |c| c.clock_rate);

        // Generate crypto if SRTP requested
        let crypto = if media_security != RtpMediaSecurity::PlainRtp {
            // Generate a random 30-byte key (128-bit master key + 112-bit salt)
            let mut key_bytes = [0u8; 30];
            for b in key_bytes.iter_mut() {
                *b = rand::random();
            }
            let b64_encoded = base64_encode(&key_bytes);
            // Init TX contexts with the local key. RX contexts stay None until
            // accept_answer provides the remote peer's independent key.
            endpoint.srtp_tx = Some(
                SrtpContext::from_sdes_key(&b64_encoded)
                    .map_err(|e| anyhow::anyhow!("SRTP TX init failed: {e}"))?,
            );
            endpoint.srtcp_tx = Some(
                SrtcpContext::from_sdes_key(&b64_encoded)
                    .map_err(|e| anyhow::anyhow!("SRTCP TX init failed: {e}"))?,
            );
            endpoint.srtp_tx_key_b64 = Some(b64_encoded.clone());
            Some(SdpCrypto {
                tag: 1,
                suite: "AES_CM_128_HMAC_SHA1_80".to_string(),
                key_b64: b64_encoded,
                key_lifetime_packets: None,
            })
        } else {
            None
        };
        endpoint.srtp_optional = media_security == RtpMediaSecurity::OptionalSrtp;

        let offer_codecs: Vec<&SdpCodec> = endpoint.codecs.iter().collect();
        let local_addr = SocketAddr::new(bind_ip, endpoint.local_rtp_addr.port());
        let offer = if endpoint.srtp_optional {
            sdp::generate_osrtp_sdp_offer(
                local_addr,
                endpoint.local_rtp_addr.port(),
                &offer_codecs,
                crypto.as_ref().expect("OSRTP offer must have crypto"),
                id.as_u128() as u64,
            )
        } else {
            sdp::generate_sdp_offer(
                local_addr,
                endpoint.local_rtp_addr.port(),
                &offer_codecs,
                crypto.as_ref(),
                id.as_u128() as u64,
            )
        };

        endpoint.state = EndpointState::Connecting;
        endpoint.start_recv_tasks(packet_tx);

        Ok((endpoint, offer))
    }

    /// Accept a remote SDP answer
    /// Reject a remote SDP whose connection address family differs from this
    /// endpoint's already-bound local RTP socket family. The socket is bound to a
    /// single family for its lifetime (we don't migrate sockets), so sending to
    /// the other family would fail at runtime. Returns `Ok(())` when the remote
    /// has no address or matches the bound family.
    fn reject_family_change(&self, remote: Option<SocketAddr>) -> anyhow::Result<()> {
        if let Some(remote) = remote {
            let bound_is_v6 = self.local_rtp_addr.is_ipv6();
            if remote.is_ipv6() != bound_is_v6 {
                anyhow::bail!(
                    "remote SDP address family ({}) does not match this endpoint's bound \
                     media family ({}); socket migration across address families is not supported",
                    if remote.is_ipv6() { "IPv6" } else { "IPv4" },
                    if bound_is_v6 { "IPv6" } else { "IPv4" },
                );
            }
        }
        Ok(())
    }

    /// Validate a same-key SDES policy update before any SDP state is mutated.
    /// Tightening a lifetime is safe while preserving ROC/replay state; expanding
    /// it would renew an already-used master key and therefore requires a rekey.
    fn validate_remote_srtp_lifetime_update(&self, crypto: &SdpCrypto) -> anyhow::Result<()> {
        if self.srtp_rx_key_b64.as_deref() != Some(crypto.key_b64.as_str()) {
            return Ok(());
        }

        let requested_lifetime = remote_srtp_packet_lifetime(crypto);
        let current_lifetime = self
            .srtp_rx_new
            .as_ref()
            .or(self.srtp_rx.as_ref())
            .map(SrtpContext::packet_lifetime)
            .ok_or_else(|| anyhow::anyhow!("tracked SRTP RX key has no receive context"))?;
        if requested_lifetime > current_lifetime {
            anyhow::bail!(
                "SDES lifetime cannot be expanded from {current_lifetime} to \
                 {requested_lifetime} packets without a new master key"
            );
        }
        Ok(())
    }

    /// Apply a validated same-key lifetime reduction to whichever contexts hold
    /// the tracked key, including independently promoted RTP/RTCP rekey contexts.
    fn tighten_remote_srtp_lifetime(&mut self, crypto: &SdpCrypto) {
        let packet_lifetime = remote_srtp_packet_lifetime(crypto);
        let srtp = self.srtp_rx_new.as_mut().or(self.srtp_rx.as_mut());
        if let Some(srtp) = srtp {
            srtp.tighten_packet_lifetime(packet_lifetime);
        }
        let srtcp = self.srtcp_rx_new.as_mut().or(self.srtcp_rx.as_mut());
        if let Some(srtcp) = srtcp {
            srtcp.tighten_packet_lifetime(packet_lifetime);
        }
    }

    pub fn accept_answer_with_rtp_mode(
        &mut self,
        answer_sdp: &str,
        symmetric_rtp: Option<bool>,
    ) -> anyhow::Result<()> {
        self.accept_answer(answer_sdp)?;
        if let Some(mode) = symmetric_rtp {
            self.symmetric_rtp = mode;
        }
        Ok(())
    }

    pub fn accept_answer(&mut self, answer_sdp: &str) -> anyhow::Result<()> {
        let parsed = sdp::parse_sdp(answer_sdp);
        parsed.validate_plain_transport()?;

        // An SRTP offer and a plain-RTP answer (or the inverse) cannot produce
        // usable bidirectional media. In particular, retaining the offer-side
        // TX context after a peer omits a=crypto encrypts every outbound packet
        // with a key the peer never accepted while inbound plain RTP still
        // appears healthy. Reject the negotiation instead of establishing a
        // deceptively one-way call.
        let offered_srtp = self.srtp_tx_key_b64.is_some();
        let answered_srtp = parsed.crypto.is_some();
        let selected_plain_rtp = offered_srtp
            && !answered_srtp
            && self.srtp_optional
            && self.srtp_rx.is_none()
            && self.srtp_rx_new.is_none();
        if offered_srtp != answered_srtp && !selected_plain_rtp {
            anyhow::bail!(
                "SDP answer media security does not match the offer (offered {}, answered {})",
                if offered_srtp { "SRTP" } else { "RTP" },
                if answered_srtp { "SRTP" } else { "RTP" },
            );
        }

        // Reject an address-family change before mutating any state: our RTP
        // socket is already bound to one family, and we don't migrate sockets, so
        // a v4↔v6 flip would leave us unable to reach the remote. Bail here (no
        // partial mutation) rather than half-applying the SDP.
        self.reject_family_change(parsed.remote_addr)?;
        if parsed.remote_addr.is_none() {
            anyhow::bail!("SDP answer has no connection address");
        }

        if self.offer_codec_constrained
            && parsed
                .selected_audio_section
                .and_then(|index| parsed.media_sections.get(index))
                .is_some_and(|section| {
                    section.formats.iter().any(|format| {
                        format
                            .parse::<u8>()
                            .ok()
                            .is_none_or(|pt| !self.codecs.iter().any(|c| c.pt == pt))
                    })
                })
        {
            anyhow::bail!("SDP answer includes an unoffered payload type");
        }
        // Validate the answer's codec intersection before applying any of its
        // negotiated state to the endpoint.
        let negotiated_codecs = if parsed.codecs.is_empty() {
            anyhow::bail!("SDP answer has no supported audio codec")
        } else {
            let offered: std::collections::HashSet<(u8, String, u32)> = self
                .codecs
                .iter()
                .map(|c| (c.pt, c.name.to_ascii_uppercase(), c.clock_rate))
                .collect();
            let valid: Vec<_> = parsed
                .codecs
                .iter()
                .filter(|c| {
                    self.codecs.is_empty()
                        || if self.offer_codec_constrained {
                            offered.contains(&(c.pt, c.name.to_ascii_uppercase(), c.clock_rate))
                        } else {
                            self.codecs
                                .iter()
                                .any(|original| original.name.eq_ignore_ascii_case(c.name))
                        }
                })
                .cloned()
                .collect();
            if !valid.iter().any(|c| c.name != "telephone-event") {
                anyhow::bail!("SDP answer contains no codecs from the original offer");
            }
            Some(valid)
        };

        if let Some(ref crypto) = parsed.crypto {
            self.validate_remote_srtp_lifetime_update(crypto)?;
        }

        if selected_plain_rtp {
            self.srtp_tx = None;
            self.srtcp_tx = None;
            self.srtp_tx_key_b64 = None;
            self.srtp_optional = false;
            info!(endpoint_id = %self.id, "OSRTP peer selected plain RTP");
        }

        if let Some(dir) = parsed
            .direction
            .as_deref()
            .and_then(endpoint_direction_from_sdp)
        {
            self.last_remote_direction = Some(dir);
            if self.direction_auto {
                self.config.direction = dir;
            }
        }

        self.remote_rtp_addr = parsed.remote_addr;
        if parsed.rtcp_mux {
            self.rtcp_mux = true;
        }
        if let Some(addr) = parsed.remote_addr {
            if self.rtcp_mux {
                self.remote_rtcp_addr = Some(addr);
            } else {
                self.remote_rtcp_addr =
                    parsed.remote_rtcp_addr.or_else(|| rtcp_addr_from_rtp(addr));
            }
        }

        // Update codecs from answer — only accept codecs that were in our offer.
        // self.codecs contains the offered set (set during from_offer or create_offer).
        let previous_outbound_clock_rate = self.send_codec.as_ref().map(|codec| codec.clock_rate);
        if let Some(valid) = negotiated_codecs {
            self.codecs = valid;
            self.send_codec = self
                .codecs
                .iter()
                .find(|c| c.name != "telephone-event")
                .cloned();
        }
        let outbound_clock_rate = self.send_codec.as_ref().map(|codec| codec.clock_rate);
        if previous_outbound_clock_rate != outbound_clock_rate
            && self.rtcp_stats.remote_receiver_report().is_some()
        {
            // A receiver report's jitter is expressed in the RTP clock of the
            // stream we sent. A codec-clock change makes old and new report
            // values incomparable even if the peer retains our SSRC.
            self.rtcp_stats.reset_remote_receiver_report();
        }

        self.telephone_event_pt = parsed.telephone_event_pt;
        // Finalize the negotiated DTMF clock from the answer (defaulting to the
        // 8000 SIP convention if the peer answered without a telephone-event).
        self.telephone_event_clock_rate = parsed.telephone_event_clock_rate.unwrap_or(8000);
        // Update receive clock rate from the answer's codec
        if let Some(ref sc) = self.send_codec {
            self.recv_clock_rate = sc.clock_rate;
        }

        // Set up SRTP/SRTCP from answer crypto if present.
        // RX contexts use the answer's key (remote peer's encrypt key).
        if let Some(ref crypto) = parsed.crypto {
            if self.srtp_rx.is_none() {
                // Initial setup: set RX directly
                let (srtp_rx, srtcp_rx) = remote_srtp_contexts(crypto)
                    .map_err(|e| anyhow::anyhow!("SRTP RX init failed: {e}"))?;
                self.srtp_rx = Some(srtp_rx);
                self.srtcp_rx = Some(srtcp_rx);
                self.srtp_rx_key_b64 = Some(crypto.key_b64.clone());
            } else if self.srtp_rx_key_b64.as_deref() != Some(crypto.key_b64.as_str()) {
                // Rekey: key actually changed, set as pending RX with dual-context switchover
                let (srtp_rx, srtcp_rx) = remote_srtp_contexts(crypto)
                    .map_err(|e| anyhow::anyhow!("SRTP RX rekey failed: {e}"))?;
                self.srtp_rx_new = Some(srtp_rx);
                self.srtcp_rx_new = Some(srtcp_rx);
                self.rekey_switchover = Some(Instant::now() + Duration::from_secs(5));
                self.srtp_rx_key_b64 = Some(crypto.key_b64.clone());
                debug!(endpoint_id = %self.id, "SRTP RX rekey: dual-context transition started (5s)");
            } else {
                self.tighten_remote_srtp_lifetime(crypto);
            }

            if self.srtp_tx.is_none() {
                // Edge case: offer had no SRTP but answer provides crypto.
                // Generate an independent TX key to avoid keystream reuse.
                let mut tx_key_bytes = [0u8; 30];
                for b in tx_key_bytes.iter_mut() {
                    *b = rand::random();
                }
                let tx_key_b64 = base64_encode(&tx_key_bytes);
                self.srtp_tx = Some(
                    SrtpContext::from_sdes_key(&tx_key_b64)
                        .map_err(|e| anyhow::anyhow!("SRTP TX init failed: {e}"))?,
                );
                self.srtcp_tx = Some(
                    SrtcpContext::from_sdes_key(&tx_key_b64)
                        .map_err(|e| anyhow::anyhow!("SRTCP TX init failed: {e}"))?,
                );
                self.srtp_tx_key_b64 = Some(tx_key_b64);
                warn!(endpoint_id = %self.id,
                    "SRTP TX key generated in accept_answer fallback — \
                     remote peer may not know this key since it was not in the original offer");
            }
        }

        self.state = EndpointState::Connected;

        // A new answer deliberately reopens symmetric-RTP latching. The first
        // validated packet after this point establishes the exact peer tuple.
        self.reset_addr_lock();
        // Re-evaluate send readiness for the newly advertised address. Public
        // SDP peers can receive first; private pre-NAT addresses must produce
        // valid media, and an old SSRC must not bypass that check.
        self.remote_ssrc = None;

        Ok(())
    }

    /// Retain the established encoding across hold/resume while renegotiating
    /// its payload mapping and remote receive constraints. Offer ordering must
    /// not select a different encoding, and peer fmtp must not become our own
    /// advertised receive capabilities.
    pub fn update_remote_sdp_with_rtp_mode(
        &mut self,
        sdp: &str,
        symmetric_rtp: Option<bool>,
    ) -> anyhow::Result<String> {
        let answer = self.update_remote_sdp(sdp)?;
        if let Some(mode) = symmetric_rtp {
            self.symmetric_rtp = mode;
        }
        Ok(answer)
    }

    pub fn update_remote_sdp(&mut self, sdp: &str) -> anyhow::Result<String> {
        let parsed = sdp::parse_sdp(sdp);
        parsed.validate_plain_offer()?;

        if self.has_srtp() && parsed.crypto.is_none() {
            anyhow::bail!("SDP renegotiation cannot remove established SRTP security");
        }

        // Reject a re-INVITE/re-negotiation that flips the address family before
        // mutating any state — the bound socket can't reach the other family and
        // we don't migrate sockets. Bail cleanly instead of half-applying.
        self.reject_family_change(parsed.remote_addr)?;
        if let Some(ref crypto) = parsed.crypto {
            self.validate_remote_srtp_lifetime_update(crypto)?;
        }

        for offered in &parsed.codecs {
            if self.codecs.iter().any(|current| {
                current.pt == offered.pt
                    && (!current.name.eq_ignore_ascii_case(offered.name)
                        || current.clock_rate != offered.clock_rate
                        || current.channels != offered.channels)
            }) {
                anyhow::bail!(
                    "SDP re-INVITE reassigns an active payload type to a different encoding"
                );
            }
        }
        let send_codec = match &self.send_codec {
            Some(previous) => parsed.codecs.iter().find(|codec| {
                codec.name.eq_ignore_ascii_case(previous.name)
                    && codec.clock_rate == previous.clock_rate
                    && codec.channels == previous.channels
            }),
            None => sdp::select_answer_codec(&parsed.codecs),
        }
        .ok_or_else(|| anyhow::anyhow!("SDP re-INVITE removes the established audio encoding or requires unsupported packetization"))?
        .clone();
        let telephone = sdp::select_telephone_event_codec(&parsed.codecs, send_codec.clock_rate);
        let mut codecs = vec![send_codec.clone()];
        codecs.extend(telephone.cloned());

        // The remote fmtp constrains our encoder. Our answer describes our own
        // decoder, just as the initial offer does. Reflecting e.g. useylrtx=1
        // would enable a vendor mode the media bridge does not implement.
        let mut local_codecs = codecs.clone();
        if send_codec.name == "opus" {
            local_codecs[0].fmtp = Some(self.opus_receive_profile.fmtp().into());
            local_codecs[0].maxptime = Some(self.opus_receive_profile.max_packet_ms);
        }
        // Keep one old audio mapping for packets already in flight. Never
        // advertise it or retain an alias whose PT the new offer reassigned.
        if let Some(previous) = &self.send_codec
            && !parsed
                .selected_audio_section
                .and_then(|index| parsed.media_sections.get(index))
                .is_some_and(|section| {
                    section
                        .formats
                        .iter()
                        .any(|format| format.parse::<u8>().ok() == Some(previous.pt))
                })
        {
            codecs.push(previous.clone());
        }
        self.codecs = codecs;
        self.send_codec = Some(send_codec);
        self.telephone_event_pt = telephone.map(|codec| codec.pt);
        self.telephone_event_clock_rate = telephone.map_or(8000, |codec| codec.clock_rate);

        // Apply remote SDP direction by default unless an explicit manual
        // override is active via endpoint.update_direction.
        if let Some(dir) = parsed
            .direction
            .as_deref()
            .and_then(endpoint_direction_from_sdp)
        {
            self.last_remote_direction = Some(dir);
            if self.direction_auto {
                self.config.direction = dir;
            }
        }

        // Update remote address
        self.remote_rtp_addr = parsed.remote_addr;
        if parsed.rtcp_mux {
            self.rtcp_mux = true;
        }
        if let Some(addr) = parsed.remote_addr {
            if self.rtcp_mux {
                self.remote_rtcp_addr = Some(addr);
            } else {
                self.remote_rtcp_addr =
                    parsed.remote_rtcp_addr.or_else(|| rtcp_addr_from_rtp(addr));
            }
        }

        // Handle SRTP rekey if crypto changed
        if let Some(ref crypto) = parsed.crypto {
            if self.srtp_rx.is_none() {
                let (srtp_rx, srtcp_rx) = remote_srtp_contexts(crypto)
                    .map_err(|e| anyhow::anyhow!("SRTP RX init failed: {e}"))?;
                self.srtp_rx = Some(srtp_rx);
                self.srtcp_rx = Some(srtcp_rx);
                self.srtp_rx_key_b64 = Some(crypto.key_b64.clone());
            } else if self.srtp_rx_key_b64.as_deref() != Some(crypto.key_b64.as_str()) {
                let (srtp_rx, srtcp_rx) = remote_srtp_contexts(crypto)
                    .map_err(|e| anyhow::anyhow!("SRTP RX rekey failed: {e}"))?;
                self.srtp_rx_new = Some(srtp_rx);
                self.srtcp_rx_new = Some(srtcp_rx);
                self.rekey_switchover = Some(Instant::now() + Duration::from_secs(5));
                self.srtp_rx_key_b64 = Some(crypto.key_b64.clone());
                debug!(endpoint_id = %self.id, "SRTP RX rekey via update_remote_sdp: dual-context transition started (5s)");
            } else {
                self.tighten_remote_srtp_lifetime(crypto);
            }
            // Unchanged keys retain all per-SSRC ROC and replay history.

            if self.srtp_tx.is_none() {
                let mut tx_key_bytes = [0u8; 30];
                for b in tx_key_bytes.iter_mut() {
                    *b = rand::random();
                }
                let tx_key_b64 = base64_encode(&tx_key_bytes);
                self.srtp_tx = Some(
                    SrtpContext::from_sdes_key(&tx_key_b64)
                        .map_err(|e| anyhow::anyhow!("SRTP TX init failed: {e}"))?,
                );
                self.srtcp_tx = Some(
                    SrtcpContext::from_sdes_key(&tx_key_b64)
                        .map_err(|e| anyhow::anyhow!("SRTCP TX init failed: {e}"))?,
                );
                self.srtp_tx_key_b64 = Some(tx_key_b64);
                warn!(endpoint_id = %self.id,
                    "SRTP TX key generated in update_remote_sdp fallback — \
                     remote peer may not know this key since it was not in the original offer");
            }
        }

        // Reset address lock so symmetric RTP can learn the new source
        self.reset_addr_lock();

        // Forget the remote SSRC so it's relearned from the next inbound packet.
        // Phones often switch SSRC across hold/unhold (and always do after RTCP BYE),
        // so trusting the old SSRC for outbound RTCP reports would be wrong. The
        // Clearing the SSRC also re-applies the private-address NAT guard:
        // private SDP destinations must produce validated media before sending.
        self.remote_ssrc = None;

        let local_refs: Vec<_> = local_codecs.iter().collect();
        let answer_crypto = self.srtp_tx_key_b64.as_ref().map(|key| {
            let (tag, suite) = parsed
                .crypto
                .as_ref()
                .map(|c| (c.tag, c.suite.clone()))
                .unwrap_or_else(|| (1, "AES_CM_128_HMAC_SHA1_80".to_string()));
            SdpCrypto {
                tag,
                suite,
                key_b64: key.clone(),
                key_lifetime_packets: None,
            }
        });
        sdp::generate_sdp_answer_for_offer(
            self.local_rtp_addr,
            self.local_rtp_addr.port(),
            &local_refs,
            answer_crypto.as_ref(),
            self.id.as_u128() as u64,
            &parsed,
        )
    }

    /// Whether this endpoint has SRTP decryption configured.
    pub fn has_srtp(&self) -> bool {
        self.srtp_rx.is_some() || self.srtp_rx_new.is_some()
    }

    /// Point outbound RTP/RTCP at `source` (symmetric RTP). The RTCP address
    /// follows the mux mode: the same address under `rtcp-mux`, otherwise the
    /// RTP port + 1.
    fn latch_remote_addr(&mut self, source: SocketAddr) {
        self.remote_rtp_addr = Some(source);
        if self.rtcp_mux {
            self.remote_rtcp_addr = Some(source);
        } // Separate RTCP learns its own port; NAT need not preserve RTP+1.
    }

    fn source_allowed(&self, source: SocketAddr, received_at: Instant, rtcp: bool) -> bool {
        if source.is_ipv6() != self.local_rtp_addr.is_ipv6() {
            return false;
        }
        let expected = if rtcp {
            self.remote_rtcp_addr
        } else {
            self.remote_rtp_addr
        };
        let Some(expected) = expected else {
            return false;
        };
        if !self.symmetric_rtp {
            let reset_at = if rtcp && !self.rtcp_mux {
                self.rtcp_latch_reset_at
            } else {
                self.rtp_latch_reset_at
            };
            return source == expected && received_at >= reset_at;
        }
        let locked = if rtcp && !self.rtcp_mux {
            self.rtcp_addr_locked
        } else {
            self.addr_locked
        };
        if locked {
            return source == expected;
        }

        let latch_reset_at = if rtcp && !self.rtcp_mux {
            self.rtcp_latch_reset_at
        } else {
            self.rtp_latch_reset_at
        };
        if received_at < latch_reset_at {
            return false;
        }

        let ip = source.ip().to_canonical();
        ip == expected.ip().to_canonical()
            || self
                .source_networks
                .iter()
                .any(|network| network.contains(&ip))
    }

    /// Process an inbound RTP packet (SRTP decrypt if enabled)
    #[cfg(test)]
    pub fn handle_rtp(&mut self, data: &[u8], source: SocketAddr) -> Option<RoutedRtpPacket> {
        self.handle_rtp_at(data, source, Instant::now())
    }

    /// Process an inbound RTP packet at the instant its receive task accepted
    /// it. The receive time prevents a queued pre-reset packet from becoming a
    /// post-reset symmetric-RTP latch candidate.
    pub(crate) fn handle_rtp_at(
        &mut self,
        data: &[u8],
        source: SocketAddr,
        received_at: Instant,
    ) -> Option<RoutedRtpPacket> {
        // Check rekey switchover deadline
        self.check_rekey_switchover();

        if !self.source_allowed(source, received_at, false) {
            self.raw_recv.record_source_rejection();
            return None;
        }
        let wire_header = RtpHeader::parse(data)?;
        if !self
            .codecs
            .iter()
            .any(|codec| codec.pt == wire_header.payload_type)
            && self
                .send_codec
                .as_ref()
                .is_none_or(|codec| codec.pt != wire_header.payload_type)
            && self.telephone_event_pt != Some(wire_header.payload_type)
        {
            return None;
        }

        // SRTP decrypt if enabled
        let decrypted;
        let data = if self.srtp_rx.is_some() || self.srtp_rx_new.is_some() {
            // During rekey, try the new context first, then fall back to old
            if let Some(ref mut new_ctx) = self.srtp_rx_new {
                match new_ctx.unprotect(data) {
                    Ok(d) => {
                        // New key works — promote it and clear transition state
                        debug!(endpoint_id = %self.id, "SRTP rekey: new key succeeded, promoting");
                        self.srtp_rx = self.srtp_rx_new.take();
                        // Keep the shared deadline until SRTCP has also retired its old key.
                        decrypted = d;
                        &decrypted
                    }
                    Err(_) => {
                        // New key failed — try old key
                        if let Some(ref mut old_ctx) = self.srtp_rx {
                            match old_ctx.unprotect(data) {
                                Ok(d) => {
                                    decrypted = d;
                                    &decrypted
                                }
                                Err(e) => {
                                    debug!(endpoint_id = %self.id, error = %e, "SRTP decrypt failed (both keys)");
                                    return None;
                                }
                            }
                        } else {
                            debug!(endpoint_id = %self.id, "SRTP decrypt failed: no old key");
                            return None;
                        }
                    }
                }
            } else if let Some(ref mut ctx) = self.srtp_rx {
                match ctx.unprotect(data) {
                    Ok(d) => {
                        decrypted = d;
                        &decrypted
                    }
                    Err(e) => {
                        debug!(endpoint_id = %self.id, error = %e, "SRTP decrypt failed");
                        return None;
                    }
                }
            } else {
                data
            }
        } else {
            data
        };

        let header = RtpHeader::parse(data)?;
        if header.padding {
            let padding = usize::from(*data.last()?);
            if padding == 0 || padding > data.len() - header.header_len {
                return None;
            }
        }
        let payload = header.payload(data);

        // Only validated packets from approved sources may learn identity.
        if self.remote_ssrc.is_none() {
            self.remote_ssrc = Some(header.ssrc);
            debug!(endpoint_id = %self.id, ssrc = header.ssrc, "learned remote SSRC");
        } else if self.remote_ssrc != Some(header.ssrc) {
            // SSRC changed mid-call (e.g. a hold/re-INVITE that restarts the
            // RTP stream with a fresh SSRC). Track the new source so the RTCP
            // SR/RR we emit references it — `rtcp_stats` already re-baselines
            // its sequence/loss/jitter on the same change.
            debug!(
                endpoint_id = %self.id,
                old_ssrc = ?self.remote_ssrc,
                new_ssrc = header.ssrc,
                "remote SSRC changed mid-call; tracking new source"
            );
            self.remote_ssrc = Some(header.ssrc);
        }

        // Symmetric RTP: the first validated packet after endpoint creation or
        // an explicit reset establishes the exact address and port. Do not
        // autonomously migrate a call after that point, even for SRTP.
        if self.symmetric_rtp && !self.addr_locked {
            if self.remote_rtp_addr != Some(source) {
                tracing::info!(
                    endpoint_id = %self.id,
                    sdp_addr = ?self.remote_rtp_addr,
                    actual_addr = %source,
                    "symmetric RTP: latched remote address from first validated packet (SDP mismatch, likely NAT)"
                );
            }
            self.latch_remote_addr(source);
            self.addr_locked = true;
            debug!(endpoint_id = %self.id, addr = %source, "symmetric RTP address locked");
        }

        // Update stats
        self.stats.record_inbound(payload.len());
        self.rtcp_stats.record_received(
            header.ssrc,
            header.sequence_number,
            header.timestamp,
            payload.len(),
            self.recv_clock_rate,
        );

        Some(RoutedRtpPacket {
            source_endpoint_id: self.id,
            payload_type: header.payload_type,
            sequence_number: header.sequence_number,
            timestamp: header.timestamp,
            ssrc: header.ssrc,
            marker: header.marker,
            payload: payload.to_vec(),
        })
    }

    /// Process an inbound RTCP packet (SRTCP decrypt if enabled).
    /// Returns (ByePacket if BYE received, decrypted RTCP bytes for recording).
    #[cfg(test)]
    pub fn handle_rtcp(
        &mut self,
        data: &[u8],
        source: SocketAddr,
    ) -> (Option<rtcp::ByePacket>, Option<Vec<u8>>) {
        self.handle_rtcp_at(data, source, Instant::now())
    }

    /// Process an inbound RTCP packet at the instant its receive task accepted
    /// it. Dedicated RTCP uses its own latch barrier; rtcp-mux shares RTP's.
    pub(crate) fn handle_rtcp_at(
        &mut self,
        data: &[u8],
        source: SocketAddr,
        received_at: Instant,
    ) -> (Option<rtcp::ByePacket>, Option<Vec<u8>>) {
        self.check_rekey_switchover();
        if !self.source_allowed(source, received_at, true) {
            self.raw_recv.record_source_rejection();
            return (None, None);
        }
        let plain = if self.srtcp_rx.is_some() || self.srtcp_rx_new.is_some() {
            // During rekey, try the new context first, then fall back to old
            if let Some(ref mut new_ctx) = self.srtcp_rx_new {
                match new_ctx.unprotect_rtcp(data) {
                    Ok(d) => {
                        debug!(endpoint_id = %self.id, "SRTCP rekey: new key succeeded, promoting");
                        self.srtcp_rx = self.srtcp_rx_new.take();
                        d
                    }
                    Err(_) => {
                        if let Some(ref mut ctx) = self.srtcp_rx {
                            match ctx.unprotect_rtcp(data) {
                                Ok(d) => d,
                                Err(e) => {
                                    debug!(endpoint_id = %self.id, error = %e, "SRTCP decrypt failed (both keys)");
                                    return (None, None);
                                }
                            }
                        } else {
                            return (None, None);
                        }
                    }
                }
            } else if let Some(ref mut ctx) = self.srtcp_rx {
                match ctx.unprotect_rtcp(data) {
                    Ok(d) => d,
                    Err(e) => {
                        debug!(endpoint_id = %self.id, error = %e, "SRTCP decrypt failed");
                        return (None, None);
                    }
                }
            } else {
                data.to_vec()
            }
        } else {
            data.to_vec()
        };
        if !rtcp::valid_compound(&plain) {
            return (None, None);
        }
        if self.symmetric_rtp {
            self.remote_rtcp_addr = Some(source);
            self.rtcp_addr_locked = true;
            if self.rtcp_mux {
                self.remote_rtp_addr = Some(source);
                self.addr_locked = true;
            }
        }
        let packets = rtcp::parse_rtcp(&plain);
        let mut bye_result = None;
        for pkt in packets {
            match pkt {
                rtcp::RtcpPacket::SenderReport(sr) => {
                    // Process report blocks in the SR (they function as RR blocks)
                    for block in &sr.report_blocks {
                        self.rtcp_stats.process_rr(block, self.our_ssrc);
                    }
                    self.rtcp_stats.process_sr(&sr);
                }
                rtcp::RtcpPacket::ReceiverReport(rr) => {
                    for block in &rr.report_blocks {
                        self.rtcp_stats.process_rr(block, self.our_ssrc);
                    }
                }
                rtcp::RtcpPacket::Bye(bye) => {
                    tracing::info!(
                        endpoint_id = %self.id,
                        ssrc_count = bye.ssrc_list.len(),
                        reason = ?bye.reason,
                        "RTCP BYE received"
                    );
                    bye_result = Some(bye);
                }
            }
        }
        (bye_result, Some(plain))
    }

    /// Advance the destination-owned RTP timestamp timeline for one outbound
    /// packet and return `(wire_timestamp, marker_bit)`.
    ///
    /// The endpoint owns its outbound RTP timeline rather than copying the
    /// source packet's timestamp through. With the same SSRC, any timestamp
    /// jump (mixer→passthrough after hold-music removal, passthrough →
    /// passthrough after a source switch, file→normal forwarding, etc.)
    /// corrupts receiver jitter buffers and produces static or silence on
    /// the held leg after un-hold. Anchoring to our own previous output and
    /// only borrowing the *delta* from the source keeps the wire timeline
    /// monotonic and continuous across all of those transitions.
    ///
    /// - Same source: advance by the source's delta, but clamp impossibly
    ///   large jumps (>10 packet durations) to one frame and set the marker
    ///   bit so the receiver re-anchors. Update the smoothed packet-duration
    ///   estimate from sane deltas so source changes use a realistic step
    ///   even for non-20ms ptimes.
    /// - Different source (mixer↔passthrough, A↔B): advance by one packet
    ///   duration and force the marker bit so the receiver treats it as a
    ///   new talk-spurt instead of a lost-packet gap.
    /// - First packet ever: seed the timeline from the source so the
    ///   receiver doesn't see an arbitrary starting timestamp.
    fn advance_outbound_timeline(
        &mut self,
        source_id: EndpointId,
        source_ts: u32,
        source_marker: bool,
    ) -> (u32, bool) {
        let nominal_step = self
            .send_codec
            .as_ref()
            .map(|c| c.clock_rate / 50)
            .unwrap_or(160);
        let bump = self.learned_step.unwrap_or(nominal_step);

        let (outbound_ts, marker_override) = match (
            self.last_outbound_ts,
            self.last_source_id,
            self.last_source_ts,
        ) {
            (Some(last_out), Some(last_src), Some(last_src_ts)) if last_src == source_id => {
                let delta = source_ts.wrapping_sub(last_src_ts);
                let max_safe = bump.saturating_mul(10);
                if delta == 0 {
                    // Duplicate / same-TS retransmit — don't advance the wire.
                    (last_out, false)
                } else if delta > max_safe {
                    // Within-source discontinuity (codec quirk, clock skip):
                    // collapse the gap and signal a new talk-spurt.
                    (last_out.wrapping_add(bump), true)
                } else {
                    if delta <= bump.saturating_mul(2) {
                        self.learned_step = Some(delta);
                    }
                    (last_out.wrapping_add(delta), false)
                }
            }
            (Some(last_out), _, _) => {
                // Source changed (mixer↔passthrough, file↔normal, A↔B).
                (last_out.wrapping_add(bump), true)
            }
            _ => (source_ts, source_marker),
        };

        self.last_outbound_ts = Some(outbound_ts);
        self.last_source_id = Some(source_id);
        self.last_source_ts = Some(source_ts);
        (outbound_ts, source_marker || marker_override)
    }

    /// Wire timestamp for an outbound RFC 4733 telephone-event (DTMF) packet.
    ///
    /// Every packet of one event shares a single RTP timestamp. We anchor it
    /// once on the marker packet (to the next frame past our last output, so it
    /// sits within the shared-SSRC timeline) and hold it across the continuation
    /// and redundant end packets.
    ///
    /// The anchor also *advances* `last_outbound_ts` by one frame, claiming that
    /// slot on the wire timeline. This is deliberate and serves two ends:
    /// - back-to-back digits during silence get distinct timestamps (without it,
    ///   both would re-anchor to the same `last_outbound_ts + bump`, and a
    ///   receiver would dedup the second as a redundant copy of the first);
    /// - a DTMF-first endpoint seeds the timeline, so the following audio packet
    ///   advances from the anchor instead of jumping to the source timestamp.
    ///
    /// We do NOT touch `last_source_id`/`last_source_ts`, so interleaved audio
    /// still sees the same source and never gets a spurious talk-spurt marker —
    /// the property that fixes the "one digit arrives as many events" bug. The
    /// cost is a single one-frame gap in the audio timeline per digit, which is
    /// exactly the slot the DTMF event occupies and is benign for jitter buffers.
    fn dtmf_outbound_ts(&mut self, marker: bool, fallback_ts: u32) -> u32 {
        // Continuation / redundant end packets reuse the held event anchor.
        if !marker && let Some(ts) = self.dtmf_wire_ts {
            return ts;
        }
        // Marker packet (or the first packet ever): (re-)anchor. Advance by one
        // 20ms frame in the *telephone-event* clock — DTMF timestamps live on the
        // negotiated telephone-event timeline, not the audio codec clock (these
        // coincide at 8000 for a typical SIP phone, but not when media is Opus).
        let bump = self.telephone_event_clock_rate / 50;
        let anchor = self
            .last_outbound_ts
            .map_or(fallback_ts, |t| t.wrapping_add(bump));
        self.dtmf_wire_ts = Some(anchor);
        self.last_outbound_ts = Some(anchor);
        anchor
    }

    fn outbound_rtp_is_ready(&self) -> bool {
        !self.symmetric_rtp
            || self.remote_ssrc.is_some()
            || self
                .remote_rtp_addr
                .is_some_and(|remote| is_public_address(remote.ip()))
    }

    /// Write an RTP packet out through this endpoint.
    ///
    /// Returns `Ok(Some(unencrypted_bytes))` with the wire-format RTP packet that
    /// was sent (pre-SRTP-encryption) so the caller can feed it to a recording
    /// tap. Returns `Ok(None)` while a symmetric-RTP endpoint has an unverified
    /// private SDP peer that has not sent RTP. Trusted peers use their SDP tuple.
    /// Errors out only on hard send failures.
    pub async fn write_rtp(
        &mut self,
        packet: &RoutedRtpPacket,
        metrics: &Metrics,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let remote = self
            .remote_rtp_addr
            .ok_or_else(|| anyhow::anyhow!("No remote RTP address"))?;

        // Public carrier gateways and explicitly trusted SDP peers may receive
        // first. Ordinary private peers wait for validated inbound media to
        // avoid sending to an unverified pre-NAT tuple.
        if !self.outbound_rtp_is_ready() {
            return Ok(None);
        }

        // Anchor the wire timestamp to our own previous output. See
        // `advance_outbound_timeline` for the full rationale.
        //
        // Telephone-event (RFC 4733 DTMF) packets are the exception: every
        // packet of one event shares a single RTP timestamp with the marker
        // set only on the first. Running them through the audio timeline would
        // treat each audio↔DTMF source switch as a new talk-spurt — forcing
        // the marker and bumping the timestamp on every interleaved DTMF
        // packet, so one injected digit reaches the far end as many events.
        // Instead, anchor the event's timestamp once (to the next audio frame)
        // and hold it constant. See `dtmf_outbound_ts`.
        let (outbound_ts, marker) = if Some(packet.payload_type) == self.telephone_event_pt {
            (
                self.dtmf_outbound_ts(packet.marker, packet.timestamp),
                packet.marker,
            )
        } else {
            self.advance_outbound_timeline(
                packet.source_endpoint_id,
                packet.timestamp,
                packet.marker,
            )
        };

        let unencrypted = RtpHeader::build(
            packet.payload_type,
            self.seq_no,
            outbound_ts,
            self.our_ssrc,
            marker,
            &packet.payload,
        );

        self.seq_no = self.seq_no.wrapping_add(1);
        self.last_rtp_timestamp = outbound_ts;
        self.stats.record_outbound(packet.payload.len());
        self.rtcp_stats.record_sent(packet.payload.len());

        // SRTP encrypt if enabled. We send from whichever buffer is appropriate
        // for the wire and return the unencrypted bytes for the recording tap.
        // (No clone in the SRTP-off path: we send `&unencrypted` and then move it
        // into the return value.)
        let send_result = if let Some(ref mut ctx) = self.srtp_tx {
            let encrypted = ctx.protect(&unencrypted)?;
            self.rtp_socket.send_to(&encrypted, remote).await
        } else {
            self.rtp_socket.send_to(&unencrypted, remote).await
        };
        match send_result {
            Ok(_) => metrics.record_udp_send_ok("rtp", "rtp", remote),
            Err(e) => {
                metrics.record_udp_send_error("rtp", "rtp", remote);
                return Err(e.into());
            }
        }
        Ok(Some(unencrypted))
    }

    /// Send RTCP SR+RR if enough time has elapsed (every 5 seconds)
    /// Send RTCP SR+RR if enough time has elapsed. Returns the raw RTCP bytes
    /// if a packet was sent (for recording tap), or None if skipped.
    pub async fn maybe_send_rtcp(&mut self, metrics: &Metrics) -> anyhow::Result<Option<Vec<u8>>> {
        if self.last_rtcp_sent.elapsed() < Duration::from_secs(5) {
            return Ok(None);
        }

        let remote_rtcp = match self.remote_rtcp_addr {
            Some(addr) => addr,
            None => return Ok(None),
        };

        let remote_ssrc = match self.remote_ssrc {
            Some(ssrc) => ssrc,
            None => return Ok(None), // no remote SSRC learned yet, skip RTCP
        };
        let clock_rate = self
            .send_codec
            .as_ref()
            .map(|c| c.clock_rate)
            .unwrap_or(8000);
        let rtcp_data = rtcp::build_sr_rr(
            self.our_ssrc,
            remote_ssrc,
            &mut self.rtcp_stats,
            self.last_rtp_timestamp,
            clock_rate,
        );

        // SRTCP encrypt if enabled
        let send_data = if let Some(ref mut ctx) = self.srtcp_tx {
            ctx.protect_rtcp(&rtcp_data)?
        } else {
            rtcp_data.clone()
        };

        match self.rtcp_socket.send_to(&send_data, remote_rtcp).await {
            Ok(_) => metrics.record_udp_send_ok("rtp", "rtcp", remote_rtcp),
            Err(e) => {
                metrics.record_udp_send_error("rtp", "rtcp", remote_rtcp);
                return Err(e.into());
            }
        }
        self.last_rtcp_sent = Instant::now();

        // Return plain RTCP for recording tap (post-decryption)
        Ok(Some(rtcp_data))
    }

    /// Reset the symmetric RTP tuple latch.
    /// Called after negotiated address or direction changes where the phone
    /// may resume from a new NAT binding.
    pub fn reset_addr_lock(&mut self) {
        let reset_at = Instant::now();
        self.addr_locked = false;
        self.rtcp_addr_locked = false;
        self.rtp_latch_reset_at = reset_at;
        self.rtcp_latch_reset_at = reset_at;
    }

    /// Generate a new SRTP TX key, replacing TX immediately. Returns the new
    /// SDP offer with the new crypto line. The remote peer's new RX key will
    /// arrive via `accept_answer()`, which sets up the dual-context transition.
    pub fn srtp_rekey(&mut self) -> anyhow::Result<String> {
        if self.srtp_tx.is_none() {
            anyhow::bail!("SRTP is not active on this endpoint");
        }

        // Generate new 30-byte random key for TX only
        let mut key_bytes = [0u8; 30];
        for b in key_bytes.iter_mut() {
            *b = rand::random();
        }
        let b64_encoded = base64_encode(&key_bytes);

        // Create new TX context — replace immediately
        self.srtp_tx = Some(
            SrtpContext::from_sdes_key(&b64_encoded)
                .map_err(|e| anyhow::anyhow!("SRTP TX rekey failed: {e}"))?,
        );
        self.srtcp_tx = Some(
            SrtcpContext::from_sdes_key(&b64_encoded)
                .map_err(|e| anyhow::anyhow!("SRTCP TX rekey failed: {e}"))?,
        );
        self.srtp_tx_key_b64 = Some(b64_encoded.clone());

        // RX contexts are NOT updated here. The remote peer will provide their
        // new key in their SDP answer, and accept_answer() will set up the
        // dual-context RX transition at that point.

        // Build new SDP offer with the new crypto line
        let crypto = SdpCrypto {
            tag: 1,
            suite: "AES_CM_128_HMAC_SHA1_80".to_string(),
            key_b64: b64_encoded,
            key_lifetime_packets: None,
        };

        let bind_ip = self.local_rtp_addr.ip();
        let offer_codecs: Vec<&SdpCodec> = self.codecs.iter().collect();
        let local_addr = SocketAddr::new(bind_ip, self.local_rtp_addr.port());
        let sdp = if self.srtp_optional {
            sdp::generate_osrtp_sdp_offer(
                local_addr,
                self.local_rtp_addr.port(),
                &offer_codecs,
                &crypto,
                self.id.as_u128() as u64,
            )
        } else {
            sdp::generate_sdp_offer(
                local_addr,
                self.local_rtp_addr.port(),
                &offer_codecs,
                Some(&crypto),
                self.id.as_u128() as u64,
            )
        };

        debug!(endpoint_id = %self.id, "SRTP TX rekeyed — awaiting answer for RX update");
        Ok(sdp)
    }

    /// If the rekey switchover deadline has passed, force-promote the new RX context.
    pub(crate) fn check_rekey_switchover(&mut self) {
        if let Some(deadline) = self.rekey_switchover
            && Instant::now() >= deadline
        {
            if self.srtp_rx_new.is_some() {
                debug!(endpoint_id = %self.id, "SRTP rekey: switchover deadline reached, forcing new key");
                self.srtp_rx = self.srtp_rx_new.take();
            }
            if self.srtcp_rx_new.is_some() {
                self.srtcp_rx = self.srtcp_rx_new.take();
            }
            self.rekey_switchover = None;
        }
    }

    /// Check if a packet on the RTP socket is actually RTCP (for rtcp-mux demux).
    ///
    /// Only PT 200-204 (SR/RR/SDES/BYE/APP) are detected. Extended RTCP types
    /// 205-213 (RTPFB, PSFB, XR, etc.) are intentionally excluded because their
    /// byte values overlap with legitimate RTP packets that have the marker bit
    /// set (RTP PT 77-85 | 0x80 = 205-213). This is a deliberate tradeoff per
    /// RFC 5761 §4: those RTCP packets will be treated as malformed RTP and
    /// discarded, which is harmless since they are optional feedback mechanisms
    /// not critical to media flow.
    pub fn is_rtcp_mux_packet(data: &[u8]) -> bool {
        if data.len() >= 2 {
            let pt = data[1];
            return (200..=204).contains(&pt);
        }
        false
    }

    /// Stop recv tasks for transfer. Cancels the token, awaits all tasks,
    /// and creates a fresh CancellationToken for restart.
    pub async fn stop_recv_tasks(&mut self) {
        self.cancel_token.cancel();
        for mut handle in self.recv_tasks.drain(..) {
            let joined = tokio::time::timeout(Duration::from_secs(1), &mut handle).await;
            if joined.is_err() {
                handle.abort();
                let _ = handle.await;
            }
        }
        self.cancel_token = CancellationToken::new();
    }

    /// Restart recv tasks with a new packet_tx (after transfer to a new session).
    pub fn restart_recv_tasks(&mut self, packet_tx: mpsc::Sender<InboundPacket>) {
        self.start_recv_tasks(packet_tx);
    }
}

/// Parse a peer's SDP `a=` direction attribute into an `EndpointDirection`.
///
/// `EndpointDirection` is expressed from the peer's perspective (see its doc in
/// `protocol.rs`), which is exactly what the SDP attribute already encodes, so
/// this is a direct mapping — NOT a mirror. e.g. a peer offering `a=sendonly`
/// (the peer sends, won't receive) becomes `SendOnly`, which `routing.rs` treats
/// as a source that rtpbridge does not transmit to.
fn endpoint_direction_from_sdp(remote_dir: &str) -> Option<EndpointDirection> {
    match remote_dir {
        "sendrecv" => Some(EndpointDirection::SendRecv),
        "recvonly" => Some(EndpointDirection::RecvOnly),
        "sendonly" => Some(EndpointDirection::SendOnly),
        "inactive" => Some(EndpointDirection::Inactive),
        _ => None,
    }
}

/// Cancels then aborts recv tasks on drop, ensuring cleanup when endpoints are removed
/// from a session (HashMap::remove drops the value, triggering this) or when the session
/// itself ends. The cancellation token gives tasks a cooperative exit path; the abort
/// serves as a safety net.
impl Drop for RtpEndpoint {
    fn drop(&mut self) {
        let rtp_refs = Arc::strong_count(&self.rtp_socket);
        warn!(
            endpoint_id = %self.id,
            local_port = self.local_rtp_addr.port(),
            rtp_arc_refs = rtp_refs,
            "RtpEndpoint dropping"
        );
        self.cancel_token.cancel();
        for handle in self.recv_tasks.drain(..) {
            handle.abort();
        }
    }
}

pub(crate) fn base64_encode(data: &[u8]) -> String {
    crate::media::srtp::base64_encode(data)
}

#[cfg(test)]
#[path = "endpoint_rtp_tests.rs"]
mod tests;
